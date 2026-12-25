#!/bin/bash
# Real interop: irlserver/srtla_send -> sls-srtla -> SRT player.
#
# Nothing here is our own code on the sender side. The upstream binary is the MIT
# Rust implementation from irlserver, the same sender an IRL broadcaster runs. It
# performs the registration handshake, the ACK bookkeeping and the link
# scheduling; we only receive and forward.
#
# What it proves that our own tests cannot: that a third-party implementation
# agrees with our reading of the protocol. Our tests encode our interpretation; a
# real sender either works against it or does not.
#
# Usage: interop-srtla-send.sh [path-to-srtla_send] [path-to-server]
set -uo pipefail
cd "$(dirname "$0")/.."

SENDER=${1:-$HOME/interop/srtla_send/target/release/srtla_send}
SERVER=${2:-$HOME/target-srt/release/sls-srtla}

for bin in "$SENDER" "$SERVER"; do
  if [[ ! -x "$bin" ]]; then
    echo "interop: missing binary $bin"
    echo "  build the sender: git clone https://github.com/irlserver/srtla_send && cargo build --release"
    echo "  build the server: cargo build --release --bin sls-srtla"
    exit 2
  fi
done

WORK=$(mktemp -d)
PIDS=()
CALLER_SRC=crates/server/examples/interop_caller.rs
cleanup() {
  for pid in "${PIDS[@]:-}"; do kill "$pid" 2>/dev/null || true; done
  sleep 0.3
  for pid in "${PIDS[@]:-}"; do kill -9 "$pid" 2>/dev/null || true; done
  rm -f "$CALLER_SRC"
  rm -rf "$WORK"
}
trap cleanup EXIT

# Allocate every port together so none can be handed out twice.
# API_PORT is TCP (the HTTP listener); the media ports are UDP.
read -r API_PORT INGEST_PORT EGRESS_PORT SRTLA_PORT SENDER_SRT_PORT <<<"$(python3 - <<'PY'
import socket
socks, ports = [], []
for kind in (socket.SOCK_STREAM,) + (socket.SOCK_DGRAM,) * 4:
    s = socket.socket(socket.AF_INET, kind)
    s.bind(("127.0.0.1", 0))
    socks.append(s)
    ports.append(s.getsockname()[1])
print(*ports)
PY
)"

echo "== sender $("$SENDER" -v 2>&1 | head -1)"
echo "== server $("$SERVER" --version 2>&1 | head -1)"

cat > "$WORK/config.toml" <<EOF
[ingest]
listen = "127.0.0.1:$INGEST_PORT"
latency_ms = 500
peer_latency_ms = 500
loss_max_ttl = 40

[egress]
listen = "127.0.0.1:$EGRESS_PORT"
latency_ms = 500
min_latency_ms = 100
max_latency_ms = 4000

[srtla]
enabled = true
listen = "127.0.0.1:$SRTLA_PORT"
log_links = true

[api]
listen = "127.0.0.1:$API_PORT"

[database]
path = "$WORK/streams.db"
create_if_missing = true
import_sls = false

[server]
worker_threads = 1
shutdown_grace = "1s"
EOF

echo "== start server"
"$SERVER" --config "$WORK/config.toml" > "$WORK/server.log" 2>&1 &
PIDS+=($!)
for _ in $(seq 1 100); do
  curl -fsS "http://127.0.0.1:$API_PORT/healthz" >/dev/null 2>&1 && break
  sleep 0.1
done

ADMIN=$(grep -o 'ak_[A-Z2-7]*' "$WORK/server.log" | head -1)
if [[ -z "$ADMIN" ]]; then echo "no admin key"; cat "$WORK/server.log"; exit 1; fi

echo "== create the stream"
curl -fsS -X POST "http://127.0.0.1:$API_PORT/api/v1/streams" \
  -H "authorization: Bearer $ADMIN" \
  -H 'content-type: application/json' \
  -d '{"name":"interop","player_keys":["play_interop"]}' \
  > "$WORK/stream.json"
grep -q '"stats_key":"sts_' "$WORK/stream.json" || { echo "stream not created"; cat "$WORK/stream.json"; exit 1; }
STATS_KEY=$(sed -n 's/.*"stats_key":"\([^"]*\)".*/\1/p' "$WORK/stream.json")
# The server generated a token key; read it back.
PUBLISHER_KEY=$(sed -n 's/.*"publisher_key":"\([^"]*\)".*/\1/p' "$WORK/stream.json")
if [[ -z "$PUBLISHER_KEY" ]]; then echo "no publisher key in the response"; cat "$WORK/stream.json"; exit 1; fi
case "$PUBLISHER_KEY" in
  live_*) echo "ok: generated publisher key $PUBLISHER_KEY" ;;
  *) echo "FAIL: expected a generated live_ token, got '$PUBLISHER_KEY'"; exit 1 ;;
esac

