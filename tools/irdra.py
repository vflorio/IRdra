"""Client of the board's HTTP API, for the tools in this folder. Standard library only."""

import http.client
import json
import socket
import time

# The board replies to a send once it is transmitted: longer than any job a tool sends.
REPLY_TIMEOUT_S = 60
# A silent event stream carries a comment every 15 s: after two missed, the board is gone.
EVENTS_SILENCE_MAX_S = 35


class Error(Exception):
    """The board refused a request, or could not be reached."""


class Board:
    def __init__(self, host):
        self.host = host

    def request(self, method, path, body=None):
        """Returns the reply's JSON; raises `Error` unless it is a 200."""
        connection = http.client.HTTPConnection(self.host, timeout=REPLY_TIMEOUT_S)
        try:
            payload = None if body is None else json.dumps(body, separators=(",", ":"))
            connection.request(method, path, payload)
            reply = connection.getresponse()
            answer = json.loads(reply.read())
        except (OSError, http.client.HTTPException, ValueError) as e:
            raise Error(f"{method} {path}: {e}") from e
        finally:
            connection.close()
        if reply.status != 200:
            raise Error(f"{method} {path}: {reply.status} {answer.get('error')}")
        return answer

    def status(self):
        return self.request("GET", "/status")

    def send(self, channel, *keys, key_delay_ms=None):
        """Transmits `keys`, each a dict with `code` or `raw` and maybe `holdMs`."""
        body = {"keys": list(keys)}
        if key_delay_ms is not None:
            body["keyDelayMs"] = key_delay_ms
        return self.request("POST", f"/channels/{channel}/send", body)

    def captures(self):
        return Captures(self.host)


class Captures:
    """The captures of `GET /events`, from the moment it is created. Use it in a `with`."""

    def __init__(self, host):
        name, _, port = host.partition(":")
        self._buffer = b""
        self._heard = time.monotonic()
        try:
            self._socket = socket.create_connection((name, int(port or 80)), timeout=10)
        except OSError as e:
            raise Error(f"GET /events: {e}") from e
        try:
            self._socket.sendall(f"GET /events HTTP/1.1\r\nHost: {host}\r\n\r\n".encode())
            head = self._take_until(b"\r\n\r\n", time.monotonic() + 10)
        except BaseException:
            self._socket.close()
            raise
        status = (head or b"no reply").split(b"\r\n")[0].decode(errors="replace")
        if " 200 " not in status:
            self._socket.close()
            raise Error(f"GET /events: {status}")

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self._socket.close()

    def next(self, timeout):
        """The next capture, or `None` if none comes within `timeout` seconds; with 0, only one that
        has already arrived."""
        deadline = time.monotonic() + timeout
        while (event := self._take_until(b"\n\n", deadline)) is not None:
            # Keep-alive comments have no data.
            for line in event.split(b"\n"):
                if line.startswith(b"data: "):
                    return json.loads(line[len(b"data: ") :])
        return None

    def _take_until(self, end, deadline):
        """The bytes up to `end`, which is dropped; `None` if the deadline passes first."""
        while end not in self._buffer:
            # Past the deadline, still read what has already arrived.
            self._socket.settimeout(max(deadline - time.monotonic(), 0))
            try:
                received = self._socket.recv(4096)
            except (TimeoutError, BlockingIOError):
                if time.monotonic() - self._heard > EVENTS_SILENCE_MAX_S:
                    raise Error("/events: the board went silent") from None
                return None
            except OSError as e:
                raise Error(f"/events: {e}") from e
            if not received:
                raise Error("/events: the board closed the connection")
            self._heard = time.monotonic()
            self._buffer += received
        taken, self._buffer = self._buffer.split(end, 1)
        return taken
