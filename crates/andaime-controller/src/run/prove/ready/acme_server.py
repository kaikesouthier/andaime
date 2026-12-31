"""A certificate authority like Let's Encrypt, for a stand-in. It speaks the real protocol (ACME, RFC 8555), so every
client that works with the real one works with it, and one that does not is refused as there:

    import acme_server
    ca = acme_server.serve(14000, RUN + "/ca", lifetime=120, reach=("127.0.0.1", 8080), dns=("127.0.0.1", 5353))

It comes back at once and serves from threads of its own, at `http://127.0.0.1:14000/directory` and at `/dir`. The
program has to go on running. Its keys, and all it issued, lie in the folder and outlive a restart.

- `ca.root`: the file with the authority's own certificate, for whoever checks what a site shows. A site has to send the
  whole chain it got, as with the real one: its own certificate and the one between.
- `ca.issued()`: what it issued, oldest first, each as {"names", "serial", "at", "until", "revoked"}.

It gives a certificate only to who has the name. At `http-01` it fetches `http://<name>/.well-known/acme-challenge/<token>`:
whatever the name is, it asks `reach`, and `tls` where that sends it on to https. At `dns-01`, the only way for `*.<name>`,
it asks the DNS server `dns` for the TXT record `_acme-challenge.<name>`. Without `reach` or `dns` there is no such way.

A certificate lives `lifetime` seconds, so that a test can watch it being renewed. That is for the authority alone to know:
a product that is told how long it will live knows that it is only being tried.
"""

import base64
import hashlib
import http.client
import json
import os
import random
import secrets
import socket
import ssl
import struct
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit

RSA, SHA256_RSA = "1.2.840.113549.1.1.1", "1.2.840.113549.1.1.11"
CURVES = {"P-256": ("1.2.840.10045.3.1.7", "ES256", "sha256"), "P-384": ("1.3.132.0.34", "ES384", "sha384")}
URN = "urn:ietf:params:acme:error:"


class Refused(Exception):
    """What the authority says no to, in the protocol's own words."""

    def __init__(self, kind, detail, status=400):
        super().__init__(detail)
        self.kind, self.status = kind, status


def serve(port, folder, lifetime=7776000, reach=("127.0.0.1", 80), tls=None, dns=None, host="127.0.0.1"):
    """Serves the authority whose files lie in `folder`, and gives it back."""
    ca = Authority(folder, lifetime, reach, tls, dns)
    server = ThreadingHTTPServer((host, port), type("Desk", (_Desk,), {"ca": ca}))
    server.daemon_threads = True
    ca.server, ca.port = server, server.server_port
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return ca


# ---- keys and certificates -----------------------------------------------------------------------


def _openssl(*words, given=None):
    done = subprocess.run(["openssl", *words], input=given, capture_output=True)
    if done.returncode:
        raise ValueError(done.stderr.decode("utf-8", "replace").strip() or f"openssl {words[0]} failed")
    return done.stdout


