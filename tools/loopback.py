#!/usr/bin/env python3
"""Checks what the board transmits with its own receivers: point a channel's LED at them.

Every protocol is sent with several codes, as a short press and held, and each capture is compared
with what was sent: the code, the carrier, the lead-in, the frame period, and the toggle bit. Then
one capture per protocol is sent back as a raw key, which must look the same. Codes are the fields'
limits and random ones; the seed is printed, so that a failure can be repeated.

`rca` is left out: its 58 kHz carrier is out of the TSOP38238's reach.
"""

import argparse
import random
import sys
from dataclasses import dataclass

from irdra import Board, Error

# Enough for every protocol to repeat, and short enough for the receiver: held for about half
# a second, sony20 and rca38 overflow it.
HOLD_MS = 300
# The board ends a press after 250 ms of silence.
CAPTURE_TIMEOUT_S = 1.5
# The receiver lengthens the marks: the carrier measured is 1 to 3 % low.
CARRIER_TOLERANCE = 0.04
# A lead-in mark or space: the receiver moves each edge by up to about 200 us.
EDGE_TOLERANCE_US = 250
# A frame period or the silence after a frame: software starts each frame and timestamps each burst,
# typically 50 to 200 us late, at times 400.
PERIOD_TOLERANCE_US = 1000
# A mark or space of the same key sent twice.
REPLAY_TOLERANCE_US = 150


@dataclass(frozen=True)
class Protocol:
    name: str
    device_max: int
    subdevice: bool
    function_max: int
    carrier_hz: int
    # First mark and space; None where they depend on the code.
    lead_in: tuple[int, int] | None
    # Start to start of two frames, or the silence between them if the protocol fixes that.
    period_us: int | None = None
    gap_us: int | None = None
    # What a short press decodes to: only the repeats tell nec2 from nec1 and necx1 from necx2.
    short_as: str | None = None
    toggle: bool = False
    # Codes always sent: those whose gap is near the silence that ends a burst in the receiver.
    always: tuple[tuple[int, int, int], ...] = ()


PROTOCOLS = [
    Protocol("nec1", 255, True, 255, 38_400, (9024, 4512), period_us=108_000),
    Protocol("nec2", 255, True, 255, 38_400, (9024, 4512), period_us=108_000, short_as="nec1"),
    Protocol("necx1", 255, True, 255, 38_400, (4512, 4512), period_us=108_000, short_as="necx2"),
    Protocol("necx2", 255, True, 255, 38_400, (4512, 4512), period_us=108_000),
    Protocol("rc5", 31, False, 127, 36_000, None, period_us=114_000, toggle=True),
    Protocol("rc6", 255, False, 255, 36_000, (2664, 888), period_us=107_000, toggle=True),
    Protocol("sony12", 31, False, 127, 40_000, (2400, 600), period_us=45_000),
    Protocol("sony15", 255, False, 127, 40_000, (2400, 600), period_us=45_000),
    Protocol("sony20", 31, True, 127, 40_000, (2400, 600), period_us=45_000,
             always=((1, 15, 0), (1, 31, 0))),
    Protocol("panasonic", 255, True, 255, 37_000, (3456, 1728), gap_us=74_736),
    Protocol("jvc", 255, False, 255, 38_000, (8400, 4200), period_us=59_080),
    Protocol("rca38", 15, False, 255, 38_700, (3680, 3680), gap_us=7_360),
]


def codes(protocol, count, rng):
    """Codes as (device, subdevice or None, function): all bits clear, all set, those to always send,
    and random ones."""
    limits = (protocol.device_max, 255, protocol.function_max)
    picked = [(0, 0, 0), limits, *protocol.always] + [tuple(rng.randint(0, limit) for limit in limits) for _ in range(count)]
    return [(d, s if protocol.subdevice else None, f) for d, s, f in picked]


def notation(name, fields):
    """The code as the board writes it, leaving out a default subdevice."""
    device, subdevice, function = fields
    default = {"nec1": 255 - device, "nec2": 255 - device, "necx1": device, "necx2": device}.get(name)
    return f"{name}:{device}:{function}" if subdevice in (None, default) else f"{name}:{device}.{subdevice}:{function}"


def near(what, seen, expected, tolerance):
    return [] if abs(seen - expected) <= tolerance else [f"{what} {seen}, expected {expected}"]


