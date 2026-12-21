#!/usr/bin/env bash
# Everything that must pass before a commit: format, lints and tests of core/, tests of tools/, build and
# lints of firmware/. What depends on the board runs for each build: the full one, with
# Ethernet and with Wi-Fi, and the mini.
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
# The default build last, so that it is the one left in target/.
for board in mini wifi full; do
  features=()
  bins=(--bins)
  # Without phy-probe, which is about Ethernet and does not link with the radio.
  if [[ $board != full ]]; then features=(--features "$board") bins=(--bin irdra); fi
  step "firmware: build, $board"
  (cd firmware && cargo build --release "${bins[@]}" "${features[@]}")
  step "firmware: clippy, $board"
  (cd firmware && cargo clippy --release "${features[@]}" -- -D warnings)
done

step "all checks passed"
