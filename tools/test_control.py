"""Tests of control.py and drops.py against a pretend board: run by check.sh."""

import json
import random
import socket
import threading
import time
import unittest

import drops
from control import Controller
from irdra import Error

CHANNELS = 4


class PretendBoard:
    """Takes one connection at a time, and sends each job as soon as it reads it. `forgetful`, it sends
    again a job that it has sent already."""

    def __init__(self, forgetful=False):
        self.forgetful, self.done, self.frames = forgetful, set(), [0] * CHANNELS
        self._server = socket.create_server(("127.0.0.1", 0))
        self.port = self._server.getsockname()[1]
        self._thread = threading.Thread(target=self._run)
        self._thread.start()

    def close(self):
        # Wakes up accept.
        self._server.shutdown(socket.SHUT_RDWR)
        self._server.close()
        self._thread.join()

    def _run(self):
        while True:
            try:
                connection, _ = self._server.accept()
            except OSError:
                return
            with connection:
                try:
                    self._serve(connection)
                except OSError:
                    pass  # cut

    def _serve(self, connection):
        def reply(kind, body):
            connection.sendall(json.dumps({kind: body}).encode() + b"\n")

        reply("hello", {"boot": 7})
        for line in connection.makefile("rb"):
            if not line.endswith(b"\n"):
                return
            ((kind, body),) = json.loads(line).items()
            if kind == "ping":
                reply("pong", {})
                continue
            if self.forgetful or body["id"] not in self.done:
                self.done.add(body["id"])
                self.frames[body["channel"]] += 1
                reply("accepted", {"id": body["id"]})
            reply("sent", {"id": body["id"], "waitMs": 0, "durationMs": 67})


class ControlTest(unittest.TestCase):
    def board(self, **kwargs):
        board = PretendBoard(**kwargs)
        self.addCleanup(board.close)
        return board

    def drops(self, board):
        # The board may still be reading what was sent before the last cut.
        def frames():
            time.sleep(0.05)
            return list(board.frames)

        return drops.run(lambda: Controller("127.0.0.1", board.port), frames, CHANNELS, 4, random.Random(1))

    def test_jobs_are_waited_for_together(self):
        with Controller("127.0.0.1", self.board().port) as controller:
            self.assertEqual(controller.hello, {"boot": 7})
            for n in range(CHANNELS):
                controller.send(str(n), n, {"code": "nec1:4:8"})
            ended = controller.wait("0123", 5)
            self.assertEqual({job: kind for job, (kind, _) in ended.items()}, dict.fromkeys("0123", "sent"))
            self.assertEqual(controller.wait(["other"], 0.05), {})

    def test_no_board(self):
        board = PretendBoard()
        board.close()
        with self.assertRaises(Error):
            Controller("127.0.0.1", board.port)

    def test_a_board_that_remembers_passes_the_drops(self):
        jobs, cuts, found = self.drops(self.board())
        self.assertEqual(found, [])
        self.assertGreater(min(jobs, cuts), 0)

    def test_a_board_that_sends_twice_does_not(self):
        _, _, found = self.drops(self.board(forgetful=True))
        self.assertTrue(any("frames out" in what for what in found), found)


if __name__ == "__main__":
    unittest.main()
