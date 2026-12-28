"""Serves the working directory on a free loopback port, as a static host would, for `look`.

`/about` is `about.html` or `about/index.html`; what is missing answers 404 with the site's own
`404.html`, if it has one. No folder is ever listed. The first argument starts the line that says
the server is up and on which port.
"""

import http.server
import os
import sys
import urllib.parse


class Site(http.server.SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    extensions_map = {
        **http.server.SimpleHTTPRequestHandler.extensions_map,
        "": "application/octet-stream",
        ".avif": "image/avif",
        ".css": "text/css; charset=utf-8",
        ".gif": "image/gif",
        ".html": "text/html; charset=utf-8",
        ".ico": "image/x-icon",
        ".jpeg": "image/jpeg",
        ".jpg": "image/jpeg",
        ".js": "text/javascript; charset=utf-8",
        ".json": "application/json",
        ".map": "application/json",
        ".mjs": "text/javascript; charset=utf-8",
        ".mp4": "video/mp4",
        ".otf": "font/otf",
        ".pdf": "application/pdf",
        ".png": "image/png",
        ".svg": "image/svg+xml",
        ".ttf": "font/ttf",
        ".txt": "text/plain; charset=utf-8",
        ".wasm": "application/wasm",
        ".webm": "video/webm",
        ".webmanifest": "application/manifest+json",
        ".webp": "image/webp",
        ".woff": "font/woff",
        ".woff2": "font/woff2",
        ".xml": "application/xml",
    }

    def translate_path(self, path):
        found = super().translate_path(path)
        bare = found.rstrip("/")
        asked = urllib.parse.urlsplit(path).path
        # A folder wins over a page of the same name only when the address ends in a slash.
        if not os.path.exists(bare) or (os.path.isdir(bare) and not asked.endswith("/")):
            if os.path.isfile(bare + ".html"):
                return bare + ".html"
        return found

    def list_directory(self, path):
        self.send_error(404)

    def send_error(self, code, message=None, explain=None):
        try:
            with open("404.html", "rb") as page:
                body = page.read() if code == 404 else None
        except OSError:
            body = None
        if body is None:
            return super().send_error(code, message, explain)
        self.send_response(404)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def end_headers(self):
        self.send_header("Cache-Control", "no-store")
        super().end_headers()

    def log_message(self, *args):
        pass


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Site)
print(f"\n{sys.argv[1]} up 127.0.0.1 {server.server_port}", flush=True)
server.serve_forever()
