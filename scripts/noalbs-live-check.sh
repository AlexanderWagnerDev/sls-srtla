#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
#
# NOALBS live check: run the real NOALBS binary against a real server.
#
#   noalbs-live-check.sh <noalbs-binary> [server-binary]
#
# The server gets a stream and a live publisher, an obs-websocket mock answers
# NOALBS's OBS connection, and NOALBS is run twice: once with the SLS stats
# shape (SrtLiveServer adapter) and once with the OpenIRL shape. A run passes
# when NOALBS parsed the stats ("type: Normal") from the expected server
# ("Last used server set to Some(...)"), which is the adapter's own verdict,
# not a re-implementation of it.
#
# MUSL_LIB_DIR: when the NOALBS binary is the musl release build, point this at
# a directory holding ld-musl-x86_64.so.1 and its libraries; the binary is then
# started through that loader. NOALBS_RUN_S sets the seconds per run (25).
set -euo pipefail

NOALBS_BIN=${1:?path to the NOALBS binary}
BIN=${2:-target/release/sls-srtla}
MUSL_LIB_DIR=${MUSL_LIB_DIR:-}
NOALBS_RUN_S=${NOALBS_RUN_S:-25}
WORK=$(mktemp -d)
ROOT=$(cd "$(dirname "$0")/.." && pwd)

read -r PORT_API PORT_MOCK PORT_INGEST PORT_EGRESS <<<"$(python3 - <<'PY'
import socket
socks, ports = [], []
for kind in (socket.SOCK_STREAM, socket.SOCK_STREAM, socket.SOCK_DGRAM, socket.SOCK_DGRAM):
    s = socket.socket(socket.AF_INET, kind); s.bind(("127.0.0.1", 0))
    socks.append(s); ports.append(s.getsockname()[1])
print(*ports)
PY
)"

