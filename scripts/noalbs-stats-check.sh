#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
#
# NOALBS stats compatibility: the three shapes NOALBS's adapters read must stay
# parseable. This starts the server, publishes media, fetches /stats in the
# default, SLS and OpenIRL shapes and checks the field types the adapters
# deserialize. With SRTLA_SEND set, the publisher is bonded through SRTLA and
# the per-link fields are checked too.
#
#   noalbs-stats-check.sh [server-binary]
#
# Adapter source of truth (both deserialize strictly):
#   NOALBS src/stream_servers/sls.rs      - rtt and mbpsRecvRate are plain
#                                           numbers, not nullable
#   NOALBS src/stream_servers/openirl.rs  - rtt and latency are optional
set -euo pipefail

BIN=${1:-target/release/sls-srtla}
SRTLA_SEND=${SRTLA_SEND:-}
WORK=$(mktemp -d)

# One free port per use. Held open together so they are distinct.
read -r PORT_API PORT_INGEST PORT_EGRESS PORT_SRTLA PORT_LOCAL <<<"$(python3 - <<'PY'
import socket
socks, ports = [], []
for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM, socket.SOCK_DGRAM, socket.SOCK_DGRAM, socket.SOCK_DGRAM):
    s = socket.socket(socket.AF_INET, kind); s.bind(("127.0.0.1", 0))
    socks.append(s); ports.append(s.getsockname()[1])
print(*ports)
PY
)"