echo "== start irlserver/srtla_send with two uplinks"
# Two loopback addresses make two distinct links, which is the multipath case.
# 127.0.0.2 is in the loopback /8 on Linux.
printf '127.0.0.1\n127.0.0.2\n' > "$WORK/uplinks.txt"
RUST_LOG=info "$SENDER" --listen-addr 127.0.0.1 "$SENDER_SRT_PORT" 127.0.0.1 "$SRTLA_PORT" "$WORK/uplinks.txt" \
  > "$WORK/sender.log" 2>&1 &
PIDS+=($!)
sleep 1

if ! kill -0 "${PIDS[1]}" 2>/dev/null; then
  echo "FAIL: the sender exited during startup"
  cat "$WORK/sender.log"
  exit 1
fi

echo "== wait for registration"
REGISTERED=0
for _ in $(seq 1 100); do
  if grep -qiE 'registered|REG2|REG3|group' "$WORK/sender.log"; then REGISTERED=1; break; fi
  sleep 0.1
done
if [[ "$REGISTERED" -ne 1 ]]; then
  echo "FAIL: the sender never registered with our receiver"
  cat "$WORK/sender.log"
  echo "--- server ---"
  tail -40 "$WORK/server.log"
  exit 1
fi
echo "ok: the third-party sender registered"

echo "== publisher through the sender"
# Wait for the sender to report a completed registration.
# It refuses an encoder until its own registration with the receiver has completed:
# it adopts the SRT session and resets its ACK state, and the encoder sees an I/O
# error if it connects earlier.
ESTABLISHED=0
for _ in $(seq 1 150); do
  if grep -q 'connection established' "$WORK/sender.log"; then ESTABLISHED=1; break; fi
  if ! kill -0 "${PIDS[1]}" 2>/dev/null; then break; fi
  sleep 0.1
done
if [[ "$ESTABLISHED" -ne 1 ]]; then
  echo "FAIL: the sender never completed registration with our receiver"
  tail -30 "$WORK/sender.log"
  exit 1
fi
echo "ok: registration established before the encoder starts"

# The encoder is a libsrt caller built from this repository, not ffmpeg: ffmpeg's
# SRT caller in this environment is refused by the sender's handshake window
# regardless of the receiver, so using it would test the wrong thing.
# The source file lives in the crate only while cargo builds the example;
# cleanup removes it on every exit path.
CALLER_SRC=crates/server/examples/interop_caller.rs
mkdir -p crates/server/examples
cat > "$CALLER_SRC" <<'RSEOF'
//! Throwaway encoder used by `scripts/interop-srtla-send.sh`.
//!
//! Connects to an SRT listener, waits for CONNECTED, then sends a fixed number of
//! MPEG-TS-shaped packets and reports how many the library accepted. It exists so
//! the interop test exercises a real libsrt caller against a third-party SRTLA
//! sender without depending on ffmpeg's handshake behaviour.
use srt::*;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

