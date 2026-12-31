"""Notes what a stand-in is asked and what it answers, while a test runs.

Python reads this file before the stand-in itself: the machine starts each stand-in with this folder in `PYTHONPATH` and
a file of its own in `HEARD`. Every request that `http.server` answers becomes a line of JSON there, and `robot.py` tells
the last ones when a step does not work. The product is started without it.
"""

import json
import os
import threading
import time

BYTES = 20_000  # so much of each side of a talk is kept
MOST = 200  # so many talks are in one file, and as many in the one before it
HELD = 65_536  # so much of the end of an answer waits until the talk is noted


class _Kept:
    """One side of a talk, with the start of what went through it and the end of an answer held back."""

    def __init__(self, stream):
        self._stream, self.kept, self._held, self._answering = stream, b"", bytearray(), False

    def _keep(self, piece):
        room = BYTES - len(self.kept)
        if piece and room > 0:
            self.kept += bytes(piece[:room])
        return piece

    def _send(self):
        """Writes what was held back to the real stream, once the talk is noted."""
        held, self._held = bytes(self._held), bytearray()
        if held:
            self._stream.write(held)
        self._stream.flush()

    def read(self, *size):
        return self._keep(self._stream.read(*size))

    def read1(self, *size):
        return self._keep(self._stream.read1(*size))

    def readline(self, *size):
        return self._keep(self._stream.readline(*size))

    def write(self, piece):
        raw = piece if isinstance(piece, bytes) else bytes(piece)
        self._keep(raw)
        # The end of an answer stays held; what comes before it goes out as it is written, so long answers stream.
        if len(raw) >= HELD:
            cut = len(raw) - HELD
            sent, self._held = bytes(self._held), bytearray(raw[cut:])
            if sent:
                self._stream.write(sent)
            if cut:
                self._stream.write(memoryview(raw)[:cut])
            self._stream.flush()
        else:
            room = HELD - len(self._held)
            if len(raw) > room:
                cut = len(raw) - room
                self._stream.write(bytes(self._held[:cut]))
                del self._held[:cut]
                self._stream.flush()
            self._held += raw
        return len(raw)

    def writelines(self, lines):
        for line in lines:
            self.write(line)

    def flush(self):
        if self._answering:  # a handler that flushes while it runs sends its answer out at once
            self._send()
        else:  # `http.server` flushes when the handler is done; what is held goes out after the talk is noted
            self._stream.flush()

    def close(self):
        try:
            self._send()
        finally:
            self._stream.close()

    def __iter__(self):
        return iter(self.readline, b"")

    def __getattr__(self, name):
        return getattr(self._stream, name)


def _talk(line, heard, said):
    """A request with the first `line`, all that was `heard` and all that was `said`, in short."""
    method, path = (line.split() + ["", ""])[:2]
    head, _, body = said.partition(b"\r\n\r\n")
    while head.startswith(b"HTTP/") and head.split()[1:2] == [b"100"]:
        head, _, body = body.partition(b"\r\n\r\n")
    status = head.split()[1:2] if head.startswith(b"HTTP/") else []
    kinds = [h.split(b":", 1)[1] for h in head.split(b"\r\n") if h.lower().startswith(b"content-type:")]
    text = lambda raw: raw.decode("utf-8", "replace").strip()
    return {
        "at": time.time(),
        "method": method,
        "path": path,
        "sent": text(heard.partition(b"\r\n\r\n")[2]),
        "status": text(status[0]) if status else "no answer",
        "kind": text(kinds[0]) if kinds else "",
        "back": text(body),
    }


def _listen(into):
    from http.server import BaseHTTPRequestHandler as Handler

    set_up, answer, expected = Handler.setup, Handler.handle_one_request, Handler.handle_expect_100
    one, noted = threading.Lock(), [0]

    def during(method, wfile):
        def called(*args, **kw):
            was, wfile._answering = wfile._answering, True
            try:
                return method(*args, **kw)
            finally:
                wfile._answering = was

        return called

    def setup(self):
        set_up(self)
        self.rfile, self.wfile = _Kept(self.rfile), _Kept(self.wfile)
        for name in dir(type(self)):
            method = getattr(self, name) if name.startswith("do_") else None
            if callable(method):
                setattr(self, name, during(method, self.wfile))

    def handle_one_request(self):
        if not isinstance(self.rfile, _Kept) or not isinstance(self.wfile, _Kept):
            return answer(self)
        self.command, self.rfile.kept, self.wfile.kept = None, b"", b""
        try:
            return answer(self)
        finally:
            try:
                if self.command:
                    note(_talk(self.requestline, self.rfile.kept, self.wfile.kept))
            except Exception:  # it only helps: the stand-in goes on without it
                pass
            finally:
                self.wfile._send()

    def handle_expect_100(self):
        try:
            return expected(self)
        finally:
            if isinstance(self.wfile, _Kept):
                self.wfile._send()

    def note(talk):
        with one:
            if noted[0] == MOST:
                os.replace(into, into + ".old")
                noted[0] = 0
            with open(into, "a", encoding="utf-8") as file:
                file.write(json.dumps(talk) + "\n")
            noted[0] += 1

    Handler.setup, Handler.handle_one_request, Handler.handle_expect_100 = setup, handle_one_request, handle_expect_100


if os.environ.get("HEARD"):
    _listen(os.environ["HEARD"])
