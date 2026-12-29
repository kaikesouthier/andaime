"""How the robot customer sends a file with a form."""

import os
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

seen = []
FORM = """<form method="post" action="/taken" enctype="{enctype}"><input type="hidden" name="csrf_token" value="c7">
  <label>Backup archive <input type="file" name="archive"></label><label>Logo <input type="file" name="logo"></label>
  <label>Remarks <input name="remarks"></label><button>Upload</button></form>"""
DROP = '<input type="hidden" name="to" value="docs"><label>File <input type="file" name="f"></label><button>Drop</button>'


class Desk(BaseHTTPRequestHandler):
    """Shows the form, and refuses what it is sent."""

    enctype = ""

    def log_message(self, *_):
        pass

    def reply(self, status, body):
        self.send_response(status)
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        self.wfile.write(body.encode())

    def do_GET(self):
        self.reply(200, DROP if self.path == "/drop" else FORM.replace("{enctype}", Desk.enctype))

    def do_POST(self):
        seen.append((self.path, self.headers["Content-Type"], self.rfile.read(int(self.headers["Content-Length"]))))
        self.reply(422, "Too little")


server = ThreadingHTTPServer(("127.0.0.1", 0), Desk)
os.environ.update(SITE_URL=f"http://127.0.0.1:{server.server_port}", SEED="s1")
threading.Thread(target=server.serve_forever, daemon=True).start()

import robot  # noqa: E402  (it reads where the product is when it is imported)
from robot import Browser, Stuck, Unfit, Wrong  # noqa: E402


class UploadTest(unittest.TestCase):
    def setUp(self):
        self.me = Browser()
        seen.clear()
        Desk.enctype = "multipart/form-data"

    def send(self, values, path="/", **more):
        return self.me.send(self.me.open(path), values, **more)

    def test_a_file_goes_with_all_that_is_in_the_form(self):
        self.send({"archive": ('a "b".tar.gz', b"\x1f\x8b\r\n\xff"), "remarks": "é"}, refused=True)
        path, kind, body = seen[-1]
        first, token, archive, remarks, last = body.split(b"--" + kind.partition("boundary=")[2].encode())
        self.assertEqual((path, first, last), ("/taken", b"", b"--\r\n"), "no logo was chosen")
        self.assertEqual(token, b'\r\nContent-Disposition: form-data; name="csrf_token"\r\n\r\nc7\r\n')
        head, _, content = archive.partition(b"\r\n\r\n")
        self.assertEqual(content, b"\x1f\x8b\r\n\xff\r\n", "byte for byte")
        self.assertIn(b'name="archive"; filename="a %22b%22.tar.gz"\r\nContent-Type: application/', head)
        self.assertEqual(remarks.partition(b"\r\n\r\n")[2], "é\r\n".encode())

    def test_a_file_can_be_one_that_is_there(self):
        with tempfile.TemporaryDirectory() as place:
            path = os.path.join(place, "logo.png")
            with open(path, "wb") as file:
                file.write(b"picture")
            self.send({"logo": path}, refused=True)
        self.assertIn(b'filename="logo.png"\r\nContent-Type: image/png\r\n\r\npicture\r\n', seen[-1][2])
        with self.assertRaisesRegex(Unfit, r"'Logo' takes a file: give \(name, content\)"):
            self.send({"logo": "no such file"})

    def test_who_reads_what_was_sent_sees_the_name_and_no_token(self):
        with self.assertRaisesRegex(Wrong, "'Backup archive': 'a.tar'"):
            self.send({"archive": ("a.tar", b"\x00" * 9), "remarks": "old"})
        told = robot._talks[-1].told()
        self.assertIn("POST /taken with csrf_token=...&archive=a.tar (9 bytes)&remarks=old -> 422", told)

    def test_a_form_that_would_lose_the_file_is_told(self):
        Desk.enctype = ""
        with self.assertRaisesRegex(Stuck, 'sends only the name of the file.* enctype="multipart/form-data"'):
            self.send({"archive": ("a.tar", b"x")})
        with self.assertRaisesRegex(Stuck, "does nothing until a script runs"):
            self.send({"file": ("a.txt", "x")}, "/drop")
        self.send({"file": ("a.txt", "words")}, "/drop", api="/api/files", refused=True)
        path, kind, body = seen[-1]
        self.assertEqual((path, kind.partition(";")[0]), ("/api/files", "multipart/form-data"))
        self.assertIn(b'filename="a.txt"\r\nContent-Type: text/plain\r\n\r\nwords\r\n', body)


if __name__ == "__main__":
    unittest.main()
