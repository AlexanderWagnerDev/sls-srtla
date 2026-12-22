#!/bin/bash
# Server side of the interop matrix: start sls-srtla with one profile, then
# decide whether the client did what the profile expects.
#
#   interop-server.sh start  <server-binary> <work-dir>
#   interop-server.sh assert <work-dir> [timeout-seconds]
#   interop-server.sh stop   <work-dir>
#
# The server's bitrate window, used by the config and by the verdict.
WINDOW_S=2
# How long a client may take after connecting before its first media arrives
# (encoder start, first keyframe). The app clients on a simulator/emulator can
# reconnect for tens of seconds on a loaded runner before media flows. The
# matrix raises it for Moblin (PROFILE_ENCODER_START_S).
ENCODER_START_S=${PROFILE_ENCODER_START_S:-30}
# How long a publisher must stay live after its first measured media.
STABLE_S=5
# How many publishers may be lost during that check before the verdict is red.
# 0 for every client but Moblin: its simulator freezes on the hosted macOS
# runner, and the app gives up a connection after 5 s without a packet. The
# STABLE_S of uninterrupted media are required all the same. That interval must
# start before the media deadline and may end after it; it is never shortened.
MAX_DROPS=${PROFILE_MAX_DROPS:-0}
#
# The profile comes from the environment (the workflow matrix sets it):
#   PROFILE_TRANSPORT    srtla (default) - the client publishes through the
#                                   SRTLA port; the SRT ingest stays on loopback,
#                                   so an app cannot bypass SRTLA by accident.
#                        srt     - the client publishes plain SRT straight to
#                                   the ingest port, which then listens on every
#                                   interface (the emulators reach the host
#                                   through a non-loopback address).
#                        The verdict also checks the path: an srt publisher
#                        must not have opened an SRTLA link, an srtla
#                        publisher must have opened at least one.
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
# both expectations. "rejected" also needs the server's own record of the
# eviction (`publisher socket closed ... why=Evicted`, a debug line this
# script enables for the worker): a warning alone, or a publisher that left
# for another reason, is not proof that the limit was enforced.
#
# `start` writes <work-dir>/env with API, ADMIN, KEY, SRTLA, INGEST, EGRESS,
# TRANSPORT, PUBLISH_PORT (the port the client publishes to: SRTLA or INGEST)
# and PID, for the client drivers to source.
set -uo pipefail

cmd=${1:?start|assert|stop}

# One free port per argument: tcp or udp, probed with that protocol (the API
# is TCP, the transports are UDP). All stay open until every port is chosen,
# so the ports are distinct.
free_ports() {
  python3 - "$@" <<'PY'
import socket, sys
kinds = {"tcp": socket.SOCK_STREAM, "udp": socket.SOCK_DGRAM}
socks, ports = [], []
for kind in sys.argv[1:]:
    s = socket.socket(socket.AF_INET, kinds[kind]); s.bind(("127.0.0.1", 0))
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
  TRANSPORT=${PROFILE_TRANSPORT:-srtla}
  case "$TRANSPORT" in
    srtla) INGEST_HOST=127.0.0.1 ;;
    srt) INGEST_HOST=0.0.0.0 ;;
    *) echo "::error::unknown PROFILE_TRANSPORT=$TRANSPORT (srtla, srt)"; exit 2 ;;
  esac
  # The ports are free when they are chosen, but another socket (the server's
  # own internal SRTLA listener on an ephemeral port, for one) can take one of
  # them before the server binds it. A start that fails on that gets new ports.
  for attempt in 1 2 3; do
    read -r API INGEST EGRESS SRTLA <<< "$(free_ports tcp udp udp udp)"
    # SRTLA listens on every interface: the Android emulator reaches the host at
    # 10.0.2.2, the iOS simulator shares the host's loopback.
    cat > "$WORK/config.toml" <<EOF
[ingest]
listen = "$INGEST_HOST:$INGEST"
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
bitrate_window = "${WINDOW_S}s"
bitrate_action = "disconnect"
EOF
    # The verdicts read the server log, so its filter is set here and not
    # inherited: info for the warnings, debug for the worker's removal records.
    RUST_LOG="info,server::worker=debug" \
      "$SERVER" --config "$WORK/config.toml" > "$WORK/server.log" 2>&1 &
    PID=$!
    # Known to `stop` from now on, whatever fails below.
    echo "PID=$PID" > "$WORK/env"
    for _ in $(seq 1 100); do
      curl -fsS "http://127.0.0.1:$API/healthz" >/dev/null 2>&1 && break
      kill -0 "$PID" 2>/dev/null || break
      sleep 0.1
    done
    if ! curl -fsS "http://127.0.0.1:$API/healthz" >/dev/null 2>&1 &&
      [[ $attempt -lt 3 ]] && grep -q 'Address already in use' "$WORK/server.log"; then
      echo "server start $attempt: a chosen port was taken in the meantime; retrying with new ports"
      kill -9 "$PID" 2>/dev/null
      wait "$PID" 2>/dev/null
      # The failed start created the database and printed its admin key only to
      # this log, which the next start overwrites. Start from an empty database
      # so the next server prints a new key.
      rm -f "$WORK"/streams.db "$WORK"/streams.db-*
      continue
    fi
    break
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
  if [[ -z "$KEY" ]]; then
    echo "::error::stream not created"
    cat "$WORK/stream.json"
    kill -9 "$PID" 2>/dev/null
    exit 1
  fi
  if ! cat > "$WORK/env" <<EOF
