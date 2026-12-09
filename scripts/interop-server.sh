#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
#
# Server side of the interop matrix: start sls-srtla with one profile, then
# decide whether the client did what the profile expects.
#
#   interop-server.sh start  <server-binary> <work-dir>
#   interop-server.sh assert <work-dir> [timeout-seconds]
#   interop-server.sh stop   <work-dir>
#
# The profile comes from the environment (the workflow matrix sets it):
#   PROFILE_LATENCY_MS   ingest latency offered and required by the server.
#                        SRT negotiates the larger of both sides, so this is the
#                        lower bound of the connection's latency for every app.
#   PROFILE_LIMIT_KBPS   limits.max_bitrate_kbps; the action is "disconnect".
#   PROFILE_EXPECT       live     - the publisher must be live, must send
#                                   media (at least PROFILE_MIN_KBPS, default
#                                   50, as the server measures it) and must
#                                   never exceed the limit;
#                        rejected - the publisher must arrive and the server
#                                   must disconnect it for exceeding the limit.
#
# "rejected" is a pass, not a tolerated failure: the client sent more than the
# configuration allows and the server enforced it. It is never a pass when the
# client did not publish at all: `bitrate limit exceeded` is only logged for a
# publisher whose media reached a worker, so an app that never connected fails
# both expectations.
#
# `start` writes <work-dir>/env with API, ADMIN, KEY, SRTLA, INGEST, EGRESS and
# PID, for the client drivers to source.
set -uo pipefail

cmd=${1:?start|assert|stop}

free_ports() {
  python3 - "$1" <<'PY'
import socket, sys
socks, ports = [], []
for _ in range(int(sys.argv[1])):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("127.0.0.1", 0))
    socks.append(s); ports.append(s.getsockname()[1])
print(*ports)
PY
}

case "$cmd" in
start)
  SERVER=${2:?server binary}
  WORK=${3:?work dir}
  mkdir -p "$WORK"
  LATENCY=${PROFILE_LATENCY_MS:-500}
  LIMIT=${PROFILE_LIMIT_KBPS:-0}
  read -r API INGEST EGRESS SRTLA <<< "$(free_ports 4)"
  # SRTLA listens on every interface: the Android emulator reaches the host at
  # 10.0.2.2, the iOS simulator shares the host's loopback.
  cat > "$WORK/config.toml" <<EOF
[ingest]
listen = "127.0.0.1:$INGEST"
latency_ms = $LATENCY
peer_latency_ms = $LATENCY

[egress]
listen = "127.0.0.1:$EGRESS"
latency_ms = $LATENCY

[srtla]
enabled = true
listen = "0.0.0.0:$SRTLA"
log_links = true

[api]
listen = "127.0.0.1:$API"

[database]
path = "$WORK/streams.db"
create_if_missing = true
import_sls = false

[server]
worker_threads = 1
shutdown_grace = "1s"
# The matrix checks "live" right after the app starts; a dropped publisher must
# not linger as live.
publisher_exit_delay = "1s"

[limits]
max_bitrate_kbps = $LIMIT
bitrate_window = "2s"
bitrate_action = "disconnect"
EOF
  "$SERVER" --config "$WORK/config.toml" > "$WORK/server.log" 2>&1 &
  PID=$!
  for _ in $(seq 1 100); do
    curl -fsS "http://127.0.0.1:$API/healthz" >/dev/null 2>&1 && break
    sleep 0.1
  done
  if ! curl -fsS "http://127.0.0.1:$API/healthz" >/dev/null 2>&1; then
    echo "::error::the server did not start"
    cat "$WORK/server.log"
    kill -9 "$PID" 2>/dev/null
    exit 1
  fi
  ADMIN=$(grep -o 'ak_[A-Z2-7]*' "$WORK/server.log" | head -1)
  curl -fsS -X POST "http://127.0.0.1:$API/api/v1/streams" \
    -H "authorization: Bearer $ADMIN" -H 'content-type: application/json' \
    -d '{"name":"interop-matrix"}' > "$WORK/stream.json"
  KEY=$(sed -n 's/.*"publisher_key":"\([^"]*\)".*/\1/p' "$WORK/stream.json")
  if [ -z "$KEY" ]; then
    echo "::error::stream not created"
    cat "$WORK/stream.json"
    exit 1
  fi
  cat > "$WORK/env" <<EOF
