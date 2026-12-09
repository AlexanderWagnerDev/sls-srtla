#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
#
# Interop matrix, client "srtla_send": irlserver/srtla_send with two uplinks,
# fed by a paced SRT encoder at the profile's bitrate and latency.
#
# srtla_send produces no media itself: it accepts one SRT connection locally and
# spreads it over several uplinks. The encoder in front of it is
# crates/server/examples/paced_caller.rs.
#
# Usage: matrix-srtla-send.sh <srtla_send> <server> <paced_caller> [artifact-dir]
# Profile: PROFILE_LATENCY_MS, PROFILE_BITRATE_KBPS, PROFILE_LIMIT_KBPS,
#          PROFILE_EXPECT (see interop-server.sh).
set -uo pipefail
SENDER=${1:?srtla_send binary}
SERVER=${2:?server binary}
CALLER=${3:?paced_caller binary}
ARTIFACTS=${4:-}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK=$(mktemp -d)
PIDS=()
finish() {
  for p in "${PIDS[@]:-}"; do kill -9 "$p" 2>/dev/null; done
  bash "$ROOT/scripts/interop-server.sh" stop "$WORK"
  if [ -n "$ARTIFACTS" ]; then
    mkdir -p "$ARTIFACTS"
    cp "$WORK"/*.log "$WORK/config.toml" "$ARTIFACTS/" 2>/dev/null
  fi
  rm -rf "$WORK"
}
trap finish EXIT

BITRATE=${PROFILE_BITRATE_KBPS:-2500}
LATENCY=${PROFILE_LATENCY_MS:-500}

bash "$ROOT/scripts/interop-server.sh" start "$SERVER" "$WORK" || exit 1
# shellcheck disable=SC1091
. "$WORK/env"

LOCAL=$(python3 -c 'import socket;s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM);s.bind(("127.0.0.1",0));print(s.getsockname()[1])')
# Two loopback source addresses make two links. macOS only has 127.0.0.1 unless
# an alias is added, so the second uplink is added there when possible.
UPLINKS=(127.0.0.1)
if [ "$(uname)" = "Darwin" ]; then
  sudo -n ifconfig lo0 alias 127.0.0.2 up 2>/dev/null && UPLINKS+=(127.0.0.2)
else
  UPLINKS+=(127.0.0.2)
fi
printf '%s\n' "${UPLINKS[@]}" > "$WORK/uplinks.txt"
echo "== srtla_send ($(tr '\n' ' ' < "$WORK/uplinks.txt")) -> :$SRTLA"
RUST_LOG=info "$SENDER" --listen-addr 127.0.0.1 "$LOCAL" 127.0.0.1 "$SRTLA" "$WORK/uplinks.txt" \
  > "$WORK/sender.log" 2>&1 &
PIDS+=($!)

for _ in $(seq 1 150); do
  grep -q 'connection established' "$WORK/sender.log" && break
  kill -0 "${PIDS[0]}" 2>/dev/null || break
  sleep 0.1
done
if ! grep -q 'connection established' "$WORK/sender.log"; then
  echo "::error::srtla_send never registered with the server"
  tail -30 "$WORK/sender.log"
  exit 1
fi

echo "== encoder: ${BITRATE} kbit/s, latency ${LATENCY} ms"
"$CALLER" "$LOCAL" "$KEY" "$BITRATE" "$LATENCY" 25 > "$WORK/encoder.log" 2>&1 &
PIDS+=($!)

bash "$ROOT/scripts/interop-server.sh" assert "$WORK" 40
rc=$?
echo "--- encoder ---"
cat "$WORK/encoder.log"
echo "--- srtla_send (tail) ---"
tail -10 "$WORK/sender.log"
exit $rc