def problems(protocol, fields, hold_ms, capture):
    """How a capture differs from the key sent."""
    if capture is None:
        return ["nothing received"]
    if not capture["duringTx"]:
        return ["received a key press the board did not send"]
    expected = notation(protocol.name if hold_ms else protocol.short_as or protocol.name, fields)
    if capture["code"] != expected:
        return [f"received as {capture['code']}, expected {expected}"]
    found = ["irregular repeats"] if capture["irregular"] else []
    if capture["carrierHz"] is None:
        found.append("carrier not measured")
    else:
        found += near("carrier", capture["carrierHz"], protocol.carrier_hz, protocol.carrier_hz * CARRIER_TOLERANCE)
    intro = capture["raw"]["intro"]
    if protocol.lead_in:
        found += near("lead-in mark", intro[0], protocol.lead_in[0], EDGE_TOLERANCE_US)
        found += near("lead-in space", intro[1], protocol.lead_in[1], EDGE_TOLERANCE_US)
    if hold_ms and not capture["repeats"]:
        found.append("no repeats")
    elif hold_ms and protocol.gap_us:
        found += near("gap", intro[-1], protocol.gap_us, PERIOD_TOLERANCE_US)
    elif hold_ms:
        # From the repeat, since jvc counts its period from after the lead-in.
        found += near("period", sum(capture["raw"]["repeat"]), protocol.period_us, PERIOD_TOLERANCE_US)
    return found


def replay_problems(sent, seen):
    """How a capture differs from the one it was replayed from."""
    if seen is None:
        return ["nothing received"]
    found = [
        f"{name} {seen[name]}, was {sent[name]}" for name in ("code", "repeats", "toggle") if seen[name] != sent[name]
    ]
    for part in ("intro", "repeat"):
        before, after = (capture["raw"].get(part, []) for capture in (sent, seen))
        if len(before) != len(after):
            found.append(f"{part} of {len(after)} durations, was {len(before)}")
        elif before:
            worst = max(abs(a - b) for a, b in zip(before[:-1], after[:-1]))
            found += near(f"{part} off by", worst, 0, REPLAY_TOLERANCE_US)
            found += near(f"{part} gap", after[-1], before[-1], PERIOD_TOLERANCE_US)
    return found


class Check:
    def __init__(self, board, captures, channel):
        self.board, self.captures, self.channel = board, captures, channel
        self.passed = self.failed = 0

    def send(self, key):
        """Sends a key and returns what the receivers saw of it."""
        while self.captures.next(0) is not None:
            pass  # whatever was pressed before
        self.board.send(self.channel, key)
        return self.captures.next(CAPTURE_TIMEOUT_S)

    def record(self, what, found):
        self.passed += not found
        self.failed += bool(found)
        if found:
            print(f"  FAIL {what}: {'; '.join(found)}")
        return not found

    def protocol(self, protocol, count, rng):
        carriers, toggle, held = [], None, None
        failed = self.failed
        for fields in codes(protocol, count, rng):
            for hold_ms in (0, HOLD_MS):
                code = notation(protocol.name, fields)
                capture = self.send({"code": code, "holdMs": hold_ms})
                found = problems(protocol, fields, hold_ms, capture)
                if capture and protocol.toggle:
                    if capture["toggle"] in (None, toggle):
                        found.append("toggle not flipped")
                    toggle = capture["toggle"]
                if self.record(f"{code} held {hold_ms} ms", found):
                    carriers.append(capture["carrierHz"])
                    held = capture if hold_ms else held
        if held:
            self.record(f"{held['code']} replayed as raw", replay_problems(held, self.send({"raw": held["raw"]})))
        if carriers:
            error = [100 * (hz / protocol.carrier_hz - 1) for hz in (min(carriers), max(carriers))]
            carrier = f"carrier {error[0]:+.1f} to {error[1]:+.1f} %"
        else:
            carrier = "no carrier"
        print(f"{'ok  ' if failed == self.failed else 'FAIL'} {protocol.name:<10} {carrier}", flush=True)


def main():
    names = [p.name for p in PROTOCOLS]
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("board", help="address of the board")
    parser.add_argument("-c", "--channel", type=int, default=0, help="channel with its LED at the receivers (0)")
    parser.add_argument("-n", "--codes", type=int, default=3, help="random codes per protocol (3)")
    parser.add_argument("-p", "--protocol", action="append", choices=names, help="check only this one; repeatable")
    parser.add_argument("-s", "--seed", type=int, default=random.randrange(1 << 32), help="seed of the random codes")
    args = parser.parse_args()

    rng = random.Random(args.seed)
    board = Board(args.board)
    try:
        print(f"{board.status()['hostname']}, channel {args.channel}, seed {args.seed}")
        with board.captures() as captures:
            check = Check(board, captures, args.channel)
            for protocol in PROTOCOLS:
                if not args.protocol or protocol.name in args.protocol:
                    check.protocol(protocol, args.codes, rng)
    except Error as e:
        sys.exit(f"error: {e}")
    print(f"{check.passed} passed, {check.failed} failed")
    sys.exit(1 if check.failed else 0)


if __name__ == "__main__":
    main()
