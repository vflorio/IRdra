#!/usr/bin/env bash
# Build the firmware in release mode and flash it to the board over USB.
#
# Usage: ./flash.sh [-B BOARD] [-w] [-b BIN] [-m] [-p PORT]
#   -B BOARD  board to build for: full (default, the ESP32-POE-ISO) or mini
#   -w        Wi-Fi instead of Ethernet on the full board; the mini always has Wi-Fi
#   -b BIN    binary to flash: irdra (default) or phy-probe
#   -m        open the serial monitor after flashing
#   -p PORT   serial port, e.g. /dev/ttyUSB0 (default: espflash picks the board it recognizes)
set -euo pipefail
cd "$(dirname "$0")"

bin=irdra
features=()
monitor=()
port=()
while getopts "B:wb:mp:h" opt; do
  case $opt in
    B)
      case $OPTARG in
        full) ;;
        mini) features+=(--features mini) ;;
        *) echo "unknown board: $OPTARG (full or mini)" >&2; exit 2 ;;
      esac
      ;;
    w) features+=(--features wifi) ;;
    b) bin=$OPTARG ;;
    m) monitor=(--monitor) ;;
    p) port=(--port "$OPTARG") ;;
    *) sed -n '2,10s/^# \{0,1\}//p' "$0"; exit 2 ;;
  esac
done

# Xtensa toolchain from espup, and cargo-installed tools (espflash).
if [[ -f $HOME/export-esp.sh ]]; then
  # shellcheck source=/dev/null
  source "$HOME/export-esp.sh"
fi
export PATH="$HOME/.cargo/bin:$PATH"

cargo build --release --bin "$bin" "${features[@]}"
# The flash of both boards takes 80 MHz, and the radio empties the instruction cache all the time: at the
# default 40 MHz a repeat starts up to twice as late.
espflash flash --chip esp32 --flash-freq 80mhz "${port[@]}" "${monitor[@]}" "target/xtensa-esp32-none-elf/release/$bin"
