#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
#
# End-to-end: a real Android streaming app publishes to this SRTLA server.
#
# Starts the server on the host (the emulator reaches it at 10.0.2.2), installs
# the app, drives it with android-app-stream.py, and then asserts that a
# publisher actually arrived. The assertion is the test; the UI script is only
# the means.
#
# Usage: android-interop.sh <server-binary> <app-package> <xapk|apk> [artifact-dir]
set -uo pipefail
SERVER=${1:?server binary}
APP=${2:?app package}
KIND=${3:-apk}
ARTIFACTS=${4:-}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK=$(mktemp -d)
CHILDREN=()
cleanup() { for p in "${CHILDREN[@]:-}"; do kill -9 "$p" 2>/dev/null; done; rm -rf "$WORK"; }
trap cleanup EXIT

read -r API ING EGR SRTLA <<< "$(python3 - <<'PY'
import socket
socks, ports = [], []
for _ in range(4):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("127.0.0.1", 0))
    socks.append(s); ports.append(s.getsockname()[1])
print(*ports)
PY
)"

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
listen = "0.0.0.0:$SRTLA"
[api]
listen = "127.0.0.1:$API"
[database]
path = "$WORK/s.db"
create_if_missing = true
[server]
worker_threads = 1
shutdown_grace = "1s"
EOF

"$SERVER" --config "$WORK/c.toml" > "$WORK/srv.log" 2>&1 & CHILDREN+=($!)
for _ in $(seq 1 100); do
  curl -fsS "http://127.0.0.1:$API/healthz" >/dev/null 2>&1 && break
  sleep 0.1
done
ADMIN=$(grep -o 'ak_[A-Z2-7]*' "$WORK/srv.log" | head -1)
KEY=$(curl -fsS -X POST "http://127.0.0.1:$API/api/v1/streams" \
  -H "authorization: Bearer $ADMIN" -H 'content-type: application/json' \
  -d '{"name":"android-interop"}' | sed -n 's/.*"publisher_key":"\([^"]*\)".*/\1/p')
echo "server on 10.0.2.2:$SRTLA, stream key $KEY"

before=$(adb shell pm list packages -3 | sort)
if [ "$KIND" = "xapk" ]; then
  unzip -o -q "$APP" -d "$WORK/xapk"
  adb install-multiple -r "$WORK"/xapk/*.apk
else
  adb install -r "$APP"
fi
after=$(adb shell pm list packages -3 | sort)
PKG=$(comm -13 <(echo "$before") <(echo "$after") | sed 's/package://' | head -1)
[ -n "$PKG" ] || { echo "::error::no package appeared after install"; exit 1; }
echo "installed $PKG"
# First-run dialogs: grant what the app declares, ignore the rest.
for perm in android.permission.CAMERA android.permission.RECORD_AUDIO; do
  adb shell pm grant "$PKG" "$perm" 2>/dev/null
done

python3 "$ROOT/scripts/android-app-stream.py" "$PKG" "$KEY" "$SRTLA" || true

LIVE=0
for _ in $(seq 1 60); do
  if curl -fsS "http://127.0.0.1:$API/api/v1/streams" -H "authorization: Bearer $ADMIN" \
      | grep -q '"state":"live"'; then
    LIVE=1
    break
  fi
  sleep 1
done

if [ -n "$ARTIFACTS" ]; then
  mkdir -p "$ARTIFACTS"
  adb exec-out screencap -p > "$ARTIFACTS/android-final.png" 2>/dev/null
  adb logcat -d > "$ARTIFACTS/android-logcat.txt" 2>/dev/null
  adb shell uiautomator dump /sdcard/ui.xml >/dev/null 2>&1
  adb shell cat /sdcard/ui.xml > "$ARTIFACTS/android-ui.xml" 2>/dev/null
  cp "$WORK/srv.log" "$ARTIFACTS/android-server.log" 2>/dev/null
fi

if [ "$LIVE" -eq 1 ]; then
  echo "ok: the app published to the SRTLA server"
  curl -fsS "http://127.0.0.1:$API/api/v1/streams" -H "authorization: Bearer $ADMIN" | head -c 400; echo
  exit 0
fi
echo "::error::the app did not publish; nothing reached the server"
echo "--- server log ---"
grep -iE "reject|forbid|unknown|error" "$WORK/srv.log" | tail -10
echo "--- app logcat ---"
adb logcat -d | grep -iE "srt|stream|error" | tail -20
exit 1
