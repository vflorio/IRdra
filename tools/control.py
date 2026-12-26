"""Client of the board's control connection, for the tools in this folder. Standard library only.

One connection carries the jobs of every channel: `send` returns at once, and `next` or `wait` say
how each job ended. After a drop, connect again and send what has no outcome yet with the same `id`:
the board never sends a job twice, unless `boot` in its `hello` has changed.
"""

import json
import socket
import time

from irdra import Error

PORT = 4747
# The board closes a connection that is silent for 15 s.
PING_PERIOD_S = 5
SILENCE_MAX_S = 15
ENDINGS = ("sent", "cancelled", "failed", "refused")


class Controller:
    """Use it in a `with`."""

    def __init__(self, host, port=PORT):
        self._buffer = b""
        try:
            self._socket = socket.create_connection((host.partition(":")[0], port), timeout=SILENCE_MAX_S)
        except OSError as e:
            raise Error(f"control connection: {e}") from e
        self._socket.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self._heard = self._pinged = time.monotonic()
        try:
            kind, self.hello = self.next(SILENCE_MAX_S) or (None, None)
            if kind != "hello":
                raise Error(f"control connection: the board did not say hello, but {kind}")
        except BaseException:
            self.close()
            raise

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def close(self):
        self._socket.close()

    def send(self, job, channel, *keys, key_delay_ms=None):
        """Queues `keys`, each a dict with `code` or `raw` and maybe `holdMs`, as the job named `job`."""
        body = {"id": job, "channel": channel, "keys": list(keys)}
        if key_delay_ms is not None:
            body["keyDelayMs"] = key_delay_ms
        self.write("send", body)

    def write(self, kind, body):
        self.write_bytes(json.dumps({kind: body}, separators=(",", ":")).encode() + b"\n")

    def write_bytes(self, data):
        self._socket.settimeout(SILENCE_MAX_S)
        try:
            self._socket.sendall(data)
        except OSError as e:
            raise Error(f"control connection: {e}") from e

    def next(self, timeout):
        """The board's next line as (kind, body), or `None` if none comes within `timeout` seconds."""
        deadline = time.monotonic() + timeout
        while True:
            line, end, rest = self._buffer.partition(b"\n")
            if end:
                self._buffer = rest
                ((kind, body),) = json.loads(line).items()
                if kind != "pong":
                    return kind, body
                continue
            now = time.monotonic()
            if now - self._heard > SILENCE_MAX_S:
                raise Error("control connection: the board went silent")
            if now - self._pinged >= PING_PERIOD_S:
                self._pinged = now
                self.write("ping", {})
            # Past the deadline, still read what has already arrived.
            self._socket.settimeout(max(min(deadline, self._pinged + PING_PERIOD_S) - now, 0))
            try:
                received = self._socket.recv(4096)
            except (TimeoutError, BlockingIOError):
                if time.monotonic() >= deadline:
                    return None
                continue
            except OSError as e:
                raise Error(f"control connection: {e}") from e
            if not received:
                raise Error("control connection: closed by the board")
            self._heard = time.monotonic()
            self._buffer += received

    def wait(self, jobs, timeout):
        """How each of `jobs` ended, as {id: (kind, body)}; those that have not are left out."""
        jobs, ended = set(jobs), {}
        deadline = time.monotonic() + timeout
        while len(ended) < len(jobs) and (line := self.next(max(deadline - time.monotonic(), 0))):
            kind, body = line
            if kind in ENDINGS and body["id"] in jobs:
                ended[body["id"]] = line
        return ended
