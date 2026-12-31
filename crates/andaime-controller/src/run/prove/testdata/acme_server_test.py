"""Tests of the ready certificate authority. The machine lays both into one folder; they need the program `openssl`."""

import base64
import hashlib
import http.server
import json
import socket
import ssl
import subprocess
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path

import acme_server

b64 = lambda raw: base64.urlsafe_b64encode(raw).rstrip(b"=").decode()


def openssl(*words, given=None):
    return subprocess.run(["openssl", *map(str, words)], input=given, capture_output=True, check=True).stdout


class Client:
    """The least that a client of the protocol does."""

    def __init__(self, at, folder):
        self.at, self.key, self.kid = at, folder / "account.key", None
        if not self.key.exists():
            openssl("genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out", self.key)
        n = bytes.fromhex(openssl("rsa", "-in", self.key, "-noout", "-modulus").decode().strip().split("=")[1])
        self.jwk = {"e": "AQAB", "kty": "RSA", "n": b64(n)}
        self.mark = b64(hashlib.sha256(json.dumps(self.jwk, separators=(",", ":")).encode()).digest())
        self.desks = json.load(self.open(urllib.request.Request(at + "/directory")))

    def open(self, request):
        return urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request, timeout=10)

    def nonce(self):
        return self.open(urllib.request.Request(self.desks["newNonce"], method="HEAD")).headers["Replay-Nonce"]

    def ask(self, url, body=None, **other):
        head = {"alg": "RS256", "nonce": other.get("nonce") or self.nonce(), "url": other.get("signed_for", url)}
        head.update({"kid": self.kid} if self.kid else {"jwk": self.jwk})
        signed = f"{b64(json.dumps(head).encode())}.{'' if body is None else b64(json.dumps(body).encode())}"
        sig = openssl("dgst", "-sha256", "-sign", self.key, given=(signed + other.get("spoilt", "")).encode())
        said = dict(zip(("protected", "payload"), signed.split(".")), signature=b64(sig))
        return self.open(urllib.request.Request(url, json.dumps(said).encode(), {"Content-Type": "application/jose+json"}))

    def sign_up(self):
        self.kid = self.ask(self.desks["newAccount"], {"termsOfServiceAgreed": True}).headers["Location"]

    def order(self, *names):
        answer = self.ask(self.desks["newOrder"], {"identifiers": [{"type": "dns", "value": n} for n in names]})
        return answer.headers["Location"], json.load(answer)

    def prove(self, order, kind, put):
        for url in order["authorizations"]:
            proof = json.load(self.ask(url))
            way = next(w for w in proof["challenges"] if w["type"] == kind)
            put(proof["identifier"]["value"], way["token"], f"{way['token']}.{self.mark}")
            self.ask(way["url"], {})
            for _ in range(100):
                proof = json.load(self.ask(url))
                if proof["status"] != "pending":
                    break
                time.sleep(0.05)
            yield proof


