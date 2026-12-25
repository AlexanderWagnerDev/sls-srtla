#!/bin/bash
# Protocol conformance: start the server, probe it over real UDP, assert the
# rules. This is the black-box evidence turned into a regression gate.
#
# Usage: scripts/conformance-check.sh <path-to-sls-srtla>
set -uo pipefail
SERVER=${1:?usage: conformance-check.sh <server-binary>}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK=$(mktemp -d)
PID=
cleanup() { [[ -n "${PID:-}" ]] && kill -9 "$PID" 2>/dev/null; rm -rf "$WORK"; }
trap cleanup EXIT

# Allocate all four ports together so no port is handed out twice.
# The API is TCP; the three SRT/SRTLA listeners are UDP.
read -r API ING EGR SRTLA <<<"$(python3 - <<'PY'
import socket
socks, ports = [], []
for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM, socket.SOCK_DGRAM, socket.SOCK_DGRAM):
    s = socket.socket(socket.AF_INET, kind)
    s.bind(("127.0.0.1", 0))
    socks.append(s)
    ports.append(s.getsockname()[1])
print(*ports)
PY
)"

cat > "$WORK/c.toml" <<EOF
[ingest]
listen = "127.0.0.1:$ING"

[egress]
listen = "127.0.0.1:$EGR"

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

"$SERVER" --config "$WORK/c.toml" > "$WORK/server.log" 2>&1 &
PID=$!
for _ in $(seq 1 100); do
  curl -fsS "http://127.0.0.1:$API/healthz" >/dev/null 2>&1 && break
  sleep 0.1
done
if ! curl -fsS "http://127.0.0.1:$API/healthz" >/dev/null 2>&1; then
  echo "FAIL: the server did not start"
  cat "$WORK/server.log"
  exit 1
fi

PROBE_OUT="$WORK/probe.json" python3 "$ROOT/scripts/probe.py" \
  127.0.0.1 "$SRTLA" > "$WORK/probe.log" 2>&1
probe_status=$?
python3 "$ROOT/scripts/check_probe.py" "$WORK/probe.json"
check_status=$?

if [[ "$probe_status" -ne 0 ]] || [[ "$check_status" -ne 0 ]]; then
  echo
  echo "--- probe transcript ---"
  grep -E '^OBS' "$WORK/probe.log" | cut -c1-160
  echo "--- server log (last 10) ---"
  tail -10 "$WORK/server.log"
  exit 1
fi
