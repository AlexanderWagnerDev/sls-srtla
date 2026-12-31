#!/bin/bash
# Live smoke test: start the release binary with a development configuration,
# create a stream through the API, verify the stats route and the metrics, and
# stop the server with SIGTERM.
#
# It is a shell script on purpose: this is the only way to exercise the real
# signal path and the real process lifecycle, which unit tests cannot.
set -euo pipefail

BIN=${1:-target/release/sls-srtla}
WORK=$(mktemp -d)
PORT_API=18080
PORT_INGEST=14001
PORT_EGRESS=14000
PORT_SRTLA=15000

cleanup() {
  if [[ -n "${PID:-}" ]] && kill -0 "$PID" 2>/dev/null; then
    kill -TERM "$PID" 2>/dev/null || true
    # A stopped process handles SIGTERM only after it resumes.
    kill -CONT "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
  fi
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
listen = "127.0.0.1:$PORT_SRTLA"
enabled = true

[api]
listen = "127.0.0.1:$PORT_API"

[database]
path = "$WORK/streams.db"
create_if_missing = true
import_sls = false

[server]
shutdown_grace = "2s"
worker_threads = 1
EOF

echo "== start"
"$BIN" --config "$WORK/config.toml" > "$WORK/out.log" 2>&1 &
PID=$!

for _ in $(seq 1 100); do
  if curl -fsS "http://127.0.0.1:$PORT_API/healthz" >/dev/null 2>&1; then break; fi
  if ! kill -0 "$PID" 2>/dev/null; then
    echo "server exited during startup:"; cat "$WORK/out.log"; exit 1
  fi
  sleep 0.1
done

echo "== health"
curl -fsS "http://127.0.0.1:$PORT_API/healthz" | tee "$WORK/health.json"
grep -q '"status":"ok"' "$WORK/health.json"

ADMIN=$(grep -o 'ak_[A-Z2-7]*' "$WORK/out.log" | head -1 || true)
if [[ -z "$ADMIN" ]]; then echo "no admin key in the log"; cat "$WORK/out.log"; exit 1; fi

echo
echo "== create a stream"
curl -fsS -X POST "http://127.0.0.1:$PORT_API/api/v1/streams" \
  -H "authorization: Bearer $ADMIN" \
  -H 'content-type: application/json' \
  -d '{"player_keys":["play_smoke"]}' \
  | tee "$WORK/created.json"
grep -q '"publisher_key":"live_' "$WORK/created.json"
PUBLISHER=$(sed -n 's/.*"publisher_key":"\([^"]*\)".*/\1/p' "$WORK/created.json")
grep -q '"stats_key":"sts_' "$WORK/created.json"
STATS=$(sed -n 's/.*"stats_key":"\([^"]*\)".*/\1/p' "$WORK/created.json")

echo
echo "== list streams"
curl -fsS "http://127.0.0.1:$PORT_API/api/v1/streams" \
  -H "authorization: Bearer $ADMIN" | tee "$WORK/list.json"
grep -q "\"publisher_key\":\"$PUBLISHER\"" "$WORK/list.json"

echo
echo "== stats with the key"
curl -fsS "http://127.0.0.1:$PORT_API/stats?key=$STATS" | tee "$WORK/stats.json"
grep -q '"schema":"stats.v1"' "$WORK/stats.json"

echo
echo "== stats without a key is 404"
code=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT_API/stats")
[[ "$code" = "404" ]] || { echo "expected 404, got $code"; exit 1; }

echo "== metrics"
curl -fsS "http://127.0.0.1:$PORT_API/metrics" > "$WORK/metrics.txt"
head -5 "$WORK/metrics.txt"
grep -q '# TYPE srt_server_up gauge' "$WORK/metrics.txt"

echo
echo "== API without a token is 401"
code=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT_API/api/v1/streams")
[[ "$code" = "401" ]] || { echo "expected 401, got $code"; exit 1; }

echo "== SRTLA answers after the process was stopped and resumed"
kill -STOP "$PID"
sleep 0.5
kill -CONT "$PID"
sleep 0.5
python3 - "$PORT_SRTLA" <<'PY'
import socket
import sys

with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
    sender.settimeout(5)
    sender.sendto(b"\x92\x00" + b"s" * 256, ("127.0.0.1", int(sys.argv[1])))
    answer = sender.recv(2048)
assert answer[:2] == b"\x92\x01", f"REG1 was answered with {answer[:2].hex()}"
PY
curl -fsS "http://127.0.0.1:$PORT_API/readyz"
echo

echo "== SIGTERM and graceful shutdown"
START=$(date +%s%N)
kill -TERM "$PID"
echo "== draining probes during shutdown grace"
DRAINING=0
for _ in $(seq 1 40); do
  code=$(curl -s -o "$WORK/draining.json" -w '%{http_code}' "http://127.0.0.1:$PORT_API/healthz" 2>/dev/null || true)
  if [[ "$code" = "503" ]] && grep -q '"status":"draining"' "$WORK/draining.json" 2>/dev/null; then
    DRAINING=1
    break
  fi
  kill -0 "$PID" 2>/dev/null || break
  sleep 0.05
done
[[ "$DRAINING" = "1" ]] || {
  echo "healthz did not report draining during shutdown grace"
  cat "$WORK/draining.json" 2>/dev/null || true
  exit 1
}
wait "$PID" || true
END=$(date +%s%N)
PID=
MS=$(( (END - START) / 1000000 ))
echo "shutdown took ${MS} ms"
[[ "$MS" -lt 12000 ]] || { echo "shutdown exceeded 12 s"; exit 1; }

echo "== database survived"
[[ -f "$WORK/streams.db" ]] || { echo "database vanished"; exit 1; }

echo "SMOKE OK"