API=$API
ADMIN=$ADMIN
KEY=$KEY
SRTLA=$SRTLA
INGEST=$INGEST
EGRESS=$EGRESS
TRANSPORT=$TRANSPORT
PUBLISH_PORT=$([ "$TRANSPORT" = srt ] && echo "$INGEST" || echo "$SRTLA")
PID=$PID
EOF
  then
    echo "::error::could not write $WORK/env"
    kill -9 "$PID" 2>/dev/null
    exit 1
  fi
  echo "server: transport $TRANSPORT, SRTLA :$SRTLA, SRT ingest $INGEST_HOST:$INGEST, latency ${LATENCY} ms, limit ${LIMIT} kbps, stream key $KEY"
  ;;

assert)
  WORK=${2:?work dir}
  TIMEOUT=${3:-60}
  # shellcheck disable=SC1091
  . "$WORK/env"
  EXPECT=${PROFILE_EXPECT:-live}
  # The timeout is wall-clock time and every request is capped, so a
  # stalled API cannot hold the verdict back.
  DEADLINE=$((SECONDS + TIMEOUT))
  api() { curl -fsS --max-time 5 "http://127.0.0.1:$API$1" -H "authorization: Bearer $ADMIN"; }
  streams() { api /api/v1/streams; }
  # The server warned and then removed the publisher for exactly that reason.
  # The log is coloured; the fields are matched without the escape codes.
  plain_log() { sed 's/\x1b\[[0-9;]*m//g' "$WORK/server.log"; }
  evicted() {
    grep -q 'bitrate limit exceeded' "$WORK/server.log" &&
      plain_log | grep 'publisher socket closed' | grep -q 'why=Evicted'
  }
  # kbit/s of the current publisher's last bitrate window, as the server measured it.
  measured() {
    api /api/v1/stats 2>/dev/null |
      sed -n 's/.*"bitrate_kbps":\([0-9][0-9]*\).*/\1/p' | head -1
  }
  # Bytes the current publisher has sent; a smaller number is a new publisher.
  received() {
    api /api/v1/sessions 2>/dev/null |
      sed -n 's/.*"bytes_received":\([0-9][0-9]*\).*/\1/p' | head -1
  }
  peak=
  result=fail
  while [[ "$SECONDS" -lt "$DEADLINE" ]]; do
    case "$EXPECT" in
      live)
        if streams | grep -q '"state":"live"'; then
          # Live is not enough: the publisher must send media. The server
          # reports a rate only once a bitrate window has closed with media
          # in it, and a client may start its encoder after connecting. A
          # connection without media is not a publisher.
          MEDIA_DEADLINE=$((SECONDS + ENCODER_START_S + 3 * WINDOW_S))
          drops=0
          # 1 while the publisher lost in the stability check is still away.
          gone=0
          while :; do
            result=no-media
            media_peak=
            offline=0
            while [[ "$SECONDS" -lt "$MEDIA_DEADLINE" ]]; do
              sleep 1
              if grep -q 'bitrate limit exceeded' "$WORK/server.log"; then
                result=over-limit
                break
              fi
              if ! snapshot=$(streams); then
                # A timed-out API request is not evidence that the publisher left.
                continue
              fi
              if ! grep -q '"state":"live"' <<< "$snapshot"; then
                # The app clients reconnect on their own; a gap is not a verdict
                # until the media deadline has passed.
                result=dropped
                # Once stability has been checked, every further loss counts,
                # also one before the next media; a longer gap is one loss.
                if [[ "$drops" -gt 0 ]] && [[ "$offline" -eq 0 ]] && [[ "$gone" -eq 0 ]]; then
                  drops=$((drops + 1))
                  if [[ "$drops" -gt "$MAX_DROPS" ]]; then break; fi
                fi
                offline=1
                continue
              fi
              offline=0
              gone=0
              m=$(measured)
              if [[ -n "$m" ]] && { [[ -z "$media_peak" ]] || [[ "$m" -gt "$media_peak" ]]; }; then media_peak=$m; fi
              if [[ -n "$m" ]] && { [[ -z "$peak" ]] || [[ "$m" -gt "$peak" ]]; }; then peak=$m; fi
              # 10#: [[ ]] compares arithmetically, where a leading 0 is octal.
              # The sign is stripped first: 10#+50 is an arithmetic error.
              min_kbps=${PROFILE_MIN_KBPS:-50}
              if [[ $((10#${m:-0})) -ge $((10#${min_kbps#+})) ]]; then
                result=pass
                break
              fi
            done
            # Media alone is not stability: the publisher must stay live (and
            # within its limit) for a while after its first measured window, and
            # its media must keep coming: the state stays live without any.
            if [[ "$result" = pass ]]; then
              STABLE_UNTIL=$((SECONDS + STABLE_S))
              bytes=$(received)
              advanced=$SECONDS
              while [[ "$SECONDS" -lt "$STABLE_UNTIL" ]]; do
                sleep 1
                if grep -q 'bitrate limit exceeded' "$WORK/server.log"; then
                  result=over-limit
                  break
                fi
                if ! snapshot=$(streams); then
                  echo "publisher stability could not be verified: API request failed"
                  result=unverified
                  break
                fi
                if ! grep -q '"state":"live"' <<< "$snapshot"; then
                  echo "the publisher dropped within ${STABLE_S} s of its first media"
                  result=dropped
                  drops=$((drops + 1))
                  gone=1
                  break
                fi
                b=$(received)
                if [[ -n "$b" ]] && [[ "$b" -lt "${bytes:-0}" ]]; then
                  echo "another connection replaced the publisher within ${STABLE_S} s of its first media"
                  result=dropped
                  drops=$((drops + 1))
                  break
                fi
                if [[ "${b:-0}" -gt "${bytes:-0}" ]]; then
                  bytes=$b
                  advanced=$SECONDS
                elif [[ $((SECONDS - advanced)) -ge "$WINDOW_S" ]]; then
                  result=stalled
                  break
                fi
              done
            fi
            # A pause is no lost connection, but the stable time starts over.
            if [[ "$result" = stalled ]]; then
              echo "the publisher is connected but sent no media for ${WINDOW_S} s"
              if [[ "$SECONDS" -lt "$MEDIA_DEADLINE" ]]; then continue; fi
            fi
            # A client that is allowed to reconnect starts over with both checks.
            if [[ "$result" = dropped ]] && [[ "$drops" -gt 0 ]] &&
              [[ "$drops" -le "$MAX_DROPS" ]] && [[ "$SECONDS" -lt "$MEDIA_DEADLINE" ]]; then
              echo "waiting for the publisher to come back (drop $drops of $MAX_DROPS allowed)"
              continue
            fi
            break
          done
          break
        fi
        ;;
      rejected)
        if evicted; then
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
    if [[ -n "$m" ]] && { [[ -z "$peak" ]] || [[ "$m" -gt "$peak" ]]; }; then peak=$m; fi
    sleep 1
  done
  m=$(measured)
  if [[ -n "$m" ]] && { [[ -z "$peak" ]] || [[ "$m" -gt "$peak" ]]; }; then peak=$m; fi
  # The path the publisher took: SRTLA links opened during the run.
  links=$(curl -fsS --max-time 5 "http://127.0.0.1:$API/metrics" 2>/dev/null |
    awk '$1=="srtla_links_added_total"{print $2; exit}')
  echo "transport ${TRANSPORT:-srtla}: SRTLA links added ${links:-unknown}"
  if [[ "$result" = pass ]]; then
    if [[ -z "$links" ]]; then
      echo "::error::/metrics did not report srtla_links_added_total; the path cannot be checked"
      result=path
    elif [[ "${TRANSPORT:-srtla}" = srt ]] && [[ "$links" -gt 0 ]]; then
      echo "::error::a plain SRT cell opened $links SRTLA link(s): the client did not publish plain SRT"
      result=path
    elif [[ "${TRANSPORT:-srtla}" = srtla ]] && [[ "$links" -eq 0 ]]; then
      echo "::error::an SRTLA cell opened no SRTLA link: the client bypassed SRTLA"
      result=path
    fi
  fi
  echo "measured publisher bitrate: ${peak:-none} kbit/s (highest bitrate window seen), limit ${PROFILE_LIMIT_KBPS:-0} kbit/s"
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
      plain_log | grep 'publisher socket closed' | grep -m1 'why=Evicted'
      ;;
    *:path)
      exit 1
      ;;
    live:no-media)
      echo "::error::the publisher did not reach the required media rate while live: ${media_peak:-0} kbit/s, at least ${PROFILE_MIN_KBPS:-50} required"
      exit 1
      ;;
    live:dropped)
      echo "::error::the publisher disconnected before media/stability checks completed"
      exit 1
      ;;
    live:stalled)
      echo "::error::the publisher stayed connected but never sent media for ${STABLE_S} s without a pause"
      exit 1
      ;;
    live:unverified)
      echo "::error::publisher stability could not be verified because the API failed"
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
      if grep -q 'bitrate limit exceeded' "$WORK/server.log"; then
        echo "::error::the server warned about the limit but never evicted the publisher"
        exit 1
      fi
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
