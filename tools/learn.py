#!/usr/bin/env python3
"""Learns a remote: asks for each key in turn and writes the codes to a JSON map.

Point the remote at the board's receivers and press the key asked for, briefly, then again: a key is
learned when two presses in a row agree. The map is saved after every key; run the same command
again to resume, and only the missing keys are asked for.

While a key is asked for, type and press Enter: nothing to skip the key, b to go back to the
previous one, q to quit.
"""

import argparse
import json
import os
import select
import sys
from collections import Counter
from pathlib import Path

from irdra import Board, Error

DEFAULT_KEYS = [
    *("POWER", *(f"DIGIT_{n}" for n in range(10))),
    *("UP", "DOWN", "LEFT", "RIGHT", "OK", "BACK", "EXIT", "HOME", "MENU"),
    *("RED", "GREEN", "YELLOW", "BLUE"),
    *("VOLUME_UP", "VOLUME_DOWN", "MUTE", "CH_UP", "CH_DOWN"),
]

# Protocols that differ only in how a held key repeats: a short press does not tell them apart, and
# the board assumes the second of each pair's names below.
SHORT_PRESS_OF = {"nec2": "nec1", "necx1": "necx2"}

# Two presses of a raw key: each duration within a fifth, or this if larger.
RAW_SLACK_US = 120

# How often the keyboard is looked at while waiting for a key press.
POLL_S = 0.1


# --- Deciding: pure functions, tested in test_learn.py ---


def family(protocol):
    return SHORT_PRESS_OF.get(protocol, protocol)


def agree(first, second):
    """The key two captures agree on, as the map holds it, or `None`."""
    if first["code"] and second["code"]:
        return agree_on_code(first, second)
    if first["code"] or second["code"]:
        return None
    return agree_on_raw(first, second)


def agree_on_code(first, second):
    if first["code"] == second["code"]:
        return first["code"]
    (protocol_1, fields_1), (protocol_2, fields_2) = (c["code"].split(":", 1) for c in (first, second))
    held = [c for c in (first, second) if c["repeats"]]
    if fields_1 == fields_2 and family(protocol_1) == family(protocol_2) and len(held) == 1:
        return held[0]["code"]
    return None


def agree_on_raw(first, second):
    """Raw keys agree if their frames do; a press too short to repeat agrees with one that did."""
    if first["irregular"] or second["irregular"]:
        return None
    raws = [first["raw"], second["raw"]]
    repeats = [raw["repeat"] for raw in raws if "repeat" in raw]
    if not same_frame(*(raw["intro"] for raw in raws)) or len(repeats) == 2 and not same_frame(*repeats):
        return None
    fullest = next((raw for raw in raws if "repeat" in raw), raws[0])
    # As many repeats as the shorter press: those the remote sends however short the press.
    return {"raw": {**fullest, "minRepeats": min(raw["minRepeats"] for raw in raws)}}


def same_frame(a, b):
    # The last duration is the silence after the frame, which may not have been measured.
    return len(a) == len(b) and all(abs(x - y) <= max(max(x, y) / 5, RAW_SLACK_US) for x, y in zip(a[:-1], b[:-1]))


def same_key(a, b):
    """Whether two keys of the map are the same signal."""
    if isinstance(a, dict) and isinstance(b, dict):
        return same_frame(a["raw"]["intro"], b["raw"]["intro"])
    if isinstance(a, dict) or isinstance(b, dict):
        return False
    (protocol_a, fields_a), (protocol_b, fields_b) = a.split(":", 1), b.split(":", 1)
    return fields_a == fields_b and family(protocol_a) == family(protocol_b)


def device(key):
    """Protocol, device and subdevice of a key, as `nec1:4`; `raw` if not decoded."""
    if isinstance(key, dict):
        return "raw"
    protocol, fields = key.split(":", 1)
    return f"{family(protocol)}:{fields.rsplit(':', 1)[0]}"


def twins(codes, name, key):
    """The other keys of the map with the same signal."""
    return [other for other, learned in codes.items() if other != name and same_key(learned, key)]


def usual_device(codes, name):
    """The device most of the other keys use, once there are enough to tell."""
    devices = Counter(device(key) for other, key in codes.items() if other != name)
    return devices.most_common(1)[0][0] if devices.total() >= 2 else None


def main_protocol(codes):
    protocols = Counter("raw" if isinstance(key, dict) else key.split(":", 1)[0] for key in codes.values())
    return protocols.most_common(1)[0][0] if protocols else None


def describe(capture):
    if capture["code"]:
        return capture["code"]
    return f"not decoded ({len(capture['raw']['intro']) // 2} marks)"


# --- The map file ---


class Map:
    def __init__(self, path, name):
        self.path = path
        self.codes = {}
        self.name = name or path.stem
        if path.exists():
            try:
                saved = json.loads(path.read_text())
                self.codes = dict(saved["codes"])
                self.name = name or saved.get("name", self.name)
            except (ValueError, KeyError, TypeError) as e:
                sys.exit(f"error: {path} is not a key map: {e!r}")

    def save(self):
        """Replaces the file in one step, so that an interruption cannot leave half a map."""
        # One key per line, raw timings included.
        codes = ",\n".join(f"    {json.dumps(name)}: {json.dumps(key)}" for name, key in self.codes.items())
        head = f'"name": {json.dumps(self.name)},\n  "protocol": {json.dumps(main_protocol(self.codes))}'
        partial = self.path.with_name(self.path.name + ".part")
        partial.write_text(f'{{\n  {head},\n  "codes": {{\n{codes}\n  }}\n}}\n')
        os.replace(partial, self.path)


