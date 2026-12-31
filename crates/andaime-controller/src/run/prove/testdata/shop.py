"""A shop for the tests of the movable clock. It takes a thing back within 14 days, and says how old its files are."""

import http.server
import os
import sqlite3
import time

STARTED = time.time()
DATA = os.path.join(os.environ["RUN"], "shop.db")
DAY = 86400


class Shop(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        with sqlite3.connect(DATA) as data:
            data.execute("create table if not exists sold (at real)")
            if self.path == "/buy":
                data.execute("insert into sold values (?)", (time.time(),))
                open(DATA + ".old", "w").close()
            elif self.path == "/new":
                open(DATA + ".new", "w").close()
            sold = data.execute("select at from sold").fetchone()
        old = [name for name in (".old", ".new") if os.path.exists(DATA + name)]
        ages = " ".join(f"{name}={(time.time() - os.stat(DATA + name).st_mtime) / DAY:.1f}" for name in old)
        back = sold and time.time() - sold[0] < 14 * DAY
        self.send_response(200)
        self.end_headers()
        up = (time.time() - STARTED) / DAY
        self.wfile.write(f"{'takes it back' if back else 'too late'} up={up:.1f} {ages}".encode())

    def log_message(self, *args):
        pass


http.server.HTTPServer(("127.0.0.1", int(os.environ["PORT"])), Shop).serve_forever()
