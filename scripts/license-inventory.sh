#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
#
# Print a licence inventory of every crate in the dependency graph, grouped by
# licence identifier, so a human can eyeball the list against deny.toml.
#
# CI runs `cargo deny check licenses`; this script is for the audit trail and for
# answering "what are we shipping" without installing anything extra.
set -euo pipefail

cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/target-srt}"

echo "== dependency count =="
cargo tree --workspace --prefix none --no-dedupe 2>/dev/null | wc -l

echo
echo "== licences (from Cargo metadata) =="
# `cargo metadata` is JSON; extract each package's name and licence.
cargo metadata --format-version 1 2>/dev/null \
  | tr ',' '\n' \
  | grep -o '"license":"[^"]*"' \
  | sed 's/"license":"//; s/"$//' \
  | sort | uniq -c | sort -rn

echo
echo "== packages with no licence field =="
# A missing licence is a supply-chain question, not a build error; list them.
cargo metadata --format-version 1 2>/dev/null \
  | tr '{' '\n' \
  | grep '"license":null' \
  | sed 's/.*"name":"//; s/".*//' \
  | sort -u || true

echo
echo "== vendored native code =="
echo "Haivision libsrt: MPL-2.0 (third_party/srt/LICENSE)"
echo "OpenSSL: linked natively by libsrt, not a Rust crate"
