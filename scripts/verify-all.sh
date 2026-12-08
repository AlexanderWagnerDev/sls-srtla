#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
#
# Run every gate that CI runs, locally, in the same order. One command to answer
# "is this branch shippable" without waiting for a runner.
set -uo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/target-srt}"

fail=0
step() {
  local name=$1
  shift
  printf '%-42s' "$name"
  if "$@" > /tmp/gate.log 2>&1; then
    echo "ok"
  else
    echo "FAIL"
    tail -20 /tmp/gate.log
    fail=$((fail + 1))
  fi
}

step "rustfmt" cargo fmt --all -- --check
step "clippy (-D warnings)" cargo clippy --workspace --all-targets -- -D warnings
step "tests (workspace)" cargo test --workspace
step "doc tests" cargo test --workspace --doc
step "docs match the code" bash scripts/docs-check.sh
step "workflows are valid and pinned" python3 scripts/yaml-check.py
step "cargo-deny (licenses, bans, sources)" cargo deny check licenses bans sources
step "release build" cargo build --release --bin srt-srtla-server
step "smoke test (real binary)" bash scripts/smoke-test.sh "$CARGO_TARGET_DIR/release/srt-srtla-server"

echo
if [ "$fail" -ne 0 ]; then
  echo "$fail gate(s) failed"
  exit 1
fi
echo "all gates passed"
