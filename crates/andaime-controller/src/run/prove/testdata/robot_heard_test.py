"""Tests of what the robot tells of stand-ins, run on `robot.py`: the machine lays both into one folder with `sitecustomize.py`."""

import http.client
import json
import os
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent

SHOP = """
    import json, sys
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    PACK = {**{f"field_{n}": n for n in range(16)}, "java_version": 17, "api_token": "t0k3n",
            "dependencies": [{"id": "loader", "categories": ["loader"]}] * 3}

    class Shop(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        def log_message(self, *args): pass
        def do_GET(self):
            if self.path == "/breaks": raise RuntimeError("no")
            raw = json.dumps(PACK if "pack" in self.path else {"ok": self.path}).encode()
            self.send_response(200 if self.path != "/gone" else 404)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
        def do_POST(self):
            self.rfile.read(int(self.headers["Content-Length"]))
            self.do_GET()

    server = ThreadingHTTPServer(("127.0.0.1", 0), Shop)
    print(server.server_port, flush=True)
    server.serve_forever()
"""

# The product, as far as the robot is concerned, is whoever asks from another process.
TEST = """
    import os, subprocess, sys
    import robot
    shop = sys.argv[1]
    def product(*ways):
        code = "import sys, urllib.request as u\\nfor way in sys.argv[1:]:\\n try: u.urlopen(way, b'{\\"who\\": \\"ann\\"}' if 'order' in way else None).read()\\n except Exception: pass"
        subprocess.run([sys.executable, "-c", code, *(shop + way for way in ways)], check=True)
    def one():
        product("/first-step")
    def two():
        robot.ask("GET", shop + "/_test/sold")
        robot.ask("GET", shop + "/stock")
        product(*sys.argv[2:])
        raise robot.Wrong("nothing was bought by " + robot.fresh("ann"))
    def three():
        product(*sys.argv[3:])
    robot.run(*((one, three) if sys.argv[2:3] == ["works"] else (one, two)))
"""


class Heard(unittest.TestCase):
    def setUp(self):
        self.dir = Path(self.enterContext(tempfile.TemporaryDirectory(ignore_cleanup_errors=True)))
        for folder in ("files/.heard", "heard"):
            (self.dir / folder).mkdir(parents=True)
        (self.dir / "files/.heard/sitecustomize.py").write_bytes((HERE / "sitecustomize.py").read_bytes())
        (self.dir / "shop.py").write_text(textwrap.dedent(SHOP))
        (self.dir / "a.py").write_text(textwrap.dedent(TEST))
        env = {**os.environ, "PYTHONPATH": str(self.dir / "files/.heard"), "HEARD": str(self.dir / "heard/shop")}
        self.shop = subprocess.Popen(
            [sys.executable, "shop.py"], cwd=self.dir, env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True
        )
        self.addCleanup(self.shop.wait)
        self.addCleanup(self.shop.kill)
        self.at = f"http://127.0.0.1:{int(self.shop.stdout.readline())}"
        self.addCleanup(self.shop.stdout.close)

    def tells(self, *ways):
        env = {**os.environ, "PYTHONPATH": str(HERE), "PROOF": str(self.dir / "files"), "SITE_URL": "http://127.0.0.1:9", "SEED": "s"}
        ran = subprocess.run([sys.executable, "a.py", self.at, *ways], cwd=self.dir, env=env, capture_output=True, text=True, timeout=60)
        self.assertIn("STEP 1 ok\n", ran.stdout, ran.stderr)
        self.assertRegex(ran.stdout, r"STEP 2 ok\n" if ways[:1] == ("works",) else r"STEP 2 wrong nothing was bought by <ann>\n$")
        return [line[6:] for line in ran.stdout.splitlines() if line.startswith("HEARD ")]

    def test_what_the_product_asked_in_this_step_is_told_with_its_answer(self):
        told = self.tells("/pack/a", "/stock", "/order", "/gone", "/breaks", "/_test/reset", "/pack/a")
        self.assertEqual([line.split(" ")[1:3] for line in told], [["GET", "/stock"], ["POST", "/order"], ["GET", "/gone"], ["GET", "/breaks"], ["GET", "/pack/a"]])
        self.assertEqual(told[1], 'shop: POST /order with {"who": "ann"} -> 200: {"ok": "/order"}')
        self.assertTrue(told[2].endswith('-> 404: {"ok": "/gone"}') and told[3].endswith("-> no answer"), told)
        self.assertIn('"java_version": 17', told[4])
        self.assertIn('{"id": "loader", "categories": ["loader"]}, "and 1 more"]', told[4])
        self.assertNotIn("t0k3n", told[4])

    def test_that_it_asked_nobody_is_told_too(self):
        self.assertEqual(self.tells(), ["nothing: during this step the product asked none of shop"])

    def test_where_all_works_it_is_told_what_each_stand_in_was_asked_in_the_whole_test(self):
        self.assertEqual(self.tells("works", "/gone"), ['shop: GET /first-step -> 200: {"ok": "/first-step"}', 'shop: GET /gone -> 404: {"ok": "/gone"}'])
        (self.dir / "heard/bank").write_text(json.dumps({"at": 1, "method": "GET", "path": "/healthz"}) + "\n")
        told = self.tells("works", *(f"/x{n}" for n in range(9)))
        self.assertEqual([line.split(" ")[:3] for line in told[:2]], [["bank:", "nothing"], ["shop:", "GET", "/x4"]])
        self.assertEqual(len(told), 6)

    def test_many_talks_share_the_room(self):
        told = self.tells(*(f"/pack/{n}" for n in range(20)), *(f"/x{n}" for n in range(6)))
        self.assertEqual(len(told), 12)
        self.assertEqual(told[-1], 'shop: GET /x5 -> 200: {"ok": "/x5"}')
        self.assertTrue(sum(map(len, told)) < 4700 and all(len(line) > 250 for line in told[:6]), told)

    def test_a_stand_in_that_is_asked_all_the_time_fills_no_disk(self):
        host, port = self.at.removeprefix("http://").rsplit(":", 1)
        link = http.client.HTTPConnection(host, int(port), timeout=30)
        self.addCleanup(link.close)
        begun = time.monotonic()
        for n in range(450):
            link.request("GET", f"/x{n}")
            answer = link.getresponse()
            self.assertEqual(answer.status, 200)
            answer.read()
        self.assertLess(time.monotonic() - begun, 30)
        link.close()
        files = [self.dir / "heard/shop.old", self.dir / "heard/shop"]
        def kept():
            return [f.read_text().split("\n")[:-1] if f.exists() else [] for f in files]
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            lines = kept()
            if [len(one) for one in lines] == [200, 50] and json.loads(lines[1][-1])["path"] == "/x449":
                break
            time.sleep(0.01)
        lines = kept()
        self.assertEqual([len(one) for one in lines], [200, 50])
        self.assertEqual(json.loads(lines[1][-1])["path"], "/x449")


if __name__ == "__main__":
    unittest.main()
