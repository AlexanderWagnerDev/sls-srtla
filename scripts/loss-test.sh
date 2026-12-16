#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
# Resilience: the whole chain at several loss/reorder levels. Reports the bytes
# the player received.
#   TRANSPORT=srtla (default): encoder -> srtla_send -> lossy proxy -> SRTLA
#   TRANSPORT=srt:             encoder -> lossy proxy -> SRT ingest
# then server -> player in both cases.
# Usage: loss-test.sh [loss levels...]
set -uo pipefail
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
ROOT=$(cd "$(dirname "$0")/.." && pwd)
SERVER=${SERVER:-$HOME/target-srt/release/sls-srtla}
SENDER=${SENDER:-$HOME/interop/srtla_send/target/release/srtla_send}
TRANSPORT=${TRANSPORT:-srtla}
case "$TRANSPORT" in srtla | srt) ;; *) echo "unknown TRANSPORT=$TRANSPORT (srtla, srt)"; exit 2 ;; esac
PROXY=$ROOT/scripts/loss_proxy.py
# Relative by default: CI checks the repository out somewhere else than the
# machine this was written on. Under target/, which git ignores.
OUT=${OUT:-$ROOT/target/loss-test/LOSS-TEST-RESULTS.md}
mkdir -p "$(dirname "$OUT")"
LEVELS=("$@")
[[ ${#LEVELS[@]} -eq 0 ]] && LEVELS=(0 5 10 20)

# Allocate every port at once, all sockets held until the ports are printed:
# bind-close-pick repeatedly can hand out the same port twice.
pick_ports() {
  python3 - <<'PY'
import socket
socks = []
ports = []
for _ in range(6):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("127.0.0.1", 0))
    socks.append(s)
    ports.append(s.getsockname()[1])
print(*ports)
PY
}

CHILDREN=()
cleanup() { for p in "${CHILDREN[@]:-}"; do kill -9 "$p" 2>/dev/null; done; }
trap cleanup EXIT

run_one() {
  local loss=$1
  local WORK
  WORK=$(mktemp -d)
  local PIDS=()
  CHILDREN=()
  local API ING EGR SRTLA PROXY_PORT SRT_PORT
  read -r API ING EGR SRTLA PROXY_PORT SRT_PORT <<< "$(pick_ports)"
  cat > "$WORK/c.toml" <<EOF
[ingest]
listen = "127.0.0.1:$ING"
latency_ms = 500
peer_latency_ms = 500
[egress]
listen = "127.0.0.1:$EGR"
latency_ms = 500
[srtla]
enabled = true
listen = "127.0.0.1:$SRTLA"
[api]
listen = "127.0.0.1:$API"
[database]
path = "$WORK/s.db"
create_if_missing = true
[server]
worker_threads = 1
shutdown_grace = "1s"
EOF
  "$SERVER" --config "$WORK/c.toml" > "$WORK/srv.log" 2>&1 & PIDS+=($!); CHILDREN+=($!)
  for _ in $(seq 1 100); do curl -fsS "http://127.0.0.1:$API/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  local ADMIN KEY
  ADMIN=$(grep -o 'ak_[A-Z2-7]*' "$WORK/srv.log" | head -1)
  KEY=$(curl -fsS -X POST "http://127.0.0.1:$API/api/v1/streams" -H "authorization: Bearer $ADMIN" \
    -H 'content-type: application/json' -d '{"name":"loss","player_keys":["play_loss"]}' \
    | sed -n 's/.*"publisher_key":"\([^"]*\)".*/\1/p')
  # The proxy sits in front of whatever the encoder side publishes to: the
  # SRTLA port (behind srtla_send) or the SRT ingest port directly.
  local TARGET=$SRTLA
  [[ "$TRANSPORT" = srt ]] && TARGET=$ING
  python3 "$PROXY" "$PROXY_PORT" 127.0.0.1 "$TARGET" 42 "$loss" 0 "${REORDER:-3}" > "$WORK/proxy.log" 2>&1 & PIDS+=($!); CHILDREN+=($!)
  sleep 0.3
  if [[ "$TRANSPORT" = srt ]]; then
    # No SRTLA sender: ffmpeg publishes plain SRT into the proxy.
    SRT_PORT=$PROXY_PORT
  else
    printf '127.0.0.1\n127.0.0.2\n' > "$WORK/ips.txt"
    RUST_LOG=info "$SENDER" --listen-addr 127.0.0.1 "$SRT_PORT" 127.0.0.1 "$PROXY_PORT" "$WORK/ips.txt" > "$WORK/sender.log" 2>&1 & PIDS+=($!); CHILDREN+=($!)
    for _ in $(seq 1 150); do grep -q 'connection established' "$WORK/sender.log" && break; sleep 0.1; done
    if ! grep -q 'connection established' "$WORK/sender.log"; then
      echo "FAIL: the sender never registered with the receiver"
      tail -8 "$WORK/sender.log"
      tail -8 "$WORK/srv.log"
      return 1
    fi
  fi

  ffmpeg -hide_banner -loglevel error -re -f lavfi -i "testsrc=size=320x240:rate=25,format=yuv420p" \
    -c:v libx264 -preset ultrafast -tune zerolatency -b:v 800k -t 25 \
    -f mpegts "srt://127.0.0.1:$SRT_PORT?streamid=$KEY&mode=caller&latency=500" > "$WORK/ff.log" 2>&1 & PIDS+=($!); CHILDREN+=($!)
  # Start the player only once the publisher is live: a player that joins before
  # the first keyframe writes nothing, which would look like a broken chain.
  for _ in $(seq 1 100); do
    if curl -fsS "http://127.0.0.1:$API/api/v1/stats/$KEY" -H "authorization: Bearer $ADMIN" 2>/dev/null \
        | grep -q '"state":"live"'; then
      break
    fi
    sleep 0.1
  done
  ffmpeg -hide_banner -loglevel error -i "srt://127.0.0.1:$EGR?streamid=play_loss&mode=caller&latency=500" \
    -t 12 -c copy -f mpegts "$WORK/received.ts" > "$WORK/player.log" 2>&1
  local SIZE
  SIZE=$(stat -c %s "$WORK/received.ts" 2>/dev/null || echo 0)
  echo "$TRANSPORT, loss ${loss}%: player received ${SIZE} bytes"
  # 10#: [[ ]] compares arithmetically, where a leading 0 is octal; the sign
  # is stripped first, since 10#+2000 is an arithmetic error.
  if [[ -n "${MIN_BYTES:-}" ]] && [[ "$SIZE" -lt $((10#${MIN_BYTES#+})) ]]; then
    echo "FAIL: ${loss}% loss left only ${SIZE} bytes at the player (minimum $MIN_BYTES)"
    echo "--- sender ---"; tail -6 "$WORK/sender.log" 2>/dev/null
    echo "--- encoder ---"; tail -4 "$WORK/ff.log" 2>/dev/null
    echo "--- player ---"; tail -4 "$WORK/player.log" 2>/dev/null
    echo "--- server ---"; tail -6 "$WORK/srv.log" 2>/dev/null
    for p in "${PIDS[@]}"; do kill -9 "$p" 2>/dev/null; done
    rm -rf "$WORK"
    return 1
  fi
  for p in "${PIDS[@]}"; do kill -9 "$p" 2>/dev/null; done
  rm -rf "$WORK"
}

{
  echo "# Loss and reordering results ($TRANSPORT)"
  echo
  echo "Generated by \`scripts/loss-test.sh\` on $(date -u +%Y-%m-%dT%H:%MZ)."
  echo "The proxy drops and reorders, it does not shape delay: no \`tc netem\` equivalent for jitter."
  echo
  echo '```'
} > "$OUT"
fail=0
for level in "${LEVELS[@]}"; do
  # pipefail is set, so a failed level fails the pipeline even though tee succeeds.
  run_one "$level" | tee -a "$OUT" || fail=1
done
echo '```' >> "$OUT"
exit "$fail"
