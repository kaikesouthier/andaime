"""A board on which people leave notes: honest, or wrong in the way FAULT says.

It tells the post office about each note, and keeps the notes in $RUN over a restart.
"""

import html
import json
import os
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

FAULT = os.environ.get("FAULT", "")
FILE = os.path.join(os.environ["RUN"], "notes.json")
notes = []
if os.path.exists(FILE) and FAULT != "forgets":
    with open(FILE, encoding="utf-8") as file:
        notes = json.load(file)


class Board(BaseHTTPRequestHandler):
    def log_message(self, *_):
        print(self.command, self.path, flush=True)

    def page(self, body, status=200):
        data = f"<!doctype html><title>Board</title><main>{body}</main>".encode()
        self.send_response(status)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/":
            self.page("The board." if FAULT == "no-way-in" else '<a href="/write">Leave a <b>note</b></a>')
        elif self.path == "/write":
            self.page(
                '<form method="post" action="/notes"><input type="hidden" name="key" value="k1">'
                '<label for="n">Your note</label><input id="n" name="note" required><button>Leave it</button></form>'
            )
        elif self.path == "/notes":
            self.page("<ul>" + "".join(f"<li>{html.escape(n)}</li>" for n in notes) + "</ul>")
        else:
            self.page("Nothing here", 404)

    def do_POST(self):
        form = urllib.parse.parse_qs(self.rfile.read(int(self.headers["Content-Length"])).decode())
        if form.get("key") != ["k1"]:
            self.page("That form is too old", 403)
            return
        notes.append("hello world" if FAULT == "always-the-same" else form["note"][0])
        with open(FILE, "w", encoding="utf-8") as file:
            json.dump(notes, file)
        for _ in range(2 if FAULT == "tells-twice" else 1):
            letter = json.dumps({"text": notes[-1]}).encode()
            head = {"Authorization": "Bearer " + os.environ["POST_KEY"]}
            urllib.request.urlopen(urllib.request.Request(os.environ["POST_URL"] + "/letters", letter, head)).read()
        self.send_response(303)
        self.send_header("Location", "/notes")
        self.end_headers()


ThreadingHTTPServer(("127.0.0.1", urllib.parse.urlsplit(os.environ["SITE_URL"]).port), Board).serve_forever()
