#!/usr/bin/env python3
"""Loads the board with a sequence on every channel at once, and checks that all are sent whole.

First the same sequence is sent alone on each channel, for its time without competition. Then all
the channels send theirs together: every one must complete, none faster than when alone. One
channel's LED must point at the receivers, so that its frames are checked too: every key sent on it
must be seen, in order, decoded, with its repeats at the right period.
"""

import argparse
import sys
import time
from concurrent.futures import ThreadPoolExecutor

from irdra import Board, Error
from loopback import CAPTURE_TIMEOUT_S, PROTOCOLS, notation, problems

CHANNELS = 16
# The board ends a press after 250 ms of silence: with less between keys, two would be one press.
KEY_DELAY_MIN_MS = 300
HOLD_MS = 300
# Between two keys of a channel, with the other 15 sending keys of up to half a second.
LOADED_TIMEOUT_S = 10
# Times are rounded to the millisecond, and a key starts up to about half a millisecond late.
TIMING_TOLERANCE_MS = 2

# Protocols whose frames have a period to check, all different in length.
MIX = [p for p in PROTOCOLS if p.name in ("nec1", "necx2", "rc6", "sony12", "panasonic")]


def sequence(channel, count):
    """`count` keys as (protocol, fields, held), different from channel to channel."""
    keys = []
    for i in range(count):
        protocol = MIX[(channel + i) % len(MIX)]
        device = (17 * channel + 3) % (protocol.device_max + 1)
        # A subdevice equal to neither default, so the notation is the same everywhere.
        keys.append((protocol, (device, 77 if protocol.subdevice else None, 10 * i + 1), HOLD_MS if i % 2 else 0))
    return keys


def body(keys):
    return [{"code": notation(protocol.name, fields), "holdMs": hold_ms} for protocol, fields, hold_ms in keys]


def timed(board, channel, keys, delay_ms):
    """Sends a sequence; returns the board's reply, or the error as a string."""
    try:
        return board.send(channel, *body(keys), key_delay_ms=delay_ms)
    except Error as e:
        return str(e)


def seen(captures, keys):
    """Compares what the receivers saw with the sequence sent; returns the problems. Between two keys
    of a channel, every other one may send a key."""
    found = []
    for i, (protocol, fields, hold_ms) in enumerate(keys):
        capture = captures.next(LOADED_TIMEOUT_S)
        wrong = problems(protocol, fields, hold_ms, capture)
        found += [f"key {i} ({notation(protocol.name, fields)}): {what}" for what in wrong]
        if capture is None:
            break
    extra = 0
    while captures.next(CAPTURE_TIMEOUT_S):
        extra += 1
    return found + ([f"{extra} key presses too many"] if extra else [])


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("board", help="address of the board")
    parser.add_argument("-c", "--channel", type=int, default=0, help="channel with its LED at the receivers (0)")
    parser.add_argument("-n", "--keys", type=int, default=10, help="keys per sequence (10, at most 25)")
    parser.add_argument("-d", "--delay", type=int, default=KEY_DELAY_MIN_MS, help="keyDelayMs, at least 300 (300)")
    args = parser.parse_args()
    if not 1 <= args.keys <= 25 or args.delay < KEY_DELAY_MIN_MS:
        parser.error("1 to 25 keys, and a delay of 300 ms or more")

    board = Board(args.board)
    sequences = [sequence(channel, args.keys) for channel in range(CHANNELS)]
    failed = 0
    try:
        print(f"{board.status()['hostname']}, {args.keys} keys on each of {CHANNELS} channels")
        # One sequence of each kind is enough: the length of a key does not depend on the channel.
        alone = []
        for channel in range(len(MIX)):
            reply = timed(board, channel, sequences[channel], args.delay)
            if isinstance(reply, str):
                raise Error(reply)
            alone.append(reply["durationMs"])
            print(f"channel {channel} alone: {reply['durationMs']} ms")

        time.sleep(1)
        with board.captures() as captures, ThreadPoolExecutor(CHANNELS) as pool:
            start = time.monotonic()
            replies = [pool.submit(timed, board, c, sequences[c], args.delay) for c in range(CHANNELS)]
            received = seen(captures, sequences[args.channel])
            replies = [reply.result() for reply in replies]
            elapsed = time.monotonic() - start

        for channel, reply in enumerate(replies):
            expected = alone[channel % len(MIX)]
            found = received if channel == args.channel else []
            if isinstance(reply, str):
                found = found + [reply]
            elif not reply["ok"]:
                found = found + [reply["error"]]
            elif reply["durationMs"] < expected - TIMING_TOLERANCE_MS:
                found = found + [f"took {reply['durationMs']} ms, {expected} alone"]
            failed += bool(found)
            times = "" if isinstance(reply, str) else f"waited {reply.get('waitMs')} ms, took {reply.get('durationMs')}"
            print(f"{'FAIL' if found else 'ok  '} channel {channel}: {times}")
            for what in found:
                print(f"       {what}")
        print(f"all done in {elapsed:.1f} s")
    except Error as e:
        sys.exit(f"error: {e}")
    print(f"{CHANNELS - failed} passed, {failed} failed")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
