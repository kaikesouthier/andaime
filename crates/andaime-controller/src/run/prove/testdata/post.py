"""A stand-in for the post office. It takes letters with the right key, and tells the test which."""

import json
import os
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

letters = []


class Post(BaseHTTPRequestHandler):
    def log_message(self, *_):
        print("post office:", self.command, self.path, flush=True)

    def answer(self, status, data):
        self.send_response(status)
        self.end_headers()
        self.wfile.write(json.dumps(data).encode())

    def do_GET(self):
        self.answer(200, letters)

    def do_POST(self):
        letter = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.headers.get("Authorization") != "Bearer " + os.environ["POST_KEY"]:
            self.answer(401, "who are you?")
            return
        letters.append(letter)
        self.answer(201, "sent")


ThreadingHTTPServer(("127.0.0.1", urllib.parse.urlsplit(os.environ["POST_URL"]).port), Post).serve_forever()
