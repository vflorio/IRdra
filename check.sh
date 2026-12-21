#!/usr/bin/env bash
# Everything that must pass before a commit: format, lints and tests of core/, tests of tools/, build and
# lints of firmware/. What depends on the board runs for both: the full one, and the mini.
#
# Usage: ./check.sh
set -euo pipefail
cd "$(dirname "$0")"

# Xtensa toolchain from espup, and cargo-installed tools.
if [[ -f $HOME/export-esp.sh ]]; then
  # shellcheck source=/dev/null
  source "$HOME/export-esp.sh"
fi
export PATH="$HOME/.cargo/bin:$PATH"

step() { printf '\n==> %s\n' "$*"; }

step "core: fmt"
(cd core && cargo fmt --check)
step "core: clippy"
(cd core && cargo clippy --all-targets -- -D warnings)
(cd core && cargo clippy --all-targets --features mini -- -D warnings)
step "core: test"
(cd core && cargo test)
step "core: test, mini"
(cd core && cargo test --features mini)

step "tools: test"
(cd tools && python3 -B -m unittest)

step "firmware: fmt"
(cd firmware && cargo fmt --check)
# The full board last, so that its build is the one left in target/.
for board in mini full; do
  features=()
  if [[ $board == mini ]]; then features=(--features mini); fi
  step "firmware: build, $board"
  (cd firmware && cargo build --release "${features[@]}")
  step "firmware: clippy, $board"
  (cd firmware && cargo clippy --release "${features[@]}" -- -D warnings)
done

step "all checks passed"
