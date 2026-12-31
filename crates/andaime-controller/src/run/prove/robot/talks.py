# ---- what was asked, and what came back --------------------------------------------------------

_talks = []  # the last ones, oldest first
_makers = set()  # where machines are made, which is no talk with the product
_aside = []  # what the robot says of the next talk
_asked = []  # the settings whose service was asked for a place
TALKS = 5
HEARD = 20_000  # so many bytes of an answer are looked at
SECRET = re.compile(r"pass|secret|token|cookie|session|api_?key|^private", re.I)
CODE = re.compile(r"(^|_)code$", re.I)  # hidden when it has a digit: `invalid_code` says what is wrong


class _Talk:
    def __init__(self, link, method, path, body):
        host = f"{link.host}:{link.port}"
        self.what = f"{method} {'' if host == urlsplit(SITE).netloc else host}{path}"
        self.sent, self.status, self.kind, self.heard = body, "no answer", "", b""
        self.aside = _aside.pop() if _aside else ""

    def told(self):
        sent = _parts(self.sent) if isinstance(self.sent, bytes) else self.sent
        sent = _gist(sent.decode("utf-8", "replace") if isinstance(sent, bytes) else sent or "")
        back = _gist(self.heard.decode("utf-8", "replace"), "html" in self.kind)
        return f"{self.what}{' with ' + sent if sent else ''}{self.aside} -> {self.status}{': ' + back if back else ''}"


def _parts(body):
    """A form that was sent with files, as one without: each field with its value, a file by its name and its size."""
    line = body.split(b"\r\n", 1)[0]
    if not line.startswith(b"--") or b'form-data; name="' not in body[:400]:
        return body
    told = []
    for part in body.split(line)[1:-1]:
        head, _, value = part.partition(b"\r\n\r\n")
        name, file = (re.search(rb'\b%s="([^"]*)"' % what, head) for what in (b"name", b"filename"))
        value = b"%s (%d bytes)" % (file.group(1), len(value) - 2) if file else value[:-2]
        told.append((name.group(1) if name else b"?") + b"=" + value)
    return b"&".join(told)


def _gist(text, page=False, keys=14, most=420):
    """The shape of what was sent or answered, short, without what opens a door."""
    if not isinstance(text, str) or not text.strip():
        return ""
    if page:
        html = _Html(text)
        return f"a page that says '{(_line(html.main) or _line(html.texts))[:400]}'"
    try:
        return json.dumps(_small(json.loads(text), keys=keys), ensure_ascii=False)[:most]
    except ValueError:
        text = re.sub(r"([\w-]*(?:pass|secret|token|code)[\w-]*=)[^&\s]*", r"\1...", text, flags=re.I)
        return " ".join(text.split())[:200]


def _small(value, name="", keys=14):
    if isinstance(value, dict):
        return {k: _small(v, str(k), keys) for k, v in list(value.items())[:keys]}
    if isinstance(value, list):
        return [_small(v, name, keys) for v in value[:2]] + ([f"and {len(value) - 2} more"] if len(value) > 2 else [])
    if isinstance(value, str) and (SECRET.search(name) or CODE.search(name) and re.search(r"\d", value)):
        return "..." if value else ""
    return value[:40] + "..." if isinstance(value, str) and len(value) > 48 else value


def _listen():
    """Keeps the last talks of this program, whichever part of the standard library holds them."""
    link = http.client.HTTPConnection
    ask, hear = link.request, link.getresponse

    def request(self, method, url, body=None, headers=None, **more):
        self.talk = _Talk(self, method, url, body)
        if f"{self.host}:{self.port}" != urlsplit(SITE).netloc:
            _mine.append((time.time(), method, url))
        # What is asked again and again counts once, with its last answer.
        if f"{self.host}:{self.port}" not in _makers:
            _talks[:] = [t for t in _talks if t.what != self.talk.what][1 - TALKS :] + [self.talk]
        return ask(self, method, url, body, headers or {}, **more)

    def getresponse(self):
        got, talk = hear(self), getattr(self, "talk", None)
        if talk is None:
            return got
        to = _gist(got.headers.get("Location"))
        # The names alone of the cookies: that one of them did not come is the answer to many a question.
        sets = [cookie.partition("=")[0].strip() for cookie in got.headers.get_all("Set-Cookie") or []]
        sets = f", sets {'the cookie' if len(sets) == 1 else 'the cookies'} {', '.join(sets[:4])}" if sets else ""
        talk.status, talk.kind = f"{got.status}{' to ' + to if to else ''}{sets}", got.headers.get("Content-Type", "")

        def keeping(read):
            def reads(*size):
                piece = read(*size)
                talk.heard += (piece or b"")[: HEARD - len(talk.heard)]
                return piece

            return reads

        got.read, got.read1 = keeping(got.read), keeping(got.read1)
        return got

    link.request, link.getresponse = request, getresponse


_listen()