cleanup() {
  [[ -n "${PUB_PID:-}" ]] && kill "$PUB_PID" 2>/dev/null || true
  [[ -n "${MOCK_PID:-}" ]] && kill "$MOCK_PID" 2>/dev/null || true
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
enabled = false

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

echo "== start server"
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
  -d '{"name":"noalbs-live","publisher_key":"live_noalbs_test","player_keys":["play_noalbs_test"],"stats_key":"sts_noalbs_test"}' \
  > "$WORK/stream.json"
PUBLISHER=live_noalbs_test
STATS=sts_noalbs_test

echo "== publish media"
ffmpeg -hide_banner -loglevel warning -re -f lavfi -i testsrc2=size=640x360:rate=30 \
  -c:v libx264 -preset ultrafast -tune zerolatency -t 180 \
  -f mpegts "srt://127.0.0.1:$PORT_INGEST?streamid=$PUBLISHER" > "$WORK/publisher.log" 2>&1 &
PUB_PID=$!

for _ in $(seq 1 40); do
  sls=$(curl -fsS "http://127.0.0.1:$PORT_API/stats?key=$STATS&slsstats" 2>/dev/null || true)
  if echo "$sls" | grep -q '"bitrate":[1-9]' && ! echo "$sls" | grep -q '"rtt":null'; then
    break
  fi
  sleep 1
done

echo "== start the OBS mock"
node "$ROOT/scripts/obs-mock.js" "$PORT_MOCK" > "$WORK/obs-mock.log" 2>&1 &
MOCK_PID=$!
# Wait for the listener, not a fixed sleep: node needs a moment to bind.
for _ in $(seq 1 50); do
  grep -q 'obs-mock listening' "$WORK/obs-mock.log" 2>/dev/null && break
  sleep 0.1
done

# NOALBS reads config.json from its working directory.
cat > "$WORK/config.template.json" <<'JSON'
{
  "logToFile": false,
  "user": { "id": null, "name": "NOALBSbot", "passwordHash": null },
  "switcher": {
    "bitrateSwitcherEnabled": true,
    "onlySwitchWhenStreaming": false,
    "instantlySwitchOnRecover": true,
    "autoSwitchNotification": false,
    "retryAttempts": 5,
    "triggers": { "low": 450, "rtt": 1500, "offline": 400 },
    "switchingScenes": { "normal": "LIVE", "low": "LOW", "offline": "BRB" },
    "streamServers": []
  },
  "software": {
    "type": "Obs", "host": "localhost", "password": "password", "port": 4455,
    "collections": { "twitch": { "profile": "twitch", "collection": "twitch_scenes" } }
  },
  "chat": {
    "platform": "Twitch", "username": "NOALBSbot", "admins": [], "ignoreUsers": [],
    "language": "EN", "prefix": "!", "enablePublicCommands": true, "enableModCommands": true,
    "enableAutoStopStreamOnHostOrRaid": true, "announceRaidOnAutoStop": true,
    "commands": {
      "Fix": { "permission": "Mod", "userPermissions": null, "alias": ["f"] },
      "Switch": { "permission": "Mod", "userPermissions": null, "alias": ["ss"] },
      "Bitrate": { "permission": null, "userPermissions": null, "alias": ["b"] }
    }
  },
  "optionalScenes": { "starting": "STARTING", "ending": "ENDING", "privacy": "PRIVACY", "refresh": "REFRESH" },
  "optionalOptions": {
    "twitchTranscodingCheck": false, "twitchTranscodingRetries": 5,
    "twitchTranscodingDelaySeconds": 15, "offlineTimeout": null,
    "recordWhileStreaming": false, "switchToStartingSceneOnStreamStart": false,
    "switchFromStartingSceneToLiveScene": false
  }
}
JSON

RUNNER=()
if [[ -n "$MUSL_LIB_DIR" ]]; then
  RUNNER=("$MUSL_LIB_DIR/ld-musl-x86_64.so.1" --library-path "$MUSL_LIB_DIR")
fi

fail=0
for kind in sls openirl; do
  name="SLS (slsstats)"
  url="http://127.0.0.1:$PORT_API/stats?key=$STATS&slsstats"
  if [[ "$kind" = openirl ]]; then
    name="OpenIRL (openirlstats)"
    url="http://127.0.0.1:$PORT_API/stats?key=$STATS&openirlstats"
  fi
  mkdir -p "$WORK/$kind"
  python3 - "$WORK/config.template.json" "$WORK/$kind/config.json" "$kind" "$url" live "$PORT_MOCK" <<'PY'
import json, sys
src, dst, kind, url, publisher, mock = sys.argv[1:7]
cfg = json.load(open(src))
if kind == "sls":
    # The SLS body is keyed under the fixed publisher name "live".
    server = {"type": "SrtLiveServer", "statsUrl": url, "publisher": publisher}
    name = "SLS (slsstats)"
else:
    server = {"type": "OpenIRL", "statsUrl": url}
    name = "OpenIRL (openirlstats)"
cfg["switcher"]["streamServers"] = [{
    "streamServer": server, "name": name, "priority": 0,
    "overrideScenes": None, "dependsOn": None, "enabled": True,
}]
cfg["software"]["port"] = int(mock)
json.dump(cfg, open(dst, "w"), indent=2)
PY

  echo "== NOALBS with the $kind shape"
  ( cd "$WORK/$kind" && RUST_LOG=noalbs=debug timeout "$NOALBS_RUN_S" "${RUNNER[@]}" "$NOALBS_BIN" ) \
    > "$WORK/$kind/noalbs.log" 2>&1 || true
  log="$WORK/$kind/noalbs.log"
  if ! grep -q 'type: Normal' "$log"; then
    echo "FAIL ($kind): NOALBS never read the stats as normal"
    echo "--- NOALBS log (tail) ---"
    tail -30 "$log" || true
    fail=1
    continue
  fi
  if ! grep -q "Last used server set to Some(\"$name\")" "$log"; then
    echo "FAIL ($kind): NOALBS did not use $name"
    grep -E 'Last used server' "$log" | tail -3 || true
    fail=1
    continue
  fi
  echo "ok ($kind): NOALBS parsed the $kind stats from $name"
done

if [[ "$fail" -ne 0 ]]; then
  echo "NOALBS LIVE CHECK FAILED"
  exit 1
fi
echo "NOALBS LIVE OK"
