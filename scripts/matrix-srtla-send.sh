#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
#
# Interop matrix and soak test for the command-line senders: a real SRTLA
# sender over two uplinks, or a plain SRT sender straight to the ingest port,
# at the profile's bitrate and latency. The same run, samples and verdicts
# apply to both transports; only the link drop-outs need SRTLA.
#
# SENDER_KIND selects the sender (default: irlserver):
#   irlserver  irlserver/srtla_send, fed by paced_caller       (SRTLA)
#   belabox    BELABOX/srtla_send (C), fed by paced_caller     (SRTLA)
#   direct     paced_caller straight to the SRT ingest          (plain SRT)
#   ffmpeg     ffmpeg with libsrt, x264 test pattern, CBR,
#              straight to the SRT ingest                       (plain SRT)
#
# srtla_send produces no media itself: it accepts one SRT connection locally and
# spreads it over several uplinks. The encoder in front of it is
# crates/server/examples/paced_caller.rs.
#
# Usage: matrix-srtla-send.sh <srtla_send|-> <server> <paced_caller> [artifact-dir]
#        (the first argument is ignored for direct and ffmpeg)
#
# Profile (see interop-server.sh): PROFILE_LATENCY_MS, PROFILE_BITRATE_KBPS,
# PROFILE_LIMIT_KBPS, PROFILE_EXPECT.
#
# Run shape, all optional:
#   DURATION_S        how long the encoder streams (default 25).
#   FLAP_DOWN_S       > 0: uplinks drop out in turn for this long, then come
#                     back. Never both at once, so the stream must stay live.
#                     Longer than the server's 10 s link timeout, the server
#                     must remove the link and accept it again when it returns.
#   FLAP_UP_S         time between two drop-outs (default FLAP_DOWN_S).
#   SAMPLE_S          health sample interval (default 5).
#   MAX_RSS_GROWTH_PCT  > 0: fail when the server's RSS grows more than this
#                     between the end of the warm-up (first 10 %) and the end.
#
# For PROFILE_EXPECT=live the whole run is checked, not only its start: every
# sample must show the stream live, the server alive, and the encoder must run
# until its time is up. Samples go to samples.csv in the artifacts.
#
# Drop-outs use iptables on the loopback interface (Linux, root or sudo -n).
#
# PROFILE_TRANSPORT is set from SENDER_KIND (srt for direct and ffmpeg), so
# interop-server.sh checks that the publisher took the intended path.
set -uo pipefail

# The sender's argv is the only per-sender difference, in one place so the
# self-test can pin every branch without starting a server.
sender_argv() {
  case "$SENDER_KIND" in
    irlserver)
      CMD=("$SENDER" --listen-addr 127.0.0.1 "$LOCAL" "$SRTLA_HOST" "$SRTLA" "$UPLINKS_FILE")
      ;;
    belabox)
      # No listen-address flag: BELABOX's SRT listener is INADDR_ANY.
      CMD=("$SENDER" "$LOCAL" "$SRTLA_HOST" "$SRTLA" "$UPLINKS_FILE")
      ;;
    direct | ffmpeg)
      # No SRTLA sender: the encoder publishes plain SRT itself.
      CMD=()
      ;;
    *)
      return 2
      ;;
  esac
}

# The encoder's argv. paced_caller for every kind but ffmpeg; TARGET is the
# local srtla_send port (SRTLA) or the server's ingest port (plain SRT).
encoder_argv() {
  case "$SENDER_KIND" in
    ffmpeg)
      # ffmpeg's SRT latency is in microseconds. CBR (nal-hrd) keeps the rate
      # the server measures close to the profile's bitrate.
      ENC=(ffmpeg -hide_banner -loglevel warning -nostdin -re
        -f lavfi -i "testsrc2=size=1280x720:rate=30"
        -f lavfi -i "sine=frequency=1000:sample_rate=48000"
        -t "$DURATION" -c:v libx264 -preset ultrafast -tune zerolatency -g 60
        -b:v "${BITRATE}k" -minrate "${BITRATE}k" -maxrate "${BITRATE}k" -bufsize "${BITRATE}k"
        -x264-params nal-hrd=cbr -c:a aac -b:a 128k
        -f mpegts "srt://127.0.0.1:$TARGET?streamid=$KEY&latency=$((LATENCY * 1000))&pkt_size=1316")
      ;;
    *)
      ENC=("$CALLER" "$TARGET" "$KEY" "$BITRATE" "$LATENCY" "$DURATION")
      ;;
  esac
}

