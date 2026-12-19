#!/bin/bash
# End-to-end: a real Android streaming app publishes to this server, through
# SRTLA or plain SRT (PROFILE_TRANSPORT, default srtla).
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
cleanup() { bash "$ROOT/scripts/interop-server.sh" stop "$WORK"; rm -rf "$WORK"; }
trap cleanup EXIT

# The profile (PROFILE_LATENCY_MS, PROFILE_LIMIT_KBPS, PROFILE_EXPECT) comes from
# the environment; see interop-server.sh. The app streams at its own default
# bitrate: the over-limit profile sets the server's limit below it.
bash "$ROOT/scripts/interop-server.sh" start "$SERVER" "$WORK" || exit 1
# shellcheck disable=SC1091
. "$WORK/env"
echo "server on 10.0.2.2:$PUBLISH_PORT ($TRANSPORT), stream key $KEY"

before=$(adb shell pm list packages -3 | sort)
if [[ "$KIND" = "xapk" ]]; then
  unzip -o -q "$APP" -d "$WORK/xapk"
  adb install-multiple -r "$WORK"/xapk/*.apk
else
  adb install -r "$APP"
fi
after=$(adb shell pm list packages -3 | sort)
PKG=$(comm -13 <(echo "$before") <(echo "$after") | sed 's/package://' | head -1)
[[ -n "$PKG" ]] || { echo "::error::no package appeared after install"; exit 1; }
echo "installed $PKG"
# First-run dialogs: grant what the app declares, ignore the rest.
# Notifications are asked for on first start from API 33 on (IRL4YOU Cam).
for perm in android.permission.CAMERA android.permission.RECORD_AUDIO \
            android.permission.POST_NOTIFICATIONS; do
  adb shell pm grant "$PKG" "$perm" 2>/dev/null
done

# The UI script is best effort: the server's assertion below decides. A failure
# here is still annotated, so a red job names the UI step that went wrong.
if ! TRANSPORT=$TRANSPORT python3 "$ROOT/scripts/android-app-stream.py" "$PKG" "$KEY" "$PUBLISH_PORT"; then
  echo "::warning::the app UI script for $PKG failed; see its last step above"
fi

bash "$ROOT/scripts/interop-server.sh" assert "$WORK" 60
rc=$?

if [[ -n "$ARTIFACTS" ]]; then
  mkdir -p "$ARTIFACTS"
  adb exec-out screencap -p > "$ARTIFACTS/android-final.png" 2>/dev/null
  adb logcat -d > "$ARTIFACTS/android-logcat.txt" 2>/dev/null
  adb shell uiautomator dump /sdcard/ui.xml >/dev/null 2>&1
  adb shell cat /sdcard/ui.xml > "$ARTIFACTS/android-ui.xml" 2>/dev/null
  cp "$WORK/server.log" "$ARTIFACTS/android-server.log" 2>/dev/null
  cp "$WORK/config.toml" "$ARTIFACTS/server-config.toml" 2>/dev/null
fi

if [[ "$rc" -ne 0 ]]; then
  echo "--- app logcat ---"
  adb logcat -d | grep -iE "srt|stream|error" | tail -20
fi
exit "$rc"
