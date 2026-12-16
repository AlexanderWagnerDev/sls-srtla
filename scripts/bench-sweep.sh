#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
#
# Run the throughput benchmark across payload sizes and player counts, and print
# only the result lines.
#
# The delivery percentage is the number that matters: on loopback with a generous
# latency window it should be close to 100 %. A low number means the sender
# outpaced what the latency window can absorb, not necessarily a server defect, so
# the sweep varies both axes before drawing a conclusion.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN=${1:-$HOME/target-srt/release/examples/bench_throughput}

for ts in 1 2 4 7; do
  for players in 1 2; do
    echo "--- $ts TS packet(s), $players player(s) ---"
    "$BIN" 3 "$players" "$ts" 2>/dev/null | sed -n '3,6p'
    echo
  done
done
