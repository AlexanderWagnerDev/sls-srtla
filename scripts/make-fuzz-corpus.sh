#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
#
# Regenerate the fuzz seed corpus.
#
# libFuzzer finds nothing in the registration path from random bytes: a valid REG1
# is 258 bytes with a specific type. These seeds encode each packet shape the
# parser accepts, so mutations start inside the interesting code instead of the
# rejection path.
#
# Each file is: 2 bytes source port (big endian), then the datagram.
set -euo pipefail

DIR="$(cd "$(dirname "$0")/.." && pwd)/crates/srtla/fuzz/corpus/classify"
mkdir -p "$DIR"

emit() {
  local name=$1
  local port=$2
  shift 2
  # "$@" are decimal byte values.
  local out=()
  out+=("$(printf '\\x%02x\\x%02x' $((port >> 8)) $((port & 0xff)))")
  local bytes=()
  for b in "$@"; do
    bytes+=("$(printf '\\x%02x' "$b")")
  done
  printf "${out[0]}$(printf '%s' "${bytes[@]}")" > "$1" 2>/dev/null || true
}

# A tiny Python one-liner is far less error-prone than printf gymnastics for
# binary output, and python3 is present everywhere this script runs.
python3 - "$DIR" <<'PY'
import os
import struct
import sys

out = sys.argv[1]

def write(name, port, datagram):
    with open(os.path.join(out, name), 'wb') as f:
        f.write(struct.pack('>H', port) + datagram)

def reg1(sender_byte=0x42):
    return struct.pack('>H', 0x9200) + bytes([sender_byte]) * 256

def reg2(full_id):
    return struct.pack('>H', 0x9201) + full_id

def keepalive(length, rtt_us=None):
    v = bytearray(struct.pack('>H', 0x9000) + b'\x00' * (length - 2))
    if rtt_us is not None and length >= 38:
        v[10:12] = struct.pack('>H', 0xC01F)
        v[12:14] = struct.pack('>H', 1)
        v[26:30] = struct.pack('>I', rtt_us)
    return bytes(v)

def ack(seqnos):
    v = bytearray(struct.pack('>HHI', 0x9100, 0x0000, 0)[:4])
    for sn in seqnos:
        v += struct.pack('>I', sn)
    return bytes(v)

def srt_data(seqno, msgno=0xC0000000, ts=1000, length=1316):
    v = bytearray(length)
    v[0:4] = struct.pack('>I', seqno)
    v[4:8] = struct.pack('>I', msgno)
    v[8:12] = struct.pack('>I', ts)
    v[12:16] = struct.pack('>I', 1)
    return bytes(v)

def srt_control(kind, length=16):
    v = bytearray(length)
    v[0:2] = struct.pack('>H', kind)
    return bytes(v)

# Registration, then a synthetic full id built from the same sender half.
sender = bytes([0x42]) * 128
write('reg1.bin', 1000, reg1())
write('reg2.bin', 1000, reg2(sender + bytes(range(128))))

# Keepalives in every documented form, one with the extended RTT field.
for n in (2, 10, 32, 38):
    write(f'keepalive-{n}.bin', 1000, keepalive(n))
write('keepalive-ext.bin', 1000, keepalive(38, rtt_us=42_500))

# ACKs at the minimum, the normal batch, and the maximum.
write('ack-1.bin', 1000, ack([1]))
write('ack-10.bin', 1000, ack(list(range(100, 110))))

# SRT data at a normal and a minimal size, a retransmit, and control packets.
write('srt-data.bin', 1000, srt_data(1))
write('srt-data-min.bin', 1000, srt_data(1, length=16))
write('srt-data-rexmit.bin', 1000, srt_data(7, msgno=0xC4000000))
write('srt-ack.bin', 1000, srt_control(0x8002))
write('srt-nak.bin', 1000, srt_control(0x8003))
write('srt-handshake.bin', 1000, srt_control(0x8000, 48))

# The boundary cases the parser must reject, kept so mutations explore them.
write('reg1-short.bin', 1000, reg1()[:257])
write('reg1-long.bin', 1000, reg1() + b'\x00')
write('ack-padded.bin', 1000, ack([1]) + b'\x00\x00\x00\x00')
write('unknown-type.bin', 1000, struct.pack('>H', 0x92FF) + b'\x00' * 6)
write('tiny.bin', 1000, b'\x00')
write('two-bytes.bin', 1000, b'\x00\x01')
PY

echo "wrote $(ls -1 "$DIR" | grep -c '\.bin$') seed(s) to $DIR"
