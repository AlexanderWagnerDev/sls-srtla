#!/bin/bash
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
# A run that delivers nothing is a failure even when the caller sets no floor.
MIN_BYTES=${MIN_BYTES:-1000}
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
held = []
ports = []
for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM, socket.SOCK_DGRAM,
             socket.SOCK_DGRAM, socket.SOCK_DGRAM, socket.SOCK_DGRAM):
    s = socket.socket(socket.AF_INET, kind)
    s.bind(("127.0.0.1", 0))
    held.append(s)
    ports.append(s.getsockname()[1])
print(*ports)
PY
}

CHILDREN=()
WORK=""
RESULT_FILE=""
stop_children() {
  for p in "${CHILDREN[@]:-}"; do kill -9 "$p" 2>/dev/null || true; done
  CHILDREN=()
  if [[ -n "$WORK" ]]; then
    rm -rf "$WORK"
    WORK=""
  fi
}
cleanup() {
  stop_children
  if [[ -n "$RESULT_FILE" ]]; then rm -f "$RESULT_FILE"; fi
}
trap cleanup EXIT

run_one() {
  local loss=$1
  WORK=$(mktemp -d)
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
  "$SERVER" --config "$WORK/c.toml" > "$WORK/srv.log" 2>&1 &
  local server_pid=$!
  CHILDREN+=("$server_pid")
  local ready=0
  for _ in $(seq 1 100); do
    if curl -fsS "http://127.0.0.1:$API/healthz" >/dev/null 2>&1; then
      ready=1
      break
    fi
    if ! kill -0 "$server_pid" 2>/dev/null; then break; fi
    sleep 0.1
  done
  if [[ "$ready" -ne 1 ]] || ! curl -fsS "http://127.0.0.1:$API/healthz" >/dev/null 2>&1; then
    echo "FAIL: the server did not start"
    cat "$WORK/srv.log" 2>/dev/null
    stop_children
    return 1
  fi
  local ADMIN KEY
  ADMIN=$(grep -o 'ak_[A-Z2-7]*' "$WORK/srv.log" | head -1 || true)
  if [[ -z "$ADMIN" ]]; then
    echo "FAIL: no admin key in the server log"
    cat "$WORK/srv.log"
    stop_children
    return 1
  fi
  KEY=$(curl -fsS -X POST "http://127.0.0.1:$API/api/v1/streams" -H "authorization: Bearer $ADMIN" \
    -H 'content-type: application/json' -d '{"name":"loss","player_keys":["play_loss"]}' \
    | sed -n 's/.*"publisher_key":"\([^"]*\)".*/\1/p')
  if [[ -z "$KEY" ]]; then
    echo "FAIL: the stream was not created"
    tail -8 "$WORK/srv.log" 2>/dev/null
    stop_children
    return 1
  fi
  # The proxy sits in front of whatever the encoder side publishes to: the
  # SRTLA port (behind srtla_send) or the SRT ingest port directly.
  local TARGET=$SRTLA
  [[ "$TRANSPORT" = srt ]] && TARGET=$ING
  python3 "$PROXY" "$PROXY_PORT" 127.0.0.1 "$TARGET" 42 "$loss" 0 "${REORDER:-3}" > "$WORK/proxy.log" 2>&1 &
  CHILDREN+=($!)
  sleep 0.3
  if [[ "$TRANSPORT" = srt ]]; then
    # No SRTLA sender: ffmpeg publishes plain SRT into the proxy.
    SRT_PORT=$PROXY_PORT
  else
    printf '127.0.0.1\n127.0.0.2\n' > "$WORK/ips.txt"
    RUST_LOG=info "$SENDER" --listen-addr 127.0.0.1 "$SRT_PORT" 127.0.0.1 "$PROXY_PORT" "$WORK/ips.txt" > "$WORK/sender.log" 2>&1 &
    local sender_pid=$!
    CHILDREN+=("$sender_pid")
    local registered=0
    for _ in $(seq 1 150); do
      if grep -q 'connection established' "$WORK/sender.log" 2>/dev/null; then
        registered=1
        break
      fi
      if ! kill -0 "$sender_pid" 2>/dev/null; then break; fi
      sleep 0.1
    done
    if [[ "$registered" -ne 1 ]]; then
      echo "FAIL: the sender never registered with the receiver"
      tail -8 "$WORK/sender.log" 2>/dev/null
      tail -8 "$WORK/srv.log" 2>/dev/null
      stop_children
      return 1
    fi
  fi

  ffmpeg -hide_banner -loglevel error -re -f lavfi -i "testsrc=size=320x240:rate=25,format=yuv420p" \
    -c:v libx264 -preset ultrafast -tune zerolatency -b:v 800k -t 25 \
    -f mpegts "srt://127.0.0.1:$SRT_PORT?streamid=$KEY&mode=caller&latency=500" > "$WORK/ff.log" 2>&1 &
  CHILDREN+=($!)
  # Start the player only once the publisher is live: a player that joins before
  # the first keyframe writes nothing, which would look like a broken chain.
  local live=0
  for _ in $(seq 1 100); do
    if curl -fsS "http://127.0.0.1:$API/api/v1/stats/$KEY" -H "authorization: Bearer $ADMIN" 2>/dev/null \
        | grep -q '"state":"live"'; then
      live=1
      break
    fi
    sleep 0.1
  done
  if [[ "$live" -ne 1 ]]; then
    echo "FAIL: the publisher never became live at ${loss}% loss"
    tail -6 "$WORK/ff.log" 2>/dev/null
    tail -6 "$WORK/srv.log" 2>/dev/null
    stop_children
    return 1
  fi
  local player_rc=0
  ffmpeg -hide_banner -loglevel error -i "srt://127.0.0.1:$EGR?streamid=play_loss&mode=caller&latency=500" \
    -t 12 -c copy -f mpegts "$WORK/received.ts" > "$WORK/player.log" 2>&1 || player_rc=$?
  local SIZE
  SIZE=$(stat -c %s "$WORK/received.ts" 2>/dev/null || echo 0)
  echo "$TRANSPORT, loss ${loss}%: player received ${SIZE} bytes"
  # 10#: [[ ]] compares arithmetically, where a leading 0 is octal; the sign
  # is stripped first, since 10#+2000 is an arithmetic error.
  if [[ "$player_rc" -ne 0 ]] || [[ "$SIZE" -lt $((10#${MIN_BYTES#+})) ]]; then
    echo "FAIL: ${loss}% loss left ${SIZE} bytes at the player (minimum $MIN_BYTES, player exit $player_rc)"
    echo "--- sender ---"; tail -6 "$WORK/sender.log" 2>/dev/null
    echo "--- encoder ---"; tail -4 "$WORK/ff.log" 2>/dev/null
    echo "--- player ---"; tail -4 "$WORK/player.log" 2>/dev/null
    echo "--- server ---"; tail -6 "$WORK/srv.log" 2>/dev/null
    stop_children
    return 1
  fi
  stop_children
  return 0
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
  # Run in this shell (not a pipeline subshell) so child PIDs reach cleanup.
  RESULT_FILE=$(mktemp)
  if run_one "$level" > "$RESULT_FILE"; then :; else fail=1; fi
  if ! cat "$RESULT_FILE" >> "$OUT"; then
    echo "FAIL: cannot append results to $OUT" >&2
    fail=1
  fi
  cat "$RESULT_FILE" || true
  rm -f "$RESULT_FILE"
  RESULT_FILE=""
done
echo '```' >> "$OUT"
exit "$fail"