if [[ "${1:-}" = --self-test ]]; then
  fail=0
  ok() { echo "ok   $1"; }
  bad() { echo "FAIL $1"; fail=1; }
  SENDER=/stub/srtla_send LOCAL=9000 SRTLA_HOST=10.0.0.1 SRTLA=5000 UPLINKS_FILE=/tmp/ips
  SENDER_KIND=irlserver
  sender_argv
  [[ "${CMD[0]:-}" = "$SENDER" ]] && [[ "${CMD[1]:-}" = --listen-addr ]] &&
    [[ "${CMD[2]:-}" = 127.0.0.1 ]] && [[ "${CMD[3]:-}" = "$LOCAL" ]] &&
    [[ "${CMD[4]:-}" = "$SRTLA_HOST" ]] && [[ "${CMD[5]:-}" = "$SRTLA" ]] &&
    [[ "${CMD[6]:-}" = "$UPLINKS_FILE" ]] &&
    ok sender_kind_default_is_irlserver || bad sender_kind_default_is_irlserver
  SENDER_KIND=belabox
  sender_argv
  [[ "${#CMD[@]}" = 5 ]] && [[ "${CMD[0]:-}" = "$SENDER" ]] && [[ "${CMD[1]:-}" = "$LOCAL" ]] &&
    ok sender_kind_belabox_has_no_listen_addr || bad sender_kind_belabox_has_no_listen_addr
  for kind in direct ffmpeg; do
    SENDER_KIND=$kind
    sender_argv
    [[ $? -eq 0 ]] && [[ "${#CMD[@]}" = 0 ]] &&
      ok "sender_kind_${kind}_starts_no_srtla_sender" || bad "sender_kind_${kind}_starts_no_srtla_sender"
  done
  CALLER=/stub/paced_caller TARGET=4001 KEY=live_x BITRATE=2500 LATENCY=500 DURATION=25
  SENDER_KIND=direct
  encoder_argv
  [[ "${ENC[*]}" = "/stub/paced_caller 4001 live_x 2500 500 25" ]] &&
    ok encoder_direct_is_paced_caller_to_the_target || bad encoder_direct_is_paced_caller_to_the_target
  SENDER_KIND=ffmpeg
  encoder_argv
  [[ "${ENC[0]}" = ffmpeg ]] && [[ "${ENC[-1]}" = "srt://127.0.0.1:4001?streamid=live_x&latency=500000&pkt_size=1316" ]] &&
    ok encoder_ffmpeg_publishes_srt_with_latency_in_us || bad encoder_ffmpeg_publishes_srt_with_latency_in_us
  SENDER_KIND=unknown
  sender_argv
  [[ $? -eq 2 ]] && ok sender_kind_unknown_exits_2 || bad sender_kind_unknown_exits_2
  exit "$fail"
fi