API=$API
ADMIN=$ADMIN
KEY=$KEY
SRTLA=$SRTLA
INGEST=$INGEST
EGRESS=$EGRESS
PID=$PID
EOF
  echo "server: SRTLA :$SRTLA, latency ${LATENCY} ms, limit ${LIMIT} kbps, stream key $KEY"
  ;;

assert)
  WORK=${2:?work dir}
  TIMEOUT=${3:-60}
  # shellcheck disable=SC1091
  . "$WORK/env"
  EXPECT=${PROFILE_EXPECT:-live}
  streams() { curl -fsS "http://127.0.0.1:$API/api/v1/streams" -H "authorization: Bearer $ADMIN"; }
  # Average kbit/s of the current publisher as the server measured it.
  measured() {
    curl -fsS "http://127.0.0.1:$API/api/v1/stats" -H "authorization: Bearer $ADMIN" 2>/dev/null |
      sed -n 's/.*"bitrate_kbps":\([0-9][0-9]*\).*/\1/p' | head -1
  }
  peak=
  result=fail
  for _ in $(seq 1 "$TIMEOUT"); do
    case "$EXPECT" in
      live)
        if streams | grep -q '"state":"live"'; then
          # Live is not enough: stay live past one bitrate window.
          sleep 5
          if grep -q 'bitrate limit exceeded' "$WORK/server.log"; then
            result=over-limit
          elif streams | grep -q '"state":"live"'; then
            # A connection without media is not a publisher: some clients
            # connect and then have nothing to send.
            m=$(measured)
            if [ "${m:-0}" -ge "${PROFILE_MIN_KBPS:-50}" ]; then
              result=pass
            else
              result=no-media
            fi
          fi
          break
        fi
        ;;
      rejected)
        if grep -q 'bitrate limit exceeded' "$WORK/server.log"; then
          result=pass
          break
        fi
        ;;
      *)
        echo "::error::unknown PROFILE_EXPECT=$EXPECT"
        exit 2
        ;;
    esac
    m=$(measured)
    if [ -n "$m" ] && { [ -z "$peak" ] || [ "$m" -gt "$peak" ]; }; then peak=$m; fi
    sleep 1
  done
  m=$(measured)
  if [ -n "$m" ] && { [ -z "$peak" ] || [ "$m" -gt "$peak" ]; }; then peak=$m; fi
  echo "measured publisher bitrate: ${peak:-none} kbit/s (highest average seen), limit ${PROFILE_LIMIT_KBPS:-0} kbit/s"
  echo "--- streams ---"
  streams | head -c 600; echo
  echo "--- server log (tail) ---"
  tail -25 "$WORK/server.log"
  case "$EXPECT:$result" in
    live:pass)
      echo "ok: the publisher is live within the configured limits"
      ;;
    rejected:pass)
      echo "ok: the publisher arrived, exceeded limits.max_bitrate_kbps and the server disconnected it (expected)"
      grep -m1 'bitrate limit exceeded' "$WORK/server.log"
      ;;
    live:no-media)
      echo "::error::the publisher connected but sent no media: ${peak:-0} kbit/s, at least ${PROFILE_MIN_KBPS:-50} required"
      exit 1
      ;;
    live:over-limit)
      echo "::error::the publisher exceeded the limit in a profile that must stay under it"
      exit 1
      ;;
    live:*)
      echo "::error::no publisher became live"
      exit 1
      ;;
    rejected:*)
      echo "::error::the server never saw an over-limit publisher: it measured ${peak:-no} kbit/s against a limit of ${PROFILE_LIMIT_KBPS:-0} (did the client publish at all?)"
      exit 1
      ;;
  esac
  ;;

stop)
  WORK=${2:?work dir}
  # shellcheck disable=SC1091
  . "$WORK/env" 2>/dev/null || exit 0
  kill -TERM "$PID" 2>/dev/null
  sleep 1
  kill -9 "$PID" 2>/dev/null
  exit 0
  ;;

*)
  echo "usage: $0 start|assert|stop ..." >&2
  exit 2
  ;;
esac