# --- The session ---


class Quit(Exception):
    pass


class Keyboard:
    """Lines typed, read without blocking the wait for a key press."""

    def __init__(self):
        # Unbuffered, so that `select` sees every line not read yet.
        self._input = open(0, "rb", buffering=0, closefd=False)

    def line(self, timeout=None):
        """The line typed, or `None` if none is within `timeout` seconds."""
        if not select.select([self._input], [], [], timeout)[0]:
            return None
        line = self._input.readline()
        if not line:
            raise Quit
        return line.decode(errors="replace").strip().lower()

    def ask(self, question):
        print(question, end=" ", flush=True)
        return self.line()


def learn(captures, keyboard, remote, names):
    """Learns the keys `names`, in order, saving each."""
    at = 0
    while at < len(names):
        while captures.next(0):
            pass  # pressed before it was asked for
        print(f"\n[{at + 1}/{len(names)}] {names[at]}: press it")
        step = learn_key(captures, keyboard, remote, names[at])
        at = max(at + step, 0)


def learn_key(captures, keyboard, remote, name):
    """Learns one key; returns how many keys to move on by, -1 to go back."""
    last = None
    while True:
        typed = keyboard.line(timeout=0)
        if typed == "q":
            raise Quit
        if typed == "b":
            return -1
        if typed == "":
            print("  skipped")
            return 1
        capture = captures.next(POLL_S)
        if capture is None:
            continue
        if capture["duringTx"]:
            print("  ignored: the board was transmitting")
            continue
        key = last and agree(last, capture)
        if not key:
            again = "press it again" if last is None else "not the same as before, press it again"
            print(f"  {describe(capture)}: {again}")
            last = capture
            continue
        if not confirm(keyboard, remote.codes, name, key):
            print("  discarded, press it again")
            last = None
            continue
        remote.codes[name] = key
        remote.save()
        print(f"  learned: {key if isinstance(key, str) else 'raw timings'}")
        return 1


def confirm(keyboard, codes, name, key):
    """Warns of a key unlike the others; asks whether to keep one equal to another."""
    usual = usual_device(codes, name)
    if usual and device(key) != usual:
        print(f"  warning: {device(key)}, while most keys are {usual}")
    if same := twins(codes, name, key):
        return keyboard.ask(f"  same as {', '.join(same)}. Keep it? [y/N]") == "y"
    return True


def replay(board, keyboard, remote, names, channel):
    """Sends every key on `channel` and asks whether the device reacted; returns those that failed."""
    print(f"\nReplaying on channel {channel}. Enter sends the key, s skips it, q quits.")
    failed = []
    for name in names:
        key = remote.codes[name]
        answer = keyboard.ask(f"{name}:")
        if answer == "q":
            return failed
        while answer != "s":
            try:
                board.send(channel, {"code": key} if isinstance(key, str) else key)
            except Error as e:
                print(f"  {e}")
            answer = keyboard.ask("  did the device react? [Y/n, r to send again]")
            if answer == "q":
                return failed
            if answer == "r":
                continue
            if answer == "n":
                failed.append(name)
            break
    return failed


def arguments():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("board", help="address of the board")
    parser.add_argument("map", type=Path, help="JSON file to write, or to complete")
    parser.add_argument("keys", nargs="*", metavar="KEY", help="names of the keys (those of a television)")
    parser.add_argument("--name", help="name of the remote (the file's name)")
    parser.add_argument("--redo", action="store_true", help="ask also for the keys already in the map")
    parser.add_argument("--replay", type=int, metavar="CHANNEL", help="then send every key on this channel")
    # Intermixed, so that the keys may also follow the options.
    return parser.parse_intermixed_args()


def main():
    args = arguments()
    names = list(dict.fromkeys(args.keys or DEFAULT_KEYS))
    remote = Map(args.map, args.name)
    wanted = [name for name in names if args.redo or name not in remote.codes]
    if len(wanted) < len(names):
        print(f"{len(names) - len(wanted)} keys already in {args.map}")
    board, keyboard = Board(args.board), Keyboard()
    try:
        print(f"board {board.status()['hostname']}")
        if wanted:
            print("Press each key briefly, twice. Enter skips a key, b goes back, q quits.")
            with board.captures() as captures:
                learn(captures, keyboard, remote, wanted)
        if args.replay is not None:
            known = [name for name in names if name in remote.codes]
            if failed := replay(board, keyboard, remote, known, args.replay):
                print(f"\nno reaction to: {' '.join(failed)}; learn them again with --redo {' '.join(failed)}")
    except (Quit, KeyboardInterrupt):
        print("\nstopped: run the same command to resume")
    except Error as e:
        sys.exit(f"error: {e}\nwhat was learned is in {args.map}: run the same command to resume")
    missing = [name for name in names if name not in remote.codes]
    print(f"\n{len(remote.codes)} keys in {args.map}" + (f", missing: {' '.join(missing)}" if missing else ""))


if __name__ == "__main__":
    main()