def _tagged(tag, *parts):
    body = b"".join(parts)
    size = bytes([len(body)]) if len(body) < 128 else None
    if size is None:
        raw = len(body).to_bytes((len(body).bit_length() + 7) // 8, "big")
        size = bytes([128 + len(raw)]) + raw
    return bytes([tag]) + size + body


def _seq(*parts):
    return _tagged(0x30, *parts)


def _int(number):
    return _tagged(2, number.to_bytes(number.bit_length() // 8 + 1, "big"))


def _bits(raw):
    return _tagged(3, b"\0", raw)


def _oid(dots):
    first, second, *rest = map(int, dots.split("."))
    out = [first * 40 + second]
    for number in rest:
        groups = [number & 127]
        while number := number >> 7:
            groups.append(128 | number & 127)
        out += reversed(groups)
    return _tagged(6, bytes(out))


def _when(at):
    return _tagged(0x18, time.strftime("%Y%m%d%H%M%SZ", time.gmtime(at)).encode()) if at >= 2524608000 else _tagged(
        0x17, time.strftime("%y%m%d%H%M%SZ", time.gmtime(at)).encode()
    )


def _named(text):
    return _seq(_tagged(0x31, _seq(_oid("2.5.4.3"), _tagged(12, text.encode())))) if text else _seq()


def _pem(der):
    text = base64.b64encode(der).decode()
    return "-----BEGIN CERTIFICATE-----\n" + "\n".join(text[n : n + 64] for n in range(0, len(text), 64)) + "\n-----END CERTIFICATE-----\n"


def _certificate(key, issuer, subject, public, serial, begins, ends, names=()):
    """A certificate for the `public` key, signed with the file `key` of the `issuer`: (name, key's mark). Without `names`
    it is for an authority."""
    info = base64.b64decode("".join(public.split("-----")[2].split()))
    mark = hashlib.sha256(info).digest()[:20]
    use = b"\x05\xa0" if names else b"\x01\x06"  # a site signs and agrees on keys; an authority signs certificates
    extra = lambda oid, value, critical=False: _seq(_oid(oid), _tagged(1, b"\xff") if critical else b"", _tagged(4, value))
    more = [
        extra("2.5.29.19", _seq() if names else _seq(_tagged(1, b"\xff")), True),
        extra("2.5.29.15", _tagged(3, use), True),
        extra("2.5.29.14", _tagged(4, mark)),
        extra("2.5.29.35", _seq(_tagged(0x80, issuer[1] or mark))),
    ]
    if names:
        more.append(extra("2.5.29.37", _seq(_oid("1.3.6.1.5.5.7.3.1"))))
        more.append(extra("2.5.29.17", _seq(*(_tagged(0x82, name.encode()) for name in names)), not subject))
    how = _seq(_oid(SHA256_RSA), _tagged(5))
    body = _seq(
        _tagged(0xA0, _int(2)), _int(serial), how, _named(issuer[0]), _seq(_when(begins), _when(ends)), _named(subject),
        info, _tagged(0xA3, _seq(*more)),
    )
    return _pem(_seq(body, how, _bits(_openssl("dgst", "-sha256", "-sign", key, given=body)))), mark


# ---- signed requests -----------------------------------------------------------------------------


def _unb64(text):
    try:
        return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))
    except (ValueError, TypeError):
        raise Refused("malformed", "something that has to be base64url is not") from None


def _b64(raw):
    return base64.urlsafe_b64encode(raw).rstrip(b"=").decode()


def _print_of(jwk):
    """The thumbprint of a key (RFC 7638)."""
    own = {k: jwk[k] for k in sorted({"RSA": ("e", "kty", "n"), "EC": ("crv", "kty", "x", "y")}[jwk["kty"]])}
    return _b64(hashlib.sha256(json.dumps(own, separators=(",", ":")).encode()).digest())


def _check(jwk, alg, signed, signature):
    """Raises unless `signature` is that of the key over what is `signed`."""
    number = lambda name: int.from_bytes(_unb64(jwk[name]), "big")
    if jwk.get("kty") == "RSA" and alg == "RS256":
        if number("n").bit_length() < 2048:
            raise Refused("badPublicKey", "an RSA key has at least 2048 bits")
        info, hashed = _seq(_seq(_oid(RSA), _tagged(5)), _bits(_seq(_int(number("n")), _int(number("e"))))), "sha256"
    elif jwk.get("kty") == "EC" and CURVES.get(jwk.get("crv"), ("", ""))[1] == alg:
        curve, _, hashed = CURVES[jwk["crv"]]
        info = _seq(_seq(_oid("1.2.840.10045.2.1"), _oid(curve)), _bits(b"\x04" + _unb64(jwk["x"]) + _unb64(jwk["y"])))
        half = len(signature) // 2
        signature = _seq(*(_int(int.from_bytes(part, "big")) for part in (signature[:half], signature[half:])))
    else:
        raise Refused("badSignatureAlgorithm", f"a {jwk.get('kty')} key does not sign with {alg}: RS256, ES256 and ES384 are taken")
    with tempfile.TemporaryDirectory() as folder:
        key, sig = os.path.join(folder, "key"), os.path.join(folder, "sig")
        text = base64.encodebytes(info).decode()
        with open(key, "w") as file:
            file.write(f"-----BEGIN PUBLIC KEY-----\n{text}-----END PUBLIC KEY-----\n")
        with open(sig, "wb") as file:
            file.write(signature)
        try:
            _openssl("dgst", "-" + hashed, "-verify", key, "-signature", sig, given=signed)
        except ValueError:
            raise Refused("malformed", "the signature of the request is not that of its key") from None


# ---- the authority -------------------------------------------------------------------------------


class Authority:
    def __init__(self, folder, lifetime, reach, tls, dns):
        self.folder, self.lifetime = os.path.abspath(folder), lifetime
        self.reach, self.tls, self.dns = reach, tls, dns
        self.lock, self.nonces = threading.RLock(), {}
        os.makedirs(self.folder, exist_ok=True)
        self.root = self._at("root.pem")
        self.book = {"accounts": {}, "orders": {}, "proofs": {}, "certificates": {}}
        if os.path.exists(self._at("book.json")):
            with open(self._at("book.json")) as file:
                self.book = json.load(file)
        if not os.path.exists(self._at("between.json")):
            self._begin()
        with open(self._at("between.json")) as file:
            between = json.load(file)
        self.between, self.signs_as = between["pem"], (between["name"], bytes.fromhex(between["mark"]))

    def issued(self):
        with self.lock:
            return [{k: v for k, v in c.items() if k not in ("pem", "of")} for c in self.book["certificates"].values()]

    def _at(self, name):
        return os.path.join(self.folder, name)

    def _begin(self):
        now, public = time.time(), {}
        for name in ("root", "between"):
            _openssl("genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out", self._at(name + ".key"))
            public[name] = _openssl("pkey", "-in", self._at(name + ".key"), "-pubout").decode()
        root, between = "Stand-in Root X1", "Stand-in R3"
        long = (now - 86400, now + 3650 * 86400)
        pem, mark = _certificate(self._at("root.key"), (root, None), root, public["root"], secrets.randbits(120), *long)
        with open(self.root, "w") as file:
            file.write(pem)
        pem, mark = _certificate(self._at("root.key"), (root, mark), between, public["between"], secrets.randbits(120), *long)
        with open(self._at("between.json"), "w") as file:
            json.dump({"pem": pem, "name": between, "mark": mark.hex()}, file)

    def save(self):
        with open(self._at("book.json.new"), "w") as file:
            json.dump(self.book, file)
        os.replace(self._at("book.json.new"), self._at("book.json"))

    def nonce(self):
        with self.lock:
            fresh = secrets.token_urlsafe(16)
            self.nonces[fresh] = True
            for old in list(self.nonces)[:-5000]:
                del self.nonces[old]
            return fresh

    def spend(self, nonce):
        with self.lock:
            if not self.nonces.pop(nonce, None):
                raise Refused("badNonce", "this nonce was not given out, or it was used before: take the newest one and ask again")

    def ways(self, wild):
        return (["http-01"] if self.reach and not wild else []) + (["dns-01"] if self.dns else [])

    def order(self, account, names):
        names = list(dict.fromkeys(name.lower().rstrip(".") for name in names))
        for name in names:
            plain = name.removeprefix("*.")
            if "." not in plain or not all(p and p.replace("-", "a").isalnum() for p in plain.split(".")) or plain.replace(".", "").isdigit():
                raise Refused("rejectedIdentifier", f"no certificate is given for `{name}`")
            if not self.ways(name != plain):
                raise Refused("rejectedIdentifier", f"`{name}` can only be proven by a DNS record")
        if not names or len(names) > 100:
            raise Refused("malformed", "an order is for 1 to 100 names")
        with self.lock:
            number, proofs = secrets.token_hex(8), []
            for name in names:
                proof = secrets.token_hex(8)
                ways = {way: {"token": secrets.token_urlsafe(32), "status": "pending"} for way in self.ways(name.startswith("*."))}
                self.book["proofs"][proof] = {"name": name, "of": account, "status": "pending", "ways": ways}
                proofs.append(proof)
            self.book["orders"][number] = {"names": names, "of": account, "proofs": proofs, "at": time.time(), "certificate": None}
            self.save()
            return number

    def state_of(self, order):
        proofs = {self.book["proofs"][proof]["status"] for proof in order["proofs"]}
        if order["certificate"]:
            return "valid"
        return "invalid" if "invalid" in proofs else "pending" if "pending" in proofs else "ready"

    def look(self, proof, way):
        """Whether who asks has the name, as an outsider sees it."""
        name, said = proof["name"].removeprefix("*."), proof["ways"][way]
        key = said["token"] + "." + _print_of(self.book["accounts"][proof["of"]]["jwk"])
        try:
            if way == "http-01":
                self._fetch(name, "/.well-known/acme-challenge/" + said["token"], key)
            else:
                self._ask_dns("_acme-challenge." + name, _b64(hashlib.sha256(key.encode()).digest()))
            said.update(status="valid", validated=_time(time.time()))
        except Refused as no:
            said.update(status="invalid", error={"type": URN + no.kind, "detail": str(no), "status": 403})
        with self.lock:
            proof["status"] = said["status"]
            self.save()

    def _fetch(self, name, path, key):
        where, secure = f"http://{name}{path}", False
        for _ in range(5):
            at = self.tls if secure else self.reach
            link = (
                http.client.HTTPSConnection(*at, timeout=10, context=ssl._create_unverified_context())
                if secure
                else http.client.HTTPConnection(*at, timeout=10)
            )
            try:
                link.request("GET", path, headers={"Host": name, "User-Agent": "certificate authority"})
                answer = link.getresponse()
                body = answer.read(2000).decode("utf-8", "replace").strip()
            except (OSError, http.client.HTTPException) as problem:
                raise Refused("connection", f"{where} (asked at {at[0]}:{at[1]}): {problem or type(problem).__name__}") from None
            finally:
                link.close()
            to = answer.getheader("Location")
            if answer.status in (301, 302, 303, 307, 308) and to:
                parts = urlsplit(to)
                secure = parts.scheme == "https" if parts.scheme else secure
                if secure and not self.tls:
                    raise Refused("connection", f"{where} sends on to {to}, and nothing is known to answer https")
                path = (parts.path or "/") + ("?" + parts.query if parts.query else "")
                where = f"{'https' if secure else 'http'}://{name}{path}"
                continue
            if answer.status != 200:
                raise Refused("unauthorized", f"{where} answered {answer.status}: {body[:120]!r}")
            if body != key:
                raise Refused("unauthorized", f"{where} answered {body[:120]!r}, and not the token with the mark of the account's key")
            return
        raise Refused("connection", f"{where}: it is sent on again and again")

    def _ask_dns(self, name, wanted):
        number = random.randrange(65536)
        labels = b"".join(bytes([len(part)]) + part.encode() for part in name.split("."))
        query = struct.pack(">HHHHHH", number, 0x100, 1, 0, 0, 0) + labels + b"\0" + struct.pack(">HH", 16, 1)
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as link:
            link.settimeout(3)
            for again in range(3):
                try:
                    link.sendto(query, self.dns)
                    raw = link.recv(4096)
                    break
                except OSError as problem:
                    if again == 2:
                        raise Refused("dns", f"no answer for TXT {name}: {problem or type(problem).__name__}") from None
        found = _texts(raw)
        if wanted not in found:
            raise Refused("unauthorized", f"TXT {name} is {found or 'not there'}, and not {wanted!r}")

    def issue(self, order, csr):
        with tempfile.TemporaryDirectory() as folder:
            file = os.path.join(folder, "csr")
            with open(file, "wb") as out:
                out.write(csr)
            try:
                text = _openssl("req", "-inform", "DER", "-in", file, "-noout", "-verify", "-text", "-nameopt", "RFC2253").decode()
                public = _openssl("req", "-inform", "DER", "-in", file, "-noout", "-pubkey").decode()
            except ValueError as problem:
                raise Refused("badCSR", f"the CSR cannot be read: {problem}") from None
        names = {word.strip()[4:].lower() for line in text.splitlines() for word in line.split(",") if word.strip().startswith("DNS:")}
        subject = next((line for line in text.splitlines() if line.strip().startswith("Subject:")), "")
        names |= {word.strip()[3:].lower() for word in subject.replace("Subject:", "").split(",") if word.strip().startswith("CN=")}
        if names != set(order["names"]):
            raise Refused("badCSR", f"the CSR is for {sorted(names)}, and the order for {order['names']}")
        now, serial = time.time(), secrets.randbits(120)
        ends = now + self.lifetime
        begins = now - min(3600, self.lifetime)
        short = next((name for name in order["names"] if len(name) < 65), "")
        pem, _ = _certificate(self._at("between.key"), self.signs_as, short, public, serial, begins, ends, order["names"])
        with self.lock:
            number = f"{serial:x}"
            self.book["certificates"][number] = {
                "names": order["names"], "serial": number, "at": now, "until": ends, "revoked": False, "pem": pem, "of": order["of"]
            }
            order["certificate"] = number
            self.save()


def _texts(raw):
    """The TXT records in an answer of a DNS server."""

    def past(at):
        while raw[at]:
            if raw[at] >= 192:
                return at + 2
            at += raw[at] + 1
        return at + 1

    found = []
    try:
        at = 12
        for _ in range(int.from_bytes(raw[4:6], "big")):
            at = past(at) + 4
        for _ in range(int.from_bytes(raw[6:8], "big")):
            at = past(at)
            kind, size = int.from_bytes(raw[at : at + 2], "big"), int.from_bytes(raw[at + 8 : at + 10], "big")
            at, end, text = at + 10, at + 10 + size, b""
            while kind == 16 and at < end:
                text, at = text + raw[at + 1 : at + 1 + raw[at]], at + 1 + raw[at]
            found += [text.decode("utf-8", "replace")] if kind == 16 else []
            at = end
    except IndexError:
        raise Refused("dns", "the DNS server's answer cannot be read") from None
    return found


def _time(at):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(at))


