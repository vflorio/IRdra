#!/usr/bin/env bash
# Build the firmware in release mode and flash it to the ESP32-POE-ISO over USB.
#
# Usage: ./flash.sh [-b BIN] [-m] [-p PORT]
#   -b BIN    binary to flash: irdra (default) or phy-probe
#   -m        open the serial monitor after flashing
#   -p PORT   serial port, e.g. /dev/ttyUSB0 (default: espflash picks the board it recognizes)
set -euo pipefail
cd "$(dirname "$0")"

bin=irdra
monitor=()
port=()
while getopts "b:mp:h" opt; do
  case $opt in
    b) bin=$OPTARG ;;
    m) monitor=(--monitor) ;;
    p) port=(--port "$OPTARG") ;;
    *) sed -n '2,8s/^# \{0,1\}//p' "$0"; exit 2 ;;
  esac
done

# Xtensa toolchain from espup, and cargo-installed tools (espflash).
if [[ -f $HOME/export-esp.sh ]]; then
  # shellcheck source=/dev/null
  source "$HOME/export-esp.sh"
fi
export PATH="$HOME/.cargo/bin:$PATH"

cargo build --release --bin "$bin"
espflash flash --chip esp32 "${port[@]}" "${monitor[@]}" "target/xtensa-esp32-none-elf/release/$bin"