SENDER=${1:?srtla_send binary}
SERVER=${2:?server binary}
CALLER=${3:?paced_caller binary}
ARTIFACTS=${4:-}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK=$(mktemp -d)
DURATION=${DURATION_S:-25}
# 10#: the values are compared arithmetically in [[ ]], which reads a leading
# 0 as octal, and 10# rejects a leading +; 0 keeps meaning "disabled".
FLAP_DOWN=${FLAP_DOWN_S:-0}
FLAP_DOWN=$((10#${FLAP_DOWN#+}))
FLAP_UP=${FLAP_UP_S:-$FLAP_DOWN}
FLAP_UP=$((10#${FLAP_UP#+}))
SAMPLE=${SAMPLE_S:-5}
RSS_LIMIT=${MAX_RSS_GROWTH_PCT:-0}
RSS_LIMIT=$((10#${RSS_LIMIT#+}))
BITRATE=${PROFILE_BITRATE_KBPS:-2500}
LATENCY=${PROFILE_LATENCY_MS:-500}
EXPECT=${PROFILE_EXPECT:-live}
SUDO=
[[ "$(id -u)" = 0 ]] || SUDO="sudo -n"
PIDS=()
RULES=()

unblock_all() {
  for r in "${RULES[@]:-}"; do
    [[ -n "$r" ]] || continue
    # shellcheck disable=SC2086
    $SUDO iptables -D OUTPUT $r 2>/dev/null
  done
  RULES=()
}
finish() {
  for p in "${PIDS[@]:-}"; do [[ -n "$p" ]] && kill -9 "$p" 2>/dev/null; done
  unblock_all
  bash "$ROOT/scripts/interop-server.sh" stop "$WORK"
  if [[ -n "$ARTIFACTS" ]]; then
    mkdir -p "$ARTIFACTS"
    cp "$WORK"/*.log "$WORK"/*.csv "$WORK/config.toml" "$ARTIFACTS/" 2>/dev/null
  fi
  rm -rf "$WORK"
}
trap finish EXIT

SENDER_KIND=${SENDER_KIND:-irlserver}
case "$SENDER_KIND" in
  direct | ffmpeg) export PROFILE_TRANSPORT=srt ;;
  *) export PROFILE_TRANSPORT=srtla ;;
esac
if [[ "$PROFILE_TRANSPORT" = srt ]] && [[ "$FLAP_DOWN" -gt 0 ]]; then
  echo "::error::link drop-outs need SRTLA uplinks; SENDER_KIND=$SENDER_KIND publishes plain SRT"
  exit 2
fi
if [[ "$SENDER_KIND" = ffmpeg ]] && ! ffmpeg -hide_banner -protocols 2>/dev/null | grep -qx ' *srt'; then
  echo "::error::this ffmpeg has no SRT protocol (built without libsrt)"
  exit 2
fi

bash "$ROOT/scripts/interop-server.sh" start "$SERVER" "$WORK" || exit 1
# shellcheck disable=SC1091
. "$WORK/env"

# A counter from /metrics; empty when it is missing or the API does not
# answer, so a failed read is never taken for a real 0.
metric() {
  curl -fsS --max-time 5 "http://127.0.0.1:$API/metrics" 2>/dev/null | awk -v m="$1" '$1==m{print $2; exit}'
}
# A counter the verdict depends on: retried, and the run fails when it
# cannot be read.
need_metric() {
  local v _
  for _ in 1 2 3; do
    v=$(metric "$1")
    if [[ -n "$v" ]]; then
      echo "$v"
      return 0
    fi
    sleep 1
  done
  return 1
}
metric_failed() {
  echo "::error::/metrics did not answer with $1; the drop-out cannot be judged"
  exit 1
}
state() {
  curl -fsS --max-time 5 "http://127.0.0.1:$API/api/v1/streams" -H "authorization: Bearer $ADMIN" 2>/dev/null |
    sed -n 's/.*"state":"\([a-z]*\)".*/\1/p' | head -1
}
rss_kb() { ps -o rss= -p "$PID" 2>/dev/null | tr -d ' '; }

LOCAL=$(python3 -c 'import socket;s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM);s.bind(("127.0.0.1",0));print(s.getsockname()[1])')
# Two loopback source addresses make two links. macOS only has 127.0.0.1 unless
# an alias is added, so the second uplink is added there when possible.
UPLINKS=(127.0.0.1)
if [[ "$(uname)" = "Darwin" ]]; then
  sudo -n ifconfig lo0 alias 127.0.0.2 up 2>/dev/null && UPLINKS+=(127.0.0.2)
else
  UPLINKS+=(127.0.0.2)
fi
# Every uplink must drop out and come back at least once (MIN_FLAPS lowers
# that for short custom runs).
# 10#: [[ ]] compares arithmetically, where a leading 0 is octal; the sign is
# stripped first, since 10#+2 is an arithmetic error.
MIN_FLAPS=${MIN_FLAPS:-${#UPLINKS[@]}}
MIN_FLAPS=$((10#${MIN_FLAPS#+}))
printf '%s\n' "${UPLINKS[@]}" > "$WORK/uplinks.txt"
SRTLA_HOST=127.0.0.1
UPLINKS_FILE=$WORK/uplinks.txt
sender_argv || { echo "::error::unknown SENDER_KIND=$SENDER_KIND (irlserver, belabox, direct, ffmpeg)"; exit 2; }
if [[ "$PROFILE_TRANSPORT" = srt ]]; then
  # Plain SRT: the encoder publishes to the ingest port itself.
  TARGET=$INGEST
  echo "== $SENDER_KIND: plain SRT -> ingest :$INGEST"
else
  TARGET=$LOCAL
  echo "== $SENDER_KIND srtla_send ($(tr '\n' ' ' < "$UPLINKS_FILE")) -> :$SRTLA"
  RUST_LOG=info "${CMD[@]}" > "$WORK/sender.log" 2>&1 &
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
fi

if [[ "$FLAP_DOWN" -gt 0 ]]; then
  if [[ "${#UPLINKS[@]}" -lt 2 ]]; then
    echo "::error::link drop-outs need two uplinks"
    exit 1
  fi
  if ! $SUDO iptables -L OUTPUT -n >/dev/null 2>&1; then
    echo "::error::link drop-outs need iptables (root or sudo -n)"
    exit 1
  fi
fi

echo "== encoder: ${BITRATE} kbit/s, latency ${LATENCY} ms, ${DURATION} s"
ENCODER_END=$(($(date +%s) + DURATION))
encoder_argv
"${ENC[@]}" > "$WORK/encoder.log" 2>&1 &
ENCODER=$!
PIDS+=("$ENCODER")

bash "$ROOT/scripts/interop-server.sh" assert "$WORK" 40
rc=$?
if [[ "$rc" -ne 0 ]] || [[ "$EXPECT" != live ]]; then
  cat "$WORK/encoder.log"
  exit $rc
fi

# The publisher is live. Watch it for the rest of the run.
echo "time_s,state,rss_kb,srtla_links,links_added,links_removed,down" > "$WORK/samples.csv"
START=$(date +%s)
NEXT_SAMPLE=$START
NEXT_FLAP=$((START + FLAP_UP))
DOWN_IP=
FLAP_I=0
FLAPS=0
NOT_LIVE=0
SAMPLES=0
# Every drop-out is checked on its own: the server must remove the silent link
# while it is down and take it back after it returns. Totals alone would let a
# second link that never came back hide behind the first one's recovery.
REMOVED_BEFORE=0
DROPPED=0
PENDING_ADDED=
UP_AT=0
RECOVERED=0
UNCHECKED=0
while kill -0 "$ENCODER" 2>/dev/null; do
  now=$(date +%s)
  if [[ "$FLAP_DOWN" -gt 0 ]] && [[ "$now" -ge "$NEXT_FLAP" ]]; then
    # A drop-out starts only when its removal and the return can still be
    # judged before the encoder ends: down, back up and 10 s to re-register.
    if [[ -z "$DOWN_IP" ]] && [[ $((now + FLAP_DOWN + 10)) -gt $((ENCODER_END - 2)) ]]; then
      NEXT_FLAP=$ENCODER_END
    elif [[ -z "$DOWN_IP" ]]; then
      DOWN_IP=${UPLINKS[$((FLAP_I % ${#UPLINKS[@]}))]}
      FLAP_I=$((FLAP_I + 1))
      # The baseline is read before the uplink goes down: a slow read after
      # it could already include this removal.
      REMOVED_BEFORE=$(need_metric srtla_links_removed_total) || metric_failed srtla_links_removed_total
      # That read can be slow: the remaining time is checked again, and the
      # drop-out is timed from when the rules are in place.
      if [[ $(($(date +%s) + FLAP_DOWN + 10)) -gt $((ENCODER_END - 2)) ]]; then
        DOWN_IP=
        FLAP_I=$((FLAP_I - 1))
        NEXT_FLAP=$ENCODER_END
      else
        # Both directions of that uplink's traffic to and from the SRTLA port.
        RULES=("-o lo -p udp -s $DOWN_IP --dport $SRTLA -j DROP" "-o lo -p udp -d $DOWN_IP --sport $SRTLA -j DROP")
        for r in "${RULES[@]}"; do
          # shellcheck disable=SC2086
          $SUDO iptables -I OUTPUT $r
        done
        echo "$(date -u +%T) uplink $DOWN_IP down" | tee -a "$WORK/flap.log"
        NEXT_FLAP=$(($(date +%s) + FLAP_DOWN))
      fi
    else
      removed_now=$(need_metric srtla_links_removed_total) || metric_failed srtla_links_removed_total
      if [[ "$removed_now" -gt "$REMOVED_BEFORE" ]]; then
        DROPPED=$((DROPPED + 1))
      else
        echo "$(date -u +%T) uplink $DOWN_IP: the server kept the silent link"
      fi
      if [[ -n "$PENDING_ADDED" ]]; then
        echo "$(date -u +%T) the previous uplink never came back"
        PENDING_ADDED=
      fi
      PENDING_ADDED=$(need_metric srtla_links_added_total) || metric_failed srtla_links_added_total
      UP_AT=$now
      unblock_all
      echo "$(date -u +%T) uplink $DOWN_IP up" | tee -a "$WORK/flap.log"
      DOWN_IP=
      FLAPS=$((FLAPS + 1))
      NEXT_FLAP=$((now + FLAP_UP))
    fi
  fi
  if [[ -n "$PENDING_ADDED" ]]; then
    added_now=$(metric srtla_links_added_total)
    if [[ -n "$added_now" ]] && [[ "$added_now" -gt "$PENDING_ADDED" ]]; then
      RECOVERED=$((RECOVERED + 1))
      echo "$(date -u +%T) uplink back after $((now - UP_AT)) s"
      PENDING_ADDED=
    fi
  fi
  # The encoder closes its connection when its time is up, before the process
  # exits; samples stop 2 s before that so the planned end is not a failure.
  # The time is read again after the request: a slow answer that arrives
  # after the cutoff is dropped, not counted against the planned end.
  if [[ "$now" -ge "$NEXT_SAMPLE" ]] && [[ "$now" -lt $((ENCODER_END - 2)) ]] &&
    { s=$(state) || true; } && [[ "$(date +%s)" -lt $((ENCODER_END - 2)) ]]; then
    SAMPLES=$((SAMPLES + 1))
    if [[ "$s" != live ]]; then
      NOT_LIVE=$((NOT_LIVE + 1))
      echo "$(date -u +%T) stream state '${s:-unreachable}'"
    fi
    if ! kill -0 "$PID" 2>/dev/null; then
      echo "::error::the server exited during the run"
      tail -40 "$WORK/server.log"
      exit 1
    fi
    echo "$((now - START)),${s:-none},$(rss_kb),$(metric srtla_links),$(metric srtla_links_added_total),$(metric srtla_links_removed_total),${DOWN_IP:-}" >> "$WORK/samples.csv"
    NEXT_SAMPLE=$((now + SAMPLE))
  fi
  sleep 1
done
unblock_all
wait "$ENCODER" 2>/dev/null
ENCODER_RC=$?
ENCODER_DONE=$(date +%s)
# A link that returned in the last seconds of the run had no time to register.
if [[ -n "$PENDING_ADDED" ]] && [[ $((ENCODER_END - UP_AT)) -lt 10 ]]; then
  UNCHECKED=1
fi

echo "--- encoder ---"
cat "$WORK/encoder.log"
if [[ -f "$WORK/sender.log" ]]; then
  echo "--- srtla_send (tail) ---"
  tail -10 "$WORK/sender.log"
fi
echo "--- samples (first and last) ---"
head -3 "$WORK/samples.csv"
tail -2 "$WORK/samples.csv"

fail=0
if [[ "$SENDER_KIND" = ffmpeg ]]; then
  # ffmpeg ends with 0 after -t; an earlier end or an error status means the
  # connection broke. -re paces it in real time, so it cannot finish early.
  if [[ "$ENCODER_RC" -ne 0 ]] || [[ "$ENCODER_DONE" -lt $((ENCODER_END - 3)) ]]; then
    echo "::error::ffmpeg ended before its time was up (exit $ENCODER_RC, $((ENCODER_END - ENCODER_DONE)) s early)"
    fail=1
  fi
elif ! grep -q '(time ran out)' "$WORK/encoder.log"; then
  echo "::error::the encoder's connection ended before its time was up"
  fail=1
fi
# The path, again for the whole run: plain SRT must never open an SRTLA link.
if ! links=$(need_metric srtla_links_added_total); then
  echo "::error::cannot read srtla_links_added_total to check the whole run's path"
  fail=1
elif [[ "$PROFILE_TRANSPORT" = srt ]] && [[ "$links" != 0 ]]; then
  echo "::error::a plain SRT run opened ${links} SRTLA link(s)"
  fail=1
fi
if [[ "$SAMPLES" -lt 1 ]]; then
  echo "::error::no health sample was taken: the run is too short to judge"
  fail=1
elif [[ "$NOT_LIVE" -gt 0 ]]; then
  echo "::error::the stream was not live in $NOT_LIVE of $SAMPLES samples"
  fail=1
fi
if grep -q 'bitrate limit exceeded' "$WORK/server.log"; then
  echo "::error::the publisher exceeded the limit in a profile that must stay under it"
  fail=1
fi
if [[ "$FLAP_DOWN" -gt 0 ]]; then
  added=$(metric srtla_links_added_total)
  removed=$(metric srtla_links_removed_total)
  echo "drop-outs: $FLAPS, silent link removed in $DROPPED, back in $RECOVERED (links added $added, removed $removed)"
  if [[ "$FLAPS" -lt "$MIN_FLAPS" ]]; then
    echo "::error::only $FLAPS drop-outs, $MIN_FLAPS required (the run was too short)"
    fail=1
  elif [[ "$DROPPED" -lt "$FLAPS" ]]; then
    echo "::error::the server kept a silent link in $((FLAPS - DROPPED)) of $FLAPS drop-outs"
    fail=1
  elif [[ "$RECOVERED" -lt "$MIN_FLAPS" ]] || [[ "$RECOVERED" -lt $((FLAPS - UNCHECKED)) ]]; then
    echo "::error::a returned uplink was not taken back in $((FLAPS - UNCHECKED - RECOVERED)) of $FLAPS drop-outs"
    fail=1
  fi
fi
if [[ "$RSS_LIMIT" -gt 0 ]]; then
  rows=$(($(wc -l < "$WORK/samples.csv") - 1))
  base=$(awk -F, -v n="$((rows / 10 + 1))" 'NR==n+1{print $3}' "$WORK/samples.csv")
  last=$(awk -F, 'END{print $3}' "$WORK/samples.csv")
  if [[ -z "$base" ]] || [[ -z "$last" ]] || ! [[ "$base" -gt 0 ]] 2>/dev/null || ! [[ "$last" -gt 0 ]] 2>/dev/null; then
    echo "::error::no usable RSS samples (warm-up '${base}', end '${last}')"
    fail=1
  else
    growth=$(( (last - base) * 100 / base ))
    echo "server RSS: ${base} kB after warm-up, ${last} kB at the end (${growth} %)"
    # Compared before rounding: 50.5 % is more than a limit of 50.
    if [[ $(( (last - base) * 100 )) -gt $(( RSS_LIMIT * base )) ]]; then
      echo "::error::server RSS grew more than ${RSS_LIMIT} % (${growth} % rounded down)"
      fail=1
    fi
  fi
fi
if [[ "$fail" -eq 0 ]]; then
  echo "ok: live for ${DURATION} s in $SAMPLES samples, $FLAPS drop-outs survived"
fi
exit $fail