# ---- what it answers -----------------------------------------------------------------------------


class _Desk(BaseHTTPRequestHandler):
    protocol_version, ca = "HTTP/1.1", None

    def log_message(self, *words):
        pass

    def url(self, *parts):
        return f"http://{self.headers.get('Host') or f'127.0.0.1:{self.ca.port}'}/" + "/".join(parts)

    def tell(self, status, body=None, kind="application/json", **heads):
        raw = body if isinstance(body, bytes) else b"" if body is None else json.dumps(body, indent=2).encode()
        self.send_response(status)
        heads = {"Replay-Nonce": self.ca.nonce(), "Cache-Control": "no-store", "Link": f'<{self.url("directory")}>;rel="index"', **heads}
        if raw:
            heads["Content-Type"] = kind
        for name, value in {**heads, "Content-Length": str(len(raw))}.items():
            self.send_header(name.replace("_", "-"), value)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(raw)

    def do_HEAD(self):
        self.do_GET()

    def do_GET(self):
        path = urlsplit(self.path).path
        if path in ("/directory", "/dir"):
            desks = {name: self.url(name) for name in ("newNonce", "newAccount", "newOrder", "revokeCert", "keyChange")}
            self.tell(200, {**desks, "meta": {"termsOfService": self.url("terms"), "website": self.url("terms")}})
        elif path == "/newNonce":
            self.tell(200 if self.command == "HEAD" else 204)
        elif path in ("/terms", "/healthz"):
            self.tell(200, b"This authority is only for tests.\n", "text/plain")
        else:
            known = path.strip("/").split("/")[0] in ("newAccount", "newOrder", "revokeCert", "account", "order", "proof", "way", "finalize", "certificate")
            no = Refused("malformed", "this is asked with a signed POST" if known else f"there is no {path}", 405 if known else 404)
            self.refuse(no)

    def refuse(self, no):
        self.tell(no.status, {"type": URN + no.kind, "detail": str(no), "status": no.status}, "application/problem+json")

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        try:
            desk, *rest = urlsplit(self.path).path.strip("/").split("/")
            answer = getattr(self, "on_" + desk, None)
            if not answer:
                raise Refused("malformed", f"there is no {self.path}", 404)
            self.answer(answer, desk, rest, body)
        except Refused as no:
            self.refuse(no)
        except (KeyError, ValueError, TypeError, AttributeError) as problem:
            self.refuse(Refused("malformed", f"the request cannot be read: {type(problem).__name__}: {problem}"))

    def answer(self, answer, desk, rest, body):
        if self.headers.get_content_type() != "application/jose+json":
            raise Refused("malformed", "the Content-Type of a request is application/jose+json", 415)
        jws = json.loads(body)
        head = json.loads(_unb64(jws["protected"]))
        given = head.get("jwk")
        if (given is None) == (head.get("kid") is None):
            raise Refused("malformed", "a request names its key either by `jwk` or by `kid`")
        account = None
        if given is None:
            account = head["kid"].rsplit("/", 1)[-1]
            known = self.ca.book["accounts"].get(account)
            if not known or known["status"] != "valid":
                raise Refused("accountDoesNotExist", "nobody has the account of this `kid`")
            given = known["jwk"]
        elif desk not in ("newAccount", "revokeCert"):
            raise Refused("malformed", "only a new account is asked for with `jwk`; all else with `kid`, the account's address")
        _check(given, head.get("alg"), f"{jws['protected']}.{jws['payload']}".encode(), _unb64(jws["signature"]))
        self.ca.spend(head.get("nonce"))
        if urlsplit(head.get("url") or "").path != urlsplit(self.path).path:
            raise Refused("unauthorized", f"the request is signed for {head.get('url')}, and came to {self.url(desk, *rest)}", 403)
        payload = json.loads(_unb64(jws["payload"])) if jws["payload"] else None
        answer(account or given, payload, *rest)

    def own(self, shelf, number, account):
        found = self.ca.book[shelf].get(number)
        if not found or found["of"] != account:
            raise Refused("malformed", f"you have no such {shelf[:-1]}", 404)
        return found

    def on_newAccount(self, jwk, asked):
        if isinstance(jwk, str):
            raise Refused("malformed", "a new account is asked for with `jwk`")
        ca, number = self.ca, _print_of(jwk)
        with ca.lock:
            known = ca.book["accounts"].get(number)
            if not known:
                if asked.get("onlyReturnExisting"):
                    raise Refused("accountDoesNotExist", "nobody has an account with this key")
                if not asked.get("termsOfServiceAgreed"):
                    raise Refused("userActionRequired", "the terms of service have to be agreed to: `termsOfServiceAgreed`", 403)
                ca.book["accounts"][number] = {"jwk": jwk, "status": "valid", "contact": asked.get("contact") or []}
                ca.save()
        self.say_account(number, 200 if known else 201)

    def say_account(self, number, status=200):
        account = self.ca.book["accounts"][number]
        told = {"status": account["status"], "contact": account["contact"], "orders": self.url("account", number, "orders")}
        self.tell(status, told, Location=self.url("account", number))

    def on_account(self, account, asked, number, orders=None):
        if number != account:
            raise Refused("unauthorized", "this is somebody else's account", 403)
        if orders:
            return self.tell(200, {"orders": [self.url("order", n) for n, o in self.ca.book["orders"].items() if o["of"] == account]})
        with self.ca.lock:
            self.ca.book["accounts"][account].update({k: v for k, v in (asked or {}).items() if k == "contact" or (k, v) == ("status", "deactivated")})
            self.ca.save()
        return self.say_account(account)

    def on_newOrder(self, account, asked):
        if asked.get("notBefore") or asked.get("notAfter"):
            raise Refused("malformed", "how long a certificate lives is for the authority to say: no notBefore, no notAfter")
        names = asked["identifiers"]
        if any(name["type"] != "dns" for name in names):
            raise Refused("unsupportedIdentifier", "certificates are given for names in the DNS only")
        self.say_order(self.ca.order(account, [name["value"] for name in names]), 201)

    def on_order(self, account, _, number):
        self.own("orders", number, account)
        self.say_order(number)

    def say_order(self, number, status=200):
        with self.ca.lock:
            order = self.ca.book["orders"][number]
            told = {
                "status": self.ca.state_of(order),
                "expires": _time(order["at"] + 7 * 86400),
                "identifiers": [{"type": "dns", "value": name} for name in order["names"]],
                "authorizations": [self.url("proof", proof) for proof in order["proofs"]],
                "finalize": self.url("finalize", number),
            }
            if order["certificate"]:
                told["certificate"] = self.url("certificate", order["certificate"])
        self.tell(status, told, Location=self.url("order", number))

    def way(self, number, kind):
        proof = self.ca.book["proofs"][number]
        return {"type": kind, "url": self.url("way", number, kind), **proof["ways"][kind]}

    def on_proof(self, account, asked, number):
        proof = self.own("proofs", number, account)
        if (asked or {}).get("status") == "deactivated":
            proof["status"] = "deactivated"
        name = proof["name"]
        told = {
            "identifier": {"type": "dns", "value": name.removeprefix("*.")},
            "status": proof["status"],
            "expires": _time(time.time() + 7 * 86400),
            "challenges": [self.way(number, kind) for kind, way in proof["ways"].items() if proof["status"] == "pending" or way["status"] != "pending"],
        }
        self.tell(200, {**told, **({"wildcard": True} if name.startswith("*.") else {})})

    def on_way(self, account, asked, number, kind):
        proof = self.own("proofs", number, account)
        way = proof["ways"][kind]
        if asked is not None and way["status"] == "pending" and proof["status"] == "pending":
            way["status"] = "processing"
            threading.Thread(target=self.ca.look, args=(proof, kind), daemon=True).start()
        self.tell(200, self.way(number, kind), Link=f'<{self.url("proof", number)}>;rel="up"')

    def on_finalize(self, account, asked, number):
        order = self.own("orders", number, account)
        state = self.ca.state_of(order)
        if state != "ready":
            raise Refused("orderNotReady", f"the order is {state}: all its names have to be proven first", 403)
        self.ca.issue(order, _unb64(asked["csr"]))
        self.say_order(number)

    def on_certificate(self, account, _, number):
        found = self.own("certificates", number, account)
        self.tell(200, (found["pem"] + self.ca.between).encode(), "application/pem-certificate-chain")

    def on_revokeCert(self, account, asked):
        wanted = "".join(_pem(_unb64(asked["certificate"])).split())
        with self.ca.lock:
            found = next((c for c in self.ca.book["certificates"].values() if "".join(c["pem"].split()) == wanted), None)
            if not found or found["of"] != account:
                raise Refused("unauthorized", "you were given no such certificate", 403)
            if found["revoked"]:
                raise Refused("alreadyRevoked", "it is revoked")
            found["revoked"] = True
            self.ca.save()
        self.tell(200)

    def on_keyChange(self, *_):
        raise Refused("serverInternal", "this stand-in cannot change the key of an account", 501)