cleanup() {
  [[ -n "${PUB_PID:-}" ]] && kill "$PUB_PID" 2>/dev/null || true
  [[ -n "${SEND_PID:-}" ]] && kill "$SEND_PID" 2>/dev/null || true
  [[ -n "${PID:-}" ]] && kill -TERM "$PID" 2>/dev/null || true
  wait 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT

cat > "$WORK/config.toml" <<EOF
[ingest]
listen = "127.0.0.1:$PORT_INGEST"
latency_ms = 500

[egress]
listen = "127.0.0.1:$PORT_EGRESS"
latency_ms = 500

[srtla]
enabled = true
listen = "127.0.0.1:$PORT_SRTLA"
log_links = true

[api]
listen = "127.0.0.1:$PORT_API"

[database]
path = "$WORK/streams.db"
create_if_missing = true
import_sls = false

[server]
worker_threads = 1
shutdown_grace = "1s"

[limits]
bitrate_window = "2s"
EOF

echo "== start"
"$BIN" --config "$WORK/config.toml" > "$WORK/server.log" 2>&1 &
PID=$!
for _ in $(seq 1 100); do
  curl -fsS "http://127.0.0.1:$PORT_API/healthz" >/dev/null 2>&1 && break
  if ! kill -0 "$PID" 2>/dev/null; then
    echo "server exited during startup:"; cat "$WORK/server.log"; exit 1
  fi
  sleep 0.1
done
ADMIN=$(grep -o 'ak_[A-Z2-7]*' "$WORK/server.log" | head -1)
[[ -n "$ADMIN" ]] || { echo "no admin key in the log"; cat "$WORK/server.log"; exit 1; }

echo "== create a stream"
curl -fsS -X POST "http://127.0.0.1:$PORT_API/api/v1/streams" \
  -H "authorization: Bearer $ADMIN" -H 'content-type: application/json' \
  -d '{"name":"noalbs-stats","publisher_key":"live_noalbs_test","player_keys":["play_noalbs_test"],"stats_key":"sts_noalbs_test"}' \
  > "$WORK/stream.json"
PUBLISHER=live_noalbs_test
STATS=sts_noalbs_test

echo "== publish media"
if [[ -n "$SRTLA_SEND" ]]; then
  # One loopback uplink; the sender registers with the SRTLA receiver first.
  # RUST_LOG=info is what makes it log "connection established".
  printf '127.0.0.1\n' > "$WORK/uplinks.txt"
  RUST_LOG=info "$SRTLA_SEND" --listen-addr 127.0.0.1 "$PORT_LOCAL" 127.0.0.1 "$PORT_SRTLA" "$WORK/uplinks.txt" \
    > "$WORK/sender.log" 2>&1 &
  SEND_PID=$!
  # The sender refuses an encoder until its registration completed: it adopts
  # the SRT session and resets its ACK state, so an earlier connect fails.
  ESTABLISHED=0
  for _ in $(seq 1 150); do
    if grep -q 'connection established' "$WORK/sender.log" 2>/dev/null; then ESTABLISHED=1; break; fi
    if ! kill -0 "$SEND_PID" 2>/dev/null; then break; fi
    sleep 0.1
  done
  if [[ "$ESTABLISHED" -ne 1 ]]; then
    echo "the SRTLA sender never registered"; cat "$WORK/sender.log"; exit 1
  fi
  PUBLISH_URL="srt://127.0.0.1:$PORT_LOCAL?streamid=$PUBLISHER"
  EXPECT_LINKS=1
else
  PUBLISH_URL="srt://127.0.0.1:$PORT_INGEST?streamid=$PUBLISHER"
  EXPECT_LINKS=0
fi
ffmpeg -hide_banner -loglevel warning -re -f lavfi -i testsrc2=size=640x360:rate=30 \
  -c:v libx264 -preset ultrafast -tune zerolatency -t 120 \
  -f mpegts "$PUBLISH_URL" > "$WORK/publisher.log" 2>&1 &
PUB_PID=$!

echo "== wait for live media"
for _ in $(seq 1 40); do
  sls=$(curl -fsS "http://127.0.0.1:$PORT_API/stats?key=$STATS&slsstats" 2>/dev/null || true)
  if echo "$sls" | grep -q '"bitrate":[1-9]' && ! echo "$sls" | grep -q '"rtt":null'; then
    break
  fi
  sleep 1
done

echo "== fetch the three shapes"
curl -fsS "http://127.0.0.1:$PORT_API/stats?key=$STATS" > "$WORK/default.json"
curl -fsS "http://127.0.0.1:$PORT_API/stats?key=$STATS&slsstats" > "$WORK/sls.json"
curl -fsS "http://127.0.0.1:$PORT_API/stats?key=$STATS&openirlstats" > "$WORK/openirl.json"

echo "== a wrong key is 404 (NOALBS reads that as offline)"
code=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT_API/stats?key=wrongkey123")
[[ "$code" = "404" ]] || { echo "expected 404, got $code"; exit 1; }

python3 - "$WORK/default.json" "$WORK/sls.json" "$WORK/openirl.json" "$EXPECT_LINKS" <<'PY'
import json, sys

default = json.load(open(sys.argv[1]))
sls = json.load(open(sys.argv[2]))
openirl = json.load(open(sys.argv[3]))
expect_links = sys.argv[4] == "1"

def num(v, name):
    # bool is an int in Python but never a valid stat value.
    assert isinstance(v, (int, float)) and not isinstance(v, bool), f"{name}: not a number: {v!r}"
    return v

# stats.v1
assert default["schema"] == "stats.v1", default["schema"]
assert default["state"] == "live", default["state"]
assert num(default["rtt_ms"], "rtt_ms") > 0, "rtt_ms must be measured"
assert num(default["bitrate_kbps"], "bitrate_kbps") > 0

if expect_links:
    links = default["links"]
    assert links, "an SRTLA publisher must report per-link stats"
    for link in links:
        assert link["link_id"], "link_id"
        assert link["state"] == "active", link["state"]
        assert num(link["uptime_s"], "link.uptime_s") >= 0
        assert num(link["throughput_kbps"], "link.throughput_kbps") > 0
        assert num(link["jitter_ms"], "link.jitter_ms") >= 0
        assert link["rtt_est_method"] == "keepalive", link["rtt_est_method"]
else:
    assert default.get("links") is None, "a plain SRT publisher has no links"

# SLS: the SrtLiveServer adapter deserializes every field as a plain number.
# The body is keyed under the fixed publisher name "live", not the stream key.
p = sls["publishers"]["live"]
for field in ("bitrate", "pktRcvLoss", "pktRcvDrop", "bytesRcvLoss", "bytesRcvDrop", "msRcvBuf", "uptime"):
    num(p[field], f"sls.{field}")
for field in ("mbpsBandwidth", "mbpsRecvRate", "rtt"):
    assert isinstance(p[field], float), f"sls.{field} must be a number, not {p[field]!r}"

# OpenIRL: rtt and latency are optional there, the rest is required.
p = openirl["publisher"]
for field in ("bitrate", "buffer", "dropped_pkts", "uptime"):
    num(p[field], f"openirl.{field}")
for field in ("rtt", "latency"):
    if field in p and p[field] is not None:
        num(p[field], f"openirl.{field}")

print("ok: default, SLS and OpenIRL shapes parse with the adapters' types")
if expect_links:
    print(f"ok: {len(links)} SRTLA link(s) reported per uplink")
PY

echo "NOALBS STATS OK"