class Authority(unittest.TestCase):
    def setUp(self):
        self.dir = Path(self.enterContext(tempfile.TemporaryDirectory(ignore_cleanup_errors=True)))
        self.tokens, self.asked, self.records = {}, [], {}
        test = self

        class Site(http.server.BaseHTTPRequestHandler):
            def log_message(self, *words):
                pass

            def do_GET(self):
                test.asked.append(self.headers["Host"])
                found = test.tokens.get(self.path)
                self.send_response(200 if found else 404)
                self.end_headers()
                self.wfile.write((found or "no such page").encode())

        self.site = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Site)
        threading.Thread(target=self.site.serve_forever, daemon=True).start()
        self.addCleanup(self.site.server_close)
        self.addCleanup(self.site.shutdown)
        self.names = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.names.bind(("127.0.0.1", 0))
        threading.Thread(target=self.name_server, daemon=True).start()
        self.addCleanup(self.names.close)
        self.ca = self.begin()

    def begin(self, **other):
        how = {"lifetime": 120, "reach": self.site.server_address[:2], "dns": self.names.getsockname(), **other}
        ca = acme_server.serve(0, self.dir / "ca", **how)
        self.addCleanup(ca.server.server_close)
        self.addCleanup(ca.server.shutdown)
        return ca

    def name_server(self):
        while True:
            try:
                raw, who = self.names.recvfrom(4096)
            except OSError:
                return
            at, name = 12, []
            while raw[at]:
                name.append(raw[at + 1 : at + 1 + raw[at]].decode())
                at += raw[at] + 1
            texts = self.records.get(".".join(name), [])
            answers = b"".join(b"\xc0\x0c\0\x10\0\x01\0\0\0\x05" + (len(t) + 1).to_bytes(2, "big") + bytes([len(t)]) + t.encode() for t in texts)
            head = raw[:2] + b"\x81\x80\0\x01" + len(texts).to_bytes(2, "big") + b"\0\0\0\0"
            self.names.sendto(head + raw[12 : at + 5] + answers, who)

    def client(self, ca=None):
        client = Client(f"http://127.0.0.1:{(ca or self.ca).port}", self.dir)
        client.sign_up()
        return client

    def csr(self, *names):
        key, csr = self.dir / "site.key", self.dir / "site.csr"
        more = ["-addext", "subjectAltName=" + ",".join("DNS:" + n for n in names)] if len(names) > 1 or "*" in names[0] else []
        openssl("req", "-newkey", "rsa:2048", "-nodes", "-keyout", key, "-out", csr, "-outform", "DER", "-subj", "/CN=" + names[0], *more)
        return {"csr": b64(csr.read_bytes())}

    def on_the_site(self, name, token, key):
        self.tokens["/.well-known/acme-challenge/" + token] = key

    def in_the_dns(self, name, token, key):
        self.records.setdefault("_acme-challenge." + name, []).append(b64(hashlib.sha256(key.encode()).digest()))

    def certificate(self, client, kind, put, *names):
        where, order = client.order(*names)
        self.assertEqual([p["status"] for p in client.prove(order, kind, put)], ["valid"] * len(names))
        self.assertEqual(json.load(client.ask(where))["status"], "ready")
        order = json.load(client.ask(order["finalize"], self.csr(*names)))
        self.assertEqual(order["status"], "valid")
        chain = self.dir / "chain.pem"
        chain.write_bytes(client.ask(order["certificate"]).read())
        return chain

    def refused(self, kind, call, *words, **named):
        with self.assertRaises(urllib.error.HTTPError) as no:
            call(*words, **named)
        told = json.load(no.exception)
        self.assertEqual(told["type"], "urn:ietf:params:acme:error:" + kind, told)
        self.assertTrue(no.exception.headers["Replay-Nonce"])
        return told["detail"]

    def test_who_has_the_name_gets_a_certificate_that_a_browser_takes(self):
        chain = self.certificate(self.client(), "http-01", self.on_the_site, "shop.test")
        self.assertEqual(self.asked, ["shop.test"])
        server = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        server.load_cert_chain(chain, self.dir / "site.key")
        listener = socket.create_server(("127.0.0.1", 0))
        self.addCleanup(listener.close)

        def answer():
            with listener.accept()[0] as link, server.wrap_socket(link, server_side=True) as safe:
                safe.recv(1)

        threading.Thread(target=answer, daemon=True).start()
        browser = ssl.create_default_context(cafile=self.ca.root)
        browser.verify_flags |= getattr(ssl, "VERIFY_X509_STRICT", 0)
        with socket.create_connection(listener.getsockname()) as link, browser.wrap_socket(link, server_hostname="shop.test") as safe:
            seen = safe.getpeercert()
            safe.send(b"1")
        self.assertEqual(seen["subjectAltName"], (("DNS", "shop.test"),))
        self.assertAlmostEqual(ssl.cert_time_to_seconds(seen["notAfter"]) - time.time(), 120, delta=10)
        self.assertEqual([(c["names"], c["revoked"]) for c in self.ca.issued()], [(["shop.test"], False)])

    def test_a_site_that_leaves_out_the_one_between_is_not_trusted(self):
        chain = self.certificate(self.client(), "http-01", self.on_the_site, "shop.test").read_text()
        self.assertEqual(chain.count("BEGIN CERTIFICATE"), 2)
        end = "-----END CERTIFICATE-----\n"
        (self.dir / "leaf.pem").write_text(chain.split(end)[0] + end)
        (self.dir / "between.pem").write_text(chain.split(end)[1] + end)
        with self.assertRaises(subprocess.CalledProcessError):
            openssl("verify", "-CAfile", self.ca.root, self.dir / "leaf.pem")
        openssl("verify", "-x509_strict", "-CAfile", self.ca.root, "-untrusted", self.dir / "between.pem", self.dir / "leaf.pem")

    def test_all_names_below_one_are_proven_by_a_dns_record_alone(self):
        client = self.client()
        chain = self.certificate(client, "dns-01", self.in_the_dns, "*.shop.test", "shop.test")
        self.assertIn(b"DNS:*.shop.test, DNS:shop.test", openssl("x509", "-in", chain, "-noout", "-text"))
        kinds = [w["type"] for w in json.load(client.ask(client.order("*.b.test")[1]["authorizations"][0]))["challenges"]]
        self.assertEqual(kinds, ["dns-01"])

    def test_who_does_not_have_the_name_gets_nothing_and_hears_why(self):
        client = self.client()
        for kind, put, why in [
            ("http-01", lambda *_: None, "answered 404: 'no such page'"),
            ("http-01", lambda name, token, key: self.on_the_site(name, token, token), "and not the token with the mark"),
            ("dns-01", lambda *_: None, "TXT _acme-challenge.shop.test is not there"),
        ]:
            where, order = client.order("shop.test")
            proof = next(client.prove(order, kind, put))
            said = next(w for w in proof["challenges"] if w["type"] == kind)
            self.assertEqual((proof["status"], said["status"], json.load(client.ask(where))["status"]), ("invalid",) * 3)
            self.assertIn(why, said["error"]["detail"])
            self.assertIn("the order is invalid", self.refused("orderNotReady", client.ask, order["finalize"], self.csr("shop.test")))

    def test_a_request_that_is_not_as_it_has_to_be_is_refused_as_the_real_one_does(self):
        client = self.client()
        orders, shop = client.desks["newOrder"], {"identifiers": [{"type": "dns", "value": "shop.test"}]}
        used = client.nonce()
        client.ask(orders, shop, nonce=used)
        self.refused("badNonce", client.ask, orders, shop, nonce=used)
        self.refused("malformed", client.ask, orders, shop, spoilt="x")
        self.refused("unauthorized", client.ask, orders, shop, signed_for=client.desks["newAccount"])
        self.refused("rejectedIdentifier", client.order, "127.0.0.1")
        self.refused("malformed", client.ask, orders, {**shop, "notAfter": "2030-01-01T00:00:00Z"})
        self.refused("malformed", client.open, urllib.request.Request(f"{client.at}/issue", b"{}"))
        where, order = client.order("shop.test")
        list(client.prove(order, "http-01", self.on_the_site))
        self.assertIn("other.test", self.refused("badCSR", client.ask, order["finalize"], self.csr("other.test")))
        client.kid = client.kid[:-3] + "xyz"
        self.refused("accountDoesNotExist", client.ask, where)

    def test_a_restart_forgets_nothing(self):
        client = self.client()
        chain = self.certificate(client, "http-01", self.on_the_site, "shop.test")
        root = Path(self.ca.root).read_text()
        again = self.begin(lifetime=60)
        self.assertEqual((Path(again.root).read_text(), len(again.issued())), (root, 1))
        after = self.client(again)
        self.assertEqual(after.kid.rsplit("/", 1)[1], client.kid.rsplit("/", 1)[1])
        leaf = base64.b64decode("".join(chain.read_text().split("-----")[2].split()))
        self.assertEqual(after.ask(after.desks["revokeCert"], {"certificate": b64(leaf)}).status, 200)
        self.assertTrue(again.issued()[0]["revoked"])


if __name__ == "__main__":
    unittest.main()
