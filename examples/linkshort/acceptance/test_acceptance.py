"""The done-test: the service as README.md describes it, started as a real process."""

import http.client
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Service:
    def __init__(self, db):
        self.port = free_port()
        self.proc = subprocess.Popen(
            [sys.executable, "-m", "linkshort", "--port", str(self.port), "--db", db],
            cwd=ROOT,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.monotonic() + 15
        while True:
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=1).close()
                return
            except OSError:
                if self.proc.poll() is not None or time.monotonic() > deadline:
                    self.stop()
                    raise AssertionError("the service did not start")
                time.sleep(0.1)

    def request(self, method, path, body=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        headers = {}
        data = None
        if body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        conn.request(method, path, body=data, headers=headers)
        resp = conn.getresponse()
        raw = resp.read()
        conn.close()
        parsed = json.loads(raw) if raw and resp.getheader("Content-Type", "").startswith("application/json") else None
        return resp.status, parsed, resp.getheader("Location")

    def stop(self):
        self.proc.terminate()
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()


class Acceptance(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.db = os.path.join(self.dir.name, "links.db")
        self.svc = Service(self.db)

    def tearDown(self):
        self.svc.stop()
        self.dir.cleanup()

    def test_shorten_and_follow(self):
        status, link, _ = self.svc.request("POST", "/api/links", {"url": "https://example.com/a?b=1"})
        self.assertEqual(status, 201)
        self.assertEqual(link["url"], "https://example.com/a?b=1")
        self.assertRegex(link["code"], r"^[A-Za-z0-9_-]{7}$")
        self.assertEqual(link["clicks"], 0)
        self.assertIn("T", link["created_at"])
        status, _, location = self.svc.request("GET", "/" + link["code"])
        self.assertEqual((status, location), (302, "https://example.com/a?b=1"))
        status, again, _ = self.svc.request("GET", "/api/links/" + link["code"])
        self.assertEqual((status, again["clicks"]), (200, 1))

    def test_bad_urls_are_refused(self):
        for url in ["", "example.com", "ftp://example.com/x", "javascript:alert(1)", 42]:
            status, body, _ = self.svc.request("POST", "/api/links", {"url": url})
            self.assertEqual(status, 400, url)
            self.assertIn("error", body)

    def test_aliases(self):
        status, link, _ = self.svc.request("POST", "/api/links", {"url": "https://example.com", "alias": "home"})
        self.assertEqual((status, link["code"]), (201, "home"))
        status, body, _ = self.svc.request("POST", "/api/links", {"url": "https://example.org", "alias": "home"})
        self.assertEqual(status, 409)
        self.assertIn("error", body)
        for alias in ["ab", "x" * 33, "has space", "slash/no"]:
            status, _, _ = self.svc.request("POST", "/api/links", {"url": "https://example.com", "alias": alias})
            self.assertEqual(status, 400, alias)

    def test_unknown_codes(self):
        self.assertEqual(self.svc.request("GET", "/nope123")[0], 404)
        self.assertEqual(self.svc.request("GET", "/api/links/nope123")[0], 404)
        self.assertEqual(self.svc.request("DELETE", "/api/links/nope123")[0], 404)

    def test_list_and_delete(self):
        codes = []
        for i in range(3):
            _, link, _ = self.svc.request("POST", "/api/links", {"url": f"https://example.com/{i}"})
            codes.append(link["code"])
            time.sleep(0.01)
        status, links, _ = self.svc.request("GET", "/api/links")
        self.assertEqual(status, 200)
        self.assertEqual([l["code"] for l in links], list(reversed(codes)))
        self.assertEqual(self.svc.request("DELETE", "/api/links/" + codes[0])[0], 204)
        self.assertEqual(self.svc.request("GET", "/" + codes[0])[0], 404)
        self.assertEqual(len(self.svc.request("GET", "/api/links")[1]), 2)

    def test_links_survive_a_restart(self):
        _, link, _ = self.svc.request("POST", "/api/links", {"url": "https://example.com/keep"})
        self.svc.request("GET", "/" + link["code"])
        self.svc.stop()
        self.svc = Service(self.db)
        status, again, _ = self.svc.request("GET", "/api/links/" + link["code"])
        self.assertEqual((status, again["url"], again["clicks"]), (200, "https://example.com/keep", 1))


if __name__ == "__main__":
    unittest.main()
