#!/usr/bin/env bash
# Everything that must pass before a commit: format, lints and tests of core/, tests of tools/, build and
# lints of firmware/.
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
step "core: test"
(cd core && cargo test)

step "tools: test"
(cd tools && python3 -B -m unittest)

step "firmware: build"
(cd firmware && cargo build --release)
step "firmware: clippy"
(cd firmware && cargo clippy --release -- -D warnings)

step "all checks passed"
