#!/usr/bin/env python3
"""Loads the board with a sequence on every channel at once, and checks that all are sent whole.

First the same sequence is sent alone on each channel, for its time without competition. Then all
the channels send theirs together, over one control connection: every one must complete, none faster
than when alone. On a board with receivers, one channel's LED must point at them, so that its frames
are checked too: every key sent on it must be seen, in order, decoded, with its repeats at the right
period.
"""

import argparse
import sys
import time
from contextlib import nullcontext

from control import Controller
from irdra import Board, Error
from loopback import CAPTURE_TIMEOUT_S, PROTOCOLS, notation, problems

# The board ends a press after 250 ms of silence: with less between keys, two would be one press.
KEY_DELAY_MIN_MS = 300
HOLD_MS = 300
# Between two keys of a channel, with the others sending keys of up to half a second.
LOADED_TIMEOUT_S = 10
# For all the sequences together: 25 keys each, and as long again.
ALL_TIMEOUT_S = 240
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
    failed = 0
    try:
        status = board.status()
        channels = len(status["queued"])
        listening = status["board"] != "mini"
        sequences = [sequence(channel, args.keys) for channel in range(channels)]
        print(f"{status['hostname']}, {args.keys} keys on each of {channels} channels")
        # One sequence of each kind is enough: the length of a key does not depend on the channel.
        alone = []
        for channel in range(len(MIX)):
            reply = board.send(channel, *body(sequences[channel]), key_delay_ms=args.delay)
            alone.append(reply["durationMs"])
            print(f"channel {channel} alone: {reply['durationMs']} ms")

        time.sleep(1)
        with board.captures() if listening else nullcontext() as captures, Controller(args.board) as controller:
            start = time.monotonic()
            # Unlike those of an earlier run, which the board remembers.
            jobs = [f"load-{time.time_ns():x}-{channel}" for channel in range(channels)]
            for channel, job in enumerate(jobs):
                controller.send(job, channel, *body(sequences[channel]), key_delay_ms=args.delay)
            ended = controller.wait(jobs, ALL_TIMEOUT_S)
            elapsed = time.monotonic() - start
            # What came meanwhile is in the buffers of the connection.
            received = seen(captures, sequences[args.channel]) if listening else []

        for channel, job in enumerate(jobs):
            kind, reply = ended.get(job, ("no outcome", {}))
            expected = alone[channel % len(MIX)]
            found = received if channel == args.channel else []
            if kind != "sent":
                found = found + [reply.get("error", kind)]
            elif reply["durationMs"] < expected - TIMING_TOLERANCE_MS:
                found = found + [f"took {reply['durationMs']} ms, {expected} alone"]
            failed += bool(found)
            times = f"waited {reply['waitMs']} ms, took {reply['durationMs']}" if kind == "sent" else ""
            print(f"{'FAIL' if found else 'ok  '} channel {channel}: {times}")
            for what in found:
                print(f"       {what}")
        print(f"all done in {elapsed:.1f} s")
    except Error as e:
        sys.exit(f"error: {e}")
    print(f"{channels - failed} passed, {failed} failed")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
