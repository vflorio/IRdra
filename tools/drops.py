#!/usr/bin/env python3
"""Cuts the control connection at random while keys are sent, and checks that each goes out exactly once.

Every job is one NEC key, one frame. When the connection is cut, in the middle of a line or between
two, the jobs without an outcome are sent again with the same id, as a controller would. At the end
every job must be reported sent, and the frames the board counted on each channel must be as many as
the jobs. Nothing else may use the board meanwhile. No LED is needed.
"""

import argparse
import json
import random
import sys
import time

from control import Controller
from irdra import Board, Error

# Jobs without an outcome at once: some lines are still on their way when the connection is cut.
IN_FLIGHT = 24
# Keys are about 70 ms each, and IN_FLIGHT of them wait for each other.
DRAIN_TIMEOUT_S = 30
# Right after a cut the board may have no socket listening yet: on the bench, for up to 25 ms.
REFUSED_MAX_S = 2
RETRY_PERIOD_S = 0.01


def key(n):
    # A device no television nearby should answer to.
    return {"code": f"nec1:222.77:{n % 256}"}


def reconnect(connect):
    """Connects as a controller should: a refusal just after a cut is worth another try."""
    deadline = time.monotonic() + REFUSED_MAX_S
    while True:
        try:
            return connect()
        except Error as e:
            if not isinstance(e.__cause__, ConnectionRefusedError) or time.monotonic() >= deadline:
                raise
        time.sleep(RETRY_PERIOD_S)


def run(connect, frames, channels, seconds, rng):
    """Returns the number of jobs, of cuts, and the problems found."""
    before = frames()
    waiting, sent, found = {}, [0] * channels, []
    prefix = f"{rng.getrandbits(32):08x}"
    jobs = cuts = 0
    boot = None
    end = time.monotonic() + seconds
    while waiting or time.monotonic() < end:
        closing = time.monotonic() >= end
        with reconnect(connect) as controller:
            if boot not in (None, controller.hello["boot"]):
                return jobs, cuts, found + ["the board restarted"]
            boot = controller.hello["boot"]
            for job, channel in waiting.items():
                controller.send(job, channel, key(int(job.split("-")[1])))
            cut = time.monotonic() + (DRAIN_TIMEOUT_S if closing else rng.uniform(0, 2))
            while time.monotonic() < cut and (waiting or not closing):
                if not closing and len(waiting) < IN_FLIGHT:
                    job, channel = f"{prefix}-{jobs}", rng.randrange(channels)
                    waiting[job] = channel
                    controller.send(job, channel, key(jobs))
                    jobs += 1
                line = controller.next(0.01)
                if line is None or line[0] in ("accepted", "capture"):
                    continue
                kind, body = line
                # A job may be told twice, when the answer to its second send crosses its outcome.
                channel = waiting.pop(body.get("id"), None)
                if channel is None:
                    continue
                if kind == "sent":
                    sent[channel] += 1
                else:
                    found.append(f"{kind}: {body}")
            if closing:
                break
            # Half a line, sometimes: the board must not take it for a job.
            if rng.random() < 0.5:
                line = json.dumps({"send": {"id": f"{prefix}-half", "channel": 0, "keys": [key(0)]}}).encode()
                controller.write_bytes(line[: rng.randrange(1, len(line))])
            cuts += 1
    found += [f"{job}: no outcome" for job in waiting]
    counted = [now - then for now, then in zip(frames(), before)]
    for channel, (wanted, got) in enumerate(zip(sent, counted)):
        if wanted != got:
            found.append(f"channel {channel}: {wanted} keys reported sent, {got} frames out")
    return jobs, cuts, found


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("board", help="address of the board")
    parser.add_argument("-t", "--time", type=float, default=45, help="seconds (45)")
    parser.add_argument("-s", "--seed", type=int, default=random.randrange(10**6), help="to repeat a run")
    args = parser.parse_args()
    board = Board(args.board)
    try:
        status = board.status()
        print(f"{status['hostname']}, {args.time:.0f} s, seed {args.seed}")
        jobs, cuts, found = run(
            lambda: Controller(args.board),
            lambda: board.status()["counters"]["framesSent"],
            len(status["queued"]),
            args.time,
            random.Random(args.seed),
        )
    except Error as e:
        sys.exit(f"error: {e}")
    for what in found:
        print(f"FAIL {what}")
    print(f"{jobs} jobs, {cuts} cuts, {len(found)} problems")
    sys.exit(1 if found else 0)


if __name__ == "__main__":
    main()
