#!/usr/bin/env bash
# Talk to the firmware over the serial port.
#
# Usage:
#   ./console.sh [-p PORT]                       interactive monitor (resets the board; Ctrl+C to quit)
#   ./console.sh [-p PORT] [-d SECONDS] CMD...   send each command, print the reply, then exit
#
#   -p PORT      serial port, e.g. /dev/ttyUSB0 or /dev/cu.usbserial-1410 (default: the only one found)
#   -d SECONDS   pause after each command, e.g. to measure S0-S3 with a multimeter
#
# Examples:
#   ./console.sh 5                    select channel 5
#   ./console.sh -d 2 $(seq 0 15)     step through all channels, 2 s each
set -euo pipefail
cd "$(dirname "$0")"

usage() { sed -n '2,14s/^# \{0,1\}//p' "$0"; exit 2; }

port=""
pause=0
while getopts "p:d:h" opt; do
  case $opt in
    p) port=$OPTARG ;;
    d) pause=$OPTARG ;;
    *) usage ;;
  esac
done
shift $((OPTIND - 1))

if [[ -z $port ]]; then
  shopt -s nullglob
  # Linux, then macOS (the CH340 of the board shows up as cu.usbserial-* or cu.wchusbserial*)
  ports=(/dev/ttyUSB* /dev/ttyACM* /dev/cu.usbserial-* /dev/cu.wchusbserial*)
  shopt -u nullglob
  case ${#ports[@]} in
    0) echo "no serial port found: is the board plugged in?" >&2; exit 1 ;;
    1) port=${ports[0]} ;;
    *) echo "several serial ports (${ports[*]}): pick one with -p" >&2; exit 1 ;;
  esac
fi

# Interactive: espflash monitor forwards keystrokes and decodes panic backtraces with the ELF.
if [[ $# -eq 0 ]]; then
  export PATH="$HOME/.cargo/bin:$PATH"
  elf=target/xtensa-esp32-none-elf/release/irdra
  elf_arg=()
  [[ -f $elf ]] && elf_arg=(--elf "$elf")
  exec espflash monitor --chip esp32 --port "$port" "${elf_arg[@]}"
fi

# Batch: raw 115200 8N1, and leave DTR/RTS alone on close so the board is not reset.
# GNU stty names the device with -F, BSD (macOS) stty with -f.
if [[ $(uname) == Darwin ]]; then stty_dev=-f; else stty_dev=-F; fi
stty "$stty_dev" "$port" 115200 raw -echo -hupcl
exec 3<>"$port"
trap 'exec 3>&-' EXIT

# Throw away whatever the board printed before we opened the port.
while IFS= read -r -t 0.1 _ <&3; do :; done

for cmd in "$@"; do
  printf '%s\r' "$cmd" >&3
  # Print the reply until the board stays silent for 0.3 s.
  while IFS= read -r -t 0.3 line <&3; do
    line=${line%$'\r'}
    [[ -n $line ]] && printf '%s\n' "$line"
  done
  sleep "$pause"
done