fn main() {
    let mut args = std::env::args().skip(1);
    let port: u16 = args.next().expect("port").parse().expect("port");
    let key = args.next().expect("stream id");
    let packets: usize = args.next().and_then(|v| v.parse().ok()).unwrap_or(600);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let socket = Socket::new().expect("socket");
    socket
        .set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)
        .expect("transtype");
    socket
        .set_int(srt::ffi::SRTO_RCVLATENCY, 500)
        .expect("rcvlatency");
    socket
        .set_int(srt::ffi::SRTO_PEERLATENCY, 500)
        .expect("peerlatency");
    socket
        .set_string(srt::ffi::SRTO_STREAMID, &key)
        .expect("streamid");
    socket.set_bool(srt::ffi::SRTO_SNDSYN, false).expect("sndsyn");
    socket.set_bool(srt::ffi::SRTO_RCVSYN, false).expect("rcvsyn");
    if let Err(e) = socket.connect(&addr) {
        println!("connect failed: {e}");
        std::process::exit(1);
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && socket.state() != srt::ffi::SRTS_CONNECTED {
        std::thread::sleep(Duration::from_millis(10));
    }
    println!("state after connect: {}", socket.state());
    if socket.state() != srt::ffi::SRTS_CONNECTED {
        std::process::exit(1);
    }

    let mut payload = vec![0u8; 1316];
    for (i, chunk) in payload.chunks_mut(188).enumerate() {
        chunk[0] = 0x47;
        chunk[1] = (i as u8) & 0x1f;
        chunk[2] = 0x10;
    }
    let mut sent = 0usize;
    let deadline = Instant::now() + Duration::from_secs(20);
    while sent < packets && Instant::now() < deadline {
        let mut packet = payload.clone();
        packet[0..4].copy_from_slice(&((sent as u32) & 0x7fff_ffff).to_be_bytes());
        packet[4..8].copy_from_slice(&0xc000_0000u32.to_be_bytes());
        packet[8..12].copy_from_slice(&((sent as u32) * 1000).to_be_bytes());
        match socket.send(&packet) {
            Ok(_) => sent += 1,
            Err(e) if e.is(srt::ffi::SRT_EASYNCSND) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => {
                println!("send failed after {sent}: {e}");
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    println!("sent {sent} packets");
    let _ = socket.close();
}
RSEOF

ENCODER_OUT=$("$SERVER" --version >/dev/null 2>&1; echo "placeholder")
# Run the encoder in the background for a longer time so the stats route can be
# queried while it is genuinely publishing; a finished encoder reports offline.
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$HOME/target-srt}
cargo build -q --release -p sls-srtla --example interop_caller 2>/dev/null
"$CARGO_TARGET_DIR/release/examples/interop_caller" "$SENDER_SRT_PORT" "$PUBLISHER_KEY" 3000 \
  > "$WORK/encoder.log" 2>&1 &
PIDS+=($!)
# Wait until the encoder is connected.
for _ in $(seq 1 100); do
  grep -q 'state after connect: 5' "$WORK/encoder.log" 2>/dev/null && break
  sleep 0.1
done
sleep 1
ENCODER_OUT=$(cat "$WORK/encoder.log")
rm -f "$CALLER_SRC"
echo "$ENCODER_OUT" | sed 's/^/   /'
if ! echo "$ENCODER_OUT" | grep -q 'state after connect: 5'; then
  echo "FAIL: the encoder never reached CONNECTED through the sender"
  exit 1
fi

# Query the stats route while the publisher is still live: the encoder exits after
# its packet budget, and a stream that has already gone draining reports offline.
echo "== server statistics for the stream (while live)"
curl -fsS "http://127.0.0.1:$API_PORT/stats?key=$STATS_KEY" > "$WORK/stats.json" 2>/dev/null || true
cat "$WORK/stats.json"
echo

fail=0
if grep -q '"schema":"stats.v1"' "$WORK/stats.json" \
   && grep -q '"publisher_connected":true' "$WORK/stats.json" \
   && ! grep -q "$PUBLISHER_KEY" "$WORK/stats.json"; then
  echo "ok: our /stats reports the third-party publisher as live"
else
  echo "FAIL: /stats did not report the third-party publisher"
  fail=1
fi

echo "== check the aggregate counters"
METRICS=$(curl -fsS "http://127.0.0.1:$API_PORT/metrics")
echo "$METRICS" | grep -E '^srtla_(datagrams|links|acks_sent|data_forwarded)_total|^srtla_(groups|links) ' | head -10

DATAGRAMS=$(echo "$METRICS" | awk '/^srtla_datagrams_total /{print $2}')
LINKS=$(echo "$METRICS" | awk '/^srtla_links /{print $2}')
ACKS=$(echo "$METRICS" | awk '/^srtla_acks_sent_total /{print $2}')
FORWARDED=$(echo "$METRICS" | awk '/^srtla_data_forwarded_total /{print $2}')

if [[ "${DATAGRAMS:-0}" -lt 10 ]]; then echo "FAIL: only ${DATAGRAMS:-0} SRTLA datagrams"; fail=1; fi
if [[ "${LINKS:-0}" -lt 2 ]]; then echo "FAIL: only ${LINKS:-0} links registered (expected 2)"; fail=1; fi
if [[ "${ACKS:-0}" -lt 1 ]]; then echo "FAIL: no SRTLA ACK was sent to a real sender"; fail=1; fi
if [[ "${FORWARDED:-0}" -lt 1 ]]; then echo "FAIL: no data was forwarded upstream"; fail=1; fi
# The encoder must have sent a real amount, not just one packet. Wait for it to
# finish its budget: the counter is printed when the send loop ends.
ENCODER_DONE=0
for _ in $(seq 1 300); do
  if grep -qE 'sent [0-9]+ packets' "$WORK/encoder.log" 2>/dev/null; then ENCODER_DONE=1; break; fi
  sleep 0.1
done
SENT=$(grep -oE 'sent [0-9]+ packets' "$WORK/encoder.log" 2>/dev/null | head -1 | grep -oE '[0-9]+')
if [[ "$ENCODER_DONE" -ne 1 ]]; then
  echo "FAIL: the encoder did not finish its packet budget"
  tail -5 "$WORK/encoder.log"
  fail=1
elif [[ "${SENT:-0}" -lt 100 ]]; then
  echo "FAIL: the encoder only sent ${SENT:-0} packets"
  fail=1
fi
if [[ "$fail" -eq 0 ]]; then
  echo "ok: ACKs and forwarded data are non-zero against a real sender (${SENT} packets from the encoder)"
fi

echo "== sender's own view"
tail -15 "$WORK/sender.log"

echo "== stop"
kill -TERM "${PIDS[0]}" 2>/dev/null || true
wait "${PIDS[0]}" 2>/dev/null || true
PIDS=("${PIDS[@]:1}")

if [[ "$fail" -ne 0 ]]; then
  echo "INTEROP FAILED"
  echo "--- server log ---"
  tail -50 "$WORK/server.log"
  exit 1
fi
echo "INTEROP OK"
