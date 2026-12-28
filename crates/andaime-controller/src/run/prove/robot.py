"""A robot customer: uses a product from outside and says, step by step, what works.

The machine puts this file beside every test, so a test imports it. It reads pages the way a person
does: by the words on links, fields and buttons. Python 3 standard library only.

    from robot import Browser, Stuck, Wrong, fresh, restart, run

    ana = Browser()                                     # one person's browser, with its own cookies
    mail, secret = f"ana-{fresh('ana')}@example.com", fresh('ana password')

    def signs_up():
        page = ana.follow(ana.open("/"), r"sign up|create account")
        page = ana.send(page, {"e-?mail": mail, "password": secret}, button="sign up")
        if not page.shows(mail):
            raise Wrong(f"After signing up, {page.path} does not show the customer's e-mail; it says '{page.words()}'.")

    def is_still_signed_in():
        restart()
        ...

    run(signs_up, is_still_signed_in)                   # prints STEP 1 ok, STEP 2 wrong <why>, ...

`Wrong`: it was carried out and the result is not right. `Stuck`: it could not be carried out,
because there is no such link, field or button. Both end the test. Write what a builder needs to
know: where, what was done, what was expected, what was there instead. Values made with `fresh` are
new in every run and never printed.

What the test asked over HTTP last, however it asked, and what came back is printed when a step does not
work: a builder never sees the test, and `not found` alone does not say where it looked. So is what the
programs that it started with `subprocess` printed, into a file or a pipe: the lines nearest to what is wrong.

What a browser would not send, `send` does not send either: an e-mail field takes only an address, and a
field that asks for 8 characters no 7. Then the test is wrong, not the product, and the machine has it
mended. To try what a browser would stop, say `refused=True`.
"""

import hashlib
import http.client
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request
from email.utils import parsedate_to_datetime
from html.parser import HTMLParser
from urllib.parse import quote, urlencode, urljoin, urlsplit, urlunsplit

SITE = os.environ.get("SITE_URL", "").rstrip("/")
SEED = os.environ.get("SEED") or os.urandom(16).hex()
ANSWER_SECS = 20
BIGGEST_PAGE = 4_000_000
WAITS_FOR = 65  # the longest Retry-After that is waited for, in seconds
PLACE_SECS = 300  # so long a free place is waited for


class Wrong(Exception):
    """It was carried out, and the result is not what must be true."""


class Stuck(Exception):
    """It could not be carried out: there is no such link, field or button."""


class Unfit(Exception):
    """The test did what no customer could: it is the test that has to be mended."""


class Refused(Unfit):
    """A field takes nothing like what the test types. Where it did before, the product changed, and not the test."""


class Later(Exception):
    """Nothing could be tried now: `place` found no free one. It is tried again later. No test says it by itself."""


# ---- values that are new in every run ----------------------------------------------------------

_hidden = {}  # value -> what is printed in its place


def fresh(what, length=None):
    """A text made for `what` in this run: the same one each time, another in the next run.

    For a password (`fresh("ana password")`, `fresh("pw")`) it is one that the usual rules let through: 20
    characters with a capital, a digit and a sign. Everything else is 10 characters of 0-9 and a-f. With
    `length` it is so many of them, whatever it is for."""
    value = hashlib.sha256(f"{SEED}:{what}".encode()).hexdigest()
    if length is None and re.search(r"(?i)pass(wor[dt]|wd|phrase)|pass\W*\d*$|pwd?\W*\d*$|senha|kennwort", str(what)):
        return hide(f"Pw7-{value[:16]}", what)
    return hide(value[: 10 if length is None else length], what)


def number(what, low, high):
    """A whole number for `what` in this run, from `low` to `high`."""
    return low + int(hashlib.sha256(f"{SEED}:{what}".encode()).hexdigest(), 16) % (high - low + 1)


def hide(value, name):
    """Never print `value`: `<name>` stands in its place."""
    if value:
        _hidden.setdefault(str(value), f"<{name}>")
    return value


def _clean(text):
    """One line, at most 700 characters, without a value of this run. A short one (a rate of 5, a code of four
    digits) is hidden where it stands for itself: taken out of 0.501 s or of a word, it hides what happened."""
    text = str(text)
    for value in sorted(_hidden, key=len, reverse=True):
        for form in {value, quote(value), quote(value, safe="")}:
            form = re.escape(form)
            if len(value) < 6:
                form = rf"(?<![^\W_])(?<!\d\.){form}(?![^\W_]|\.\d)"
            text = re.sub(form, lambda _, v=value: _hidden[v], text, flags=re.I)
    text = " ".join("".join(c if c.isprintable() else " " for c in text).split())
    return text if len(text) <= 700 else text[:697] + "..."


def note(text):
    """Tells the owner something. No builder reads it."""
    print("NOTE " + _clean(text), flush=True)


# ---- what was asked, and what came back --------------------------------------------------------

_talks = []  # the last ones, oldest first
_makers = set()  # where machines are made, which is no talk with the product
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

    def told(self):
        sent = _gist(self.sent.decode("utf-8", "replace") if isinstance(self.sent, bytes) else self.sent or "")
        back = _gist(self.heard.decode("utf-8", "replace"), "html" in self.kind)
        return f"{self.what}{' with ' + sent if sent else ''} -> {self.status}{': ' + back if back else ''}"


def _gist(text, page=False):
    """The shape of what was sent or answered, short, without what opens a door."""
    if not isinstance(text, str) or not text.strip():
        return ""
    if page:
        text = re.sub(r"<(script|style|head)\b.*?(</\1>|$)|<[^>]*>", " ", text, flags=re.I | re.S)
        return "a page that says '" + " ".join(text.split())[:200] + "'"
    try:
        return json.dumps(_small(json.loads(text)), ensure_ascii=False)[:420]
    except ValueError:
        text = re.sub(r"([\w-]*(?:pass|secret|token|code)[\w-]*=)[^&\s]*", r"\1...", text, flags=re.I)
        return " ".join(text.split())[:200]


def _small(value, name=""):
    if isinstance(value, dict):
        return {k: _small(v, str(k)) for k, v in list(value.items())[:14]}
    if isinstance(value, list):
        return [_small(v, name) for v in value[:2]] + ([f"and {len(value) - 2} more"] if len(value) > 2 else [])
    if isinstance(value, str) and (SECRET.search(name) or CODE.search(name) and re.search(r"\d", value)):
        return "..." if value else ""
    return value[:40] + "..." if isinstance(value, str) and len(value) > 48 else value


def _listen():
    """Keeps the last talks of this program, whichever part of the standard library holds them."""
    link = http.client.HTTPConnection
    ask, hear = link.request, link.getresponse

    def request(self, method, url, body=None, headers=None, **more):
        self.talk = _Talk(self, method, url, body)
        # What is asked again and again counts once, with its last answer.
        if f"{self.host}:{self.port}" not in _makers:
            _talks[:] = [t for t in _talks if t.what != self.talk.what][1 - TALKS :] + [self.talk]
        return ask(self, method, url, body, headers or {}, **more)

    def getresponse(self):
        got, talk = hear(self), getattr(self, "talk", None)
        if talk is None:
            return got
        talk.status, talk.kind = got.status, got.headers.get("Content-Type", "")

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


_ran = []  # the programs the test started last, oldest first
RAN = 4
LINES = 14  # so many lines of all they printed are told
PRINTED = 400_000  # so many bytes of it are looked at


class _Ran:
    """A program the test started."""

    def __init__(self, process, command, out, err):
        words = [command] if isinstance(command, (str, bytes)) else list(command)
        words = [os.fsdecode(w) if isinstance(w, (bytes, os.PathLike)) else str(w) for w in words]
        words[0] = words[0] if len(words) == 1 else os.path.basename(words[0])
        self.what = re.sub(r"(?i)([\w-]*(?:pass|secret|token|api_?key)[\w-]*[= ])\S+", r"\1...", " ".join(words))
        self.process, self.into, self.heard, self.kept = process, [out, err], [], False

    def lines(self):
        texts = list(self.heard)
        for into in self.into:
            name = getattr(into, "name", None)
            if isinstance(name, (str, os.PathLike)) and os.path.isfile(name):
                self.kept = True
                with open(name, "rb") as file:
                    file.seek(max(0, os.path.getsize(name) - PRINTED))
                    texts.append(file.read())
        texts = [t.decode("utf-8", "replace") if isinstance(t, bytes) else str(t) for t in texts if t]
        return [line.strip() for text in texts for line in text[-PRINTED:].splitlines() if line.strip()]

    def told(self, lines, shown):
        code = self.process.poll()
        if not self.kept and not code:
            return
        how = "still runs" if code is None else f"ended with exit code {code}"
        much = f", printed {len(lines) or 'nothing'}{' lines' if lines else ''}" if self.kept else ""
        yield f"ran `{_clean(self.what)[:300]}`: {how}{much}{', of them' if len(shown) < len(lines) else ''}"
        for n in sorted(shown):
            line = _clean(lines[n])
            yield "| " + (line if len(line) <= 170 else line[:167] + "...")


def _watch():
    """Keeps the last programs that are started, and what they print where the test itself reads it."""
    begin, talk = subprocess.Popen.__init__, subprocess.Popen.communicate

    def starts(self, args, *more, **named):
        self.ran = None
        begin(self, args, *more, **named)
        if os.environ.get("RESTART", "") in args:
            return  # the machine's own, which starts the product again
        try:
            out, err = named.get("stdout"), named.get("stderr")
            self.ran = _Ran(self, args, out, None if err is out else err)
            _ran[:] = [r for r in _ran if r.what != self.ran.what][1 - RAN :] + [self.ran]
        except Exception:  # it only helps
            self.ran = None

    def communicates(self, *more, **named):
        got = ()
        try:
            got = talk(self, *more, **named)
            return got
        except subprocess.TimeoutExpired as late:
            got = (late.output, late.stderr)
            raise
        finally:
            if self.ran:
                self.ran.heard, self.ran.kept = [text for text in got if text], got != (None, None)

    subprocess.Popen.__init__, subprocess.Popen.communicate = starts, communicates


_watch()


def _nearest(printed, why):
    """Which lines of each program say most about `why`, and how near each program comes to it: those with its rarest
    words, and the last two."""
    words = {w.strip(".:'/-") for w in re.findall(r"[\w./:-]{3,}", why.lower())} - {""}
    texts = [[line.lower() for line in lines] for lines in printed]
    known = {w: sum(w in line for lines in texts for line in lines) for w in words}
    near = [(sum(1 / known[w] for w in words if w in line), p, n) for p, ls in enumerate(texts) for n, line in enumerate(ls)]
    shown = [set(range(len(lines))[-2:]) for lines in printed]
    for much, p, n in sorted(near, key=lambda at: (-at[0], at[1:])):
        if sum(map(len, shown)) < LINES:
            shown[p].add(n)
    return shown, [max((much for much, q, _ in near if q == p), default=0) for p in range(len(printed))]


def _tell_talks(why=""):
    for talk in _talks:
        try:
            print("WENT " + _clean(talk.told()), flush=True)
        except Exception as problem:  # it only helps: what the step found must be told all the same
            print(f"WENT {talk.what} ({type(problem).__name__})", flush=True)
    try:
        printed = [ran.lines() for ran in _ran]
        shown, near = _nearest(printed, str(why))
        # What says most comes last: where there is little room, the end is shown.
        for p in sorted(range(len(_ran)), key=lambda p: near[p]):
            for line in _ran[p].told(printed[p], shown[p]):
                print("WENT " + line, flush=True)
    except Exception as problem:
        print(f"WENT the programs it ran ({type(problem).__name__})", flush=True)


# ---- reading a page ----------------------------------------------------------------------------

# What a browser takes for an e-mail address (the HTML standard's own rule) and for a day or a time.
EMAIL = r"[\w.!#$%&'*+/=?^`{|}~-]+@[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*"
EMAIL = re.compile(EMAIL, re.I | re.A)
WHEN = {
    "date": r"\d{4,}-\d\d-\d\d",
    "time": r"\d\d:\d\d(:\d\d(\.\d+)?)?",
    "month": r"\d{4,}-\d\d",
    "week": r"\d{4,}-W\d\d",
    "datetime-local": r"\d{4,}-\d\d-\d\d[T ]\d\d:\d\d(:\d\d(\.\d+)?)?",
}
TYPED = ("text", "search", "tel", "url", "email", "password", "textarea")

class Field:
    def __init__(self, tag, attrs):
        self.tag = tag
        self.name, self.id = attrs.get("name", ""), attrs.get("id", "")
        self.type = attrs.get("type", "text").strip().lower() if tag == "input" else tag
        self.value = attrs.get("value", "")
        self.required = "required" in attrs or attrs.get("aria-required") == "true"
        self.checked = "checked" in attrs
        self.label = attrs.get("aria-label", "")
        self.hint = " ".join(attrs.get(k, "") for k in ("placeholder", "autocomplete", "title"))
        self.options = []  # (value, words)
        self.asks = {k: attrs[k] for k in ("minlength", "maxlength", "pattern", "min", "max") if attrs.get(k)}

    def refuses(self, value):
        """What the field asks for that `value` is not, as a browser checks it; "" when it takes it."""
        if value == "":
            return "something" if self.required else ""
        if self.type == "email" and not re.fullmatch(EMAIL, value):
            return "an e-mail address"
        if self.type == "url" and not re.match(r"[a-z][a-z0-9+.-]*:\S+$", value, re.I):
            return "a whole address such as https://example.com"
        if self.type in ("number", "range"):
            return self._no_number(value)
        if self.type in ("date", "time", "month", "week", "datetime-local") and not re.fullmatch(WHEN[self.type], value):
            return f"a {self.type} as a browser writes it"
        if self.type not in TYPED:
            return ""
        for name, wrong, says in (("minlength", len(value).__lt__, "at least"), ("maxlength", len(value).__gt__, "at most")):
            if self.asks.get(name, "").strip().isdigit() and wrong(int(self.asks[name])):
                return f"{says} {int(self.asks[name])} characters"
        try:
            fits = "pattern" not in self.asks or self.type == "textarea" or re.fullmatch(self.asks["pattern"], value)
        except re.error:  # a pattern only a browser can read
            fits = True
        return "" if fits else f"what fits the pattern {self.asks['pattern'][:80]}"

    def _no_number(self, value):
        try:
            number = float(value)
        except ValueError:
            return "a number"
        for name, wrong, says in (("min", number.__lt__, "at least"), ("max", number.__gt__, "at most")):
            try:
                if name in self.asks and wrong(float(self.asks[name])):
                    return f"{says} {self.asks[name]}"
            except ValueError:  # no limit a browser would heed
                pass
        return ""

    def title(self):
        return (self.label or self.name or self.id or self.type).strip()

    def is_about(self, words):
        return any(re.search(words, text, re.I) for text in (self.label, self.name, self.id, self.hint) if text)


class Form:
    def __init__(self, attrs):
        self.id = attrs.get("id", "")
        self.action = attrs.get("action", "").strip()
        self.method = attrs.get("method", "get").strip().lower()
        self.enctype = attrs.get("enctype", "").strip().lower()
        self.unchecked = "novalidate" in attrs
        self.fields = []
        self.buttons = []  # (words, name, value, formaction)
        self.around = ""  # the words inside it

    def field(self, words):
        """The field about `words`; one that says exactly that comes first."""
        found = [f for f in self.fields if f.type != "hidden" and f.is_about(words)]
        whole = [f for f in found if re.fullmatch(words, f.label.strip(" *:"), re.I)]
        return next(iter(whole or found), None)

    def button(self, words):
        return next((b for b in self.buttons if re.search(words, b[0], re.I)), None)


# Tags that do not part the words around them.
INLINE = {"a", "abbr", "b", "bdi", "cite", "code", "em", "font", "i", "kbd", "mark", "q", "s", "small", "span", "strong", "sub",
          "sup", "time", "u", "var", "wbr"}
CUT = "\0"  # stands where such a tag was


class _Html(HTMLParser):
    """Pulls links, forms, buttons and readable text out of a page."""

    def __init__(self, source):
        super().__init__(convert_charrefs=True)
        self.links, self.forms, self.scripts, self.texts, self.main, self.titles = [], [], [], [], [], []
        self.loose = Form({})  # what stands outside any form
        self.refresh = None
        self._labels, self._foreign, self._open = {}, [], []
        self._form = self._select = self._label = self._option = None
        self._mute = self._in_main = self._in_title = 0
        try:
            self.feed(source)
            self.close()
        except Exception:  # a page no parser can read has simply no more controls
            pass
        for field, form_id in self._foreign:
            next((f for f in self.forms if f.id == form_id), self.loose).fields.append(field)
        for form in [*self.forms, self.loose]:
            for field in form.fields:
                field.label = (self._labels.get(field.id) if field.id else "") or field.label

    def handle_starttag(self, tag, attrs):
        attrs = {k: v or "" for k, v in attrs}
        self._part(tag)
        if tag in ("script", "style", "template", "noscript"):
            self._mute += 1
            if attrs.get("src"):
                self.scripts.append(attrs["src"])
        elif tag == "title":
            self._in_title += 1
        elif tag == "main":
            self._in_main += 1
        elif tag == "meta" and attrs.get("http-equiv", "").lower() == "refresh":
            found = re.match(r"\s*[0-5]?\s*[;,]\s*url\s*=\s*['\"]?([^'\"]+)", attrs.get("content", ""), re.I)
            self.refresh = found.group(1).strip() if found else None
        elif tag == "form":
            self._form = Form(attrs)
            self.forms.append(self._form)
        elif tag == "label":
            self._label = [attrs.get("for", ""), [], None]
        elif tag in ("a", "button"):
            self._open.append([tag, attrs, [], self._form])
        elif tag in ("option", "optgroup"):
            self._end_option()
            if tag == "option" and self._select:
                self._option = [attrs, []]
        elif tag in ("input", "select", "textarea") and "disabled" not in attrs:
            self._field(tag, attrs)
        elif tag == "img" and attrs.get("alt"):
            self.handle_data(attrs["alt"])

    def _part(self, tag):
        self.texts.append(CUT if tag in INLINE else " ")
        self.main.append(self.texts[-1])

    def _end_option(self):
        if self._option and self._select:
            attrs, words = self._option
            words = " ".join("".join(words).split())
            value = attrs.get("value", words)
            if "selected" in attrs or not self._select.options:
                self._select.value = value
            self._select.options.append((value, words))
        self._option = None

    def _field(self, tag, attrs):
        field = Field(tag, attrs)
        form = self._form or self.loose
        if field.type in ("submit", "image", "button", "reset"):
            if field.type in ("submit", "image"):
                form.buttons.append((field.value or field.label or "Submit", field.name, field.value, attrs.get("formaction", "")))
            return
        if self._label:
            self._label[2] = field
        if attrs.get("form"):
            self._foreign.append((field, attrs["form"]))
        else:
            form.fields.append(field)
        if tag == "select":
            self._select = field

    def handle_endtag(self, tag):
        self._part(tag)
        if tag in ("script", "style", "template", "noscript"):
            self._mute = max(0, self._mute - 1)
        elif tag == "title":
            self._in_title = max(0, self._in_title - 1)
        elif tag == "main":
            self._in_main = max(0, self._in_main - 1)
        elif tag == "form":
            self._form = None
        elif tag == "option":
            self._end_option()
        elif tag == "select":
            self._end_option()
            self._select = None
        elif tag == "label" and self._label:
            target, parts, field = self._label
            text = " ".join("".join(parts).split())
            if target:
                self._labels[target] = text
            elif field:
                field.label = text
            self._label = None
        elif tag in ("a", "button") and self._open and self._open[-1][0] == tag:
            _, attrs, parts, form = self._open.pop()
            text = " ".join("".join(parts).split()) or attrs.get("aria-label") or attrs.get("title", "")
            if tag == "a":
                self.links.append((text, attrs.get("href", "")))
            elif attrs.get("type", "submit").lower() == "submit" or form is None:
                owner = next((f for f in self.forms if f.id and f.id == attrs.get("form")), form) or self.loose
                owner.buttons.append((text, attrs.get("name", ""), attrs.get("value", ""), attrs.get("formaction", "")))

    def handle_data(self, data):
        if self._mute:
            return
        if self._in_title:
            self.titles.append(data)
            return
        self.texts.append(data)
        if self._in_main:
            self.main.append(data)
        if self._form:
            self._form.around += data + " "
        if self._label:
            self._label[1].append(data)
        if self._option:
            self._option[1].append(data)
        for piece in self._open:
            piece[2].append(data)


def _line(parts):
    return " ".join("".join(p for p in parts if p != CUT).split())


class Page:
    """Where a visit ended: the last answer, after every redirect."""

    def __init__(self, path):
        self.path, self.address = path, ""
        self.status, self.kind, self.source = 0, "", ""
        self.trouble = ""  # why there is no usable answer at all
        self.wait = None
        self._html = None

    @property
    def html(self):
        if self._html is None:
            self._html = _Html(self.source if "json" not in self.kind else "")
        return self._html

    @property
    def json(self):
        """The answer as data; None when it is none."""
        try:
            return json.loads(self.source)
        except ValueError:
            return None

    @property
    def text(self):
        """What a person reads on it, in one line."""
        return _line(self.html.texts)

    def shows(self, text):
        """Whether a person can read `text` on it, however it is cut into tags."""
        text = " ".join(str(text).lower().split())
        parts = self.html.texts
        apart, whole = [" " if p == CUT else p for p in parts], [p for p in parts if p not in (" ", CUT)]
        return any(text in _line(way).lower() for way in (parts, apart, whole))

    def finds(self, pattern):
        """What `pattern` matches first in its text, or None."""
        return re.search(pattern, self.text, re.I)

    def words(self, most=160):
        """The first words a person reads here, or the message inside a JSON answer."""
        if "json" in self.kind:
            data = self.json
            while isinstance(data, dict):
                data = next((data[k] for k in ("error", "message", "detail", "data", "code") if data.get(k)), "")
            text = str(data or self.source)
        else:
            text = _line(self.html.main) or self.text
        text = " ".join(text.split())
        return text if len(text) <= most else text[:most].rstrip() + "..."

    def controls(self):
        """The links, fields and buttons it has: what a builder needs when something was not found."""
        html = self.html
        forms = [*html.forms, html.loose]
        parts = []
        for what, names in (
            ("fields", [f.title() for form in forms for f in form.fields if f.type != "hidden"]),
            ("buttons", [b[0] for form in forms for b in form.buttons]),
            ("links", [text for text, _ in html.links]),
        ):
            names = list(dict.fromkeys(n for n in names if n))[:14]
            if names:
                parts.append(f"{what} " + ", ".join(f"'{n[:40]}'" for n in names))
        return "; ".join(parts) or f"no links, fields or buttons; its text is '{self.words(80)}'"


# ---- one person's browser ----------------------------------------------------------------------


class Browser:
    """One person: keeps cookies, follows redirects, finds things by their words."""

    def __init__(self):
        self.cookies = {}  # name -> (value, path)
        self.typed = {}  # what this person typed into a field before, by its kind and words

    def copy(self):
        """A second browser with the same cookies, such as a stolen session."""
        other = Browser()
        other.cookies = dict(self.cookies)
        return other

    def open(self, address, refused=False):
        """Goes to an address of the product. A refusal (4xx) is wrong unless `refused` allows it."""
        return _good(self._visit(address), f"Opening {urlsplit(address).path or '/'}", refused)

    def follow(self, page, words, refused=False):
        """Follows the first link that says `words` (a pattern)."""
        for text, href in page.html.links:
            if href and re.search(words, text, re.I):
                got = self._visit(href, base=page.address)
                return _good(got, f"Following the link '{text}' on {page.path}", refused)
        raise Stuck(f"Looked on {page.path} for a link like '{words}'. The page has instead: {page.controls()}.")

    def send(self, page, values, button=None, api=None, refused=False):
        """Fills in the form that has the fields named by `values` and presses its button.

        `values`: {pattern of a field's label or name: what to type}. A checkbox takes True or
        False, a choice (a list or radio buttons) the words of the one that is meant. `button`: a pattern, when the page has several
        such forms or the form several buttons. `api`: where the page's script sends it, as JSON,
        when the form has no method of its own; give it only if that address is part of what the
        builders are told.
        """
        form, pressed = self._form(page, values, button)
        filled = _fill(form, values, page, not (refused or form.unchecked), self.typed)
        if not refused:  # what is to be refused is typed wrong on purpose
            self.typed.update({_kind(form.field(w)): str(v) for w, v in values.items() if form.field(w).type in TYPED})
        if pressed and pressed[1]:
            filled.append((pressed[1], pressed[2]))
        target = (pressed[3] if pressed else "") or form.action or page.address
        what = f"Sending the form '{pressed[0] if pressed else form.id or 'without a button'}' on {page.path}"
        plain = form.method == "post" or (form.method == "get" and form is not page.html.loose and form.action)
        if not plain and api is None:
            raise Stuck(
                f"{what}: it has no method and address of its own in the HTML the server sends, so it does nothing "
                f"until a script runs. A form must work as the HTML says, with method=\"post\"."
            )
        for again in (True, False):
            if not plain:
                got = self._visit(api, "POST", json.dumps(dict(filled)).encode(), "application/json", page.address)
            elif form.method == "get":
                got = self._visit(f"{target.split('?')[0]}?{urlencode(filled)}", base=page.address)
            else:
                kind, body = _body(form, filled)
                got = self._visit(target, "POST", body, kind, page.address)
            if not (again and got.status == 429 and got.wait is not None and got.wait <= WAITS_FOR):
                break
            note(f"{what}: asked to wait {got.wait} s (429)")
            time.sleep(got.wait + 1)
        return _good(got, what + _typed(form, values), refused)

    def press(self, page, words, api=None, refused=False):
        """Presses a button that needs nothing filled in, such as 'Log out' or 'Delete'."""
        return self.send(page, {}, button=words, api=api, refused=refused)

    def call(self, method, address, data=None, headers=None, refused=False):
        """A request a program of the customer sends, such as to a public API. `data` goes as JSON."""
        body = None if data is None else json.dumps(data).encode()
        got = self._visit(address, method, body, "application/json", None, headers)
        return _good(got, f"{method} {urlsplit(address).path}", refused)

    def _form(self, page, values, button):
        forms = [*page.html.forms, page.html.loose]
        fits = [f for f in forms if all(f.field(words) for words in values) and (button is None or f.button(button))]
        if button is not None and not fits:
            # A button that stands beside its form, or one a script gives its meaning.
            fits = [f for f in forms if values and all(f.field(words) for words in values)]
        if not fits:
            wanted = [f"field like '{w}'" for w in values] + ([f"button like '{button}'"] if button else [])
            raise Stuck(f"Looked on {page.path} for a form with a {' and a '.join(wanted)}. The page has instead: {page.controls()}.")
        form = fits[0]
        return form, form.button(button) if button else next(iter(form.buttons), None)

    def _visit(self, address, method="GET", body=None, kind=None, base=None, more=None):
        if not SITE:
            raise Stuck("The recipe sets no SITE_URL, so the robot does not know where the product is.")
        page = Page(urlsplit(address).path or "/")
        by_script = kind == "application/json"
        try:
            url = _here(address, base)
            for _ in range(11):
                if url is None:
                    page.trouble = f"leads away from the product, to {address[:100]}"
                    page.address = address
                    return page
                page.path, page.address = urlsplit(url).path, url
                headers = {
                    "User-Agent": "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0",
                    "Accept": "application/json" if by_script else "text/html,application/xhtml+xml,*/*;q=0.8",
                    "Accept-Language": "en",
                    "Accept-Encoding": "identity",
                    "Referer": base or url,
                    "Sec-Fetch-Site": "same-origin",
                    "Sec-Fetch-Mode": "cors" if by_script else "navigate",
                    **(more or {}),
                }
                if method not in ("GET", "HEAD"):
                    headers["Origin"] = SITE
                    headers["Content-Type"] = kind
                page.status, got, page.source = self._ask(method, url, body, headers)
                page.kind, page._html = got.get("Content-Type", "").lower(), None
                wait = got.get("Retry-After", "")
                page.wait = int(wait) if wait.isascii() and wait.isdigit() else None
                if page.status in (301, 302, 303, 307, 308) and got.get("Location"):
                    address = got["Location"]
                    if page.status < 307:
                        method, body = "GET", None
                elif page.status == 200 and "html" in page.kind and page.html.refresh:
                    address, method, body = page.html.refresh, "GET", None
                else:
                    return page
                base, url = url, _here(address, url)
            page.trouble = f"sends the browser from redirect to redirect without end (last at {page.path})"
        except TimeoutError:
            page.trouble = f"did not finish its answer at {page.path} within {ANSWER_SECS} seconds"
        except ConnectionRefusedError:
            page.trouble = f"does not answer at {page.path} (connection refused)"
        except (OSError, http.client.HTTPException, ValueError) as problem:
            page.trouble = f"gave a broken answer at {page.path} ({type(problem).__name__})"
        return page

    def _ask(self, method, url, body, headers):
        parts = urlsplit(url)
        sent = "; ".join(f"{n}={v}" for n, (v, where) in self.cookies.items() if parts.path.startswith(where))
        if sent:
            headers = {**headers, "Cookie": sent}
        status, got, text = _request(method, url, body, headers)
        for cookie in got.get_all("Set-Cookie") or []:
            self._take(cookie)
        return status, got, text

    def _take(self, set_cookie):
        first, *rest = set_cookie.split(";")
        name, _, value = first.strip().partition("=")
        notes = {k.strip().lower(): v.strip() for k, _, v in (part.partition("=") for part in rest)}
        gone = False
        try:
            if "max-age" in notes:
                gone = int(notes["max-age"]) <= 0
            elif "expires" in notes:
                gone = parsedate_to_datetime(notes["expires"]).timestamp() <= time.time()
        except (ValueError, TypeError, OverflowError):
            pass  # a browser ignores a date it cannot read
        if gone:
            self.cookies.pop(name, None)
        elif name:
            self.cookies[name] = (value, notes.get("path") or "/")
            if len(value) >= 8:
                hide(value, "cookie")


def _good(page, what, refused):
    if page.trouble:
        raise Wrong(f"{what}: the product {page.trouble}.")
    if page.status >= 500 or (page.status >= 400 and not refused):
        raise Wrong(f"{what}: {page.path} answered {page.status}; it says '{page.words()}'.")
    return page


def _here(address, base=None):
    """The address on the product, or None when it belongs to somebody else."""
    ours, parts = urlsplit(SITE), urlsplit(urljoin(base or SITE + "/", address))
    local = ("localhost", "127.0.0.1", "0.0.0.0", "::1")
    same = parts.hostname == ours.hostname or (parts.hostname in local and ours.hostname in local)
    if parts.scheme not in ("http", "https") or not same or parts.port != ours.port:
        return None
    path = quote(parts.path or "/", safe="/%:@!$&'()*+,;=~-._")
    return urlunsplit((ours.scheme, ours.netloc, path, quote(parts.query, safe="/?%:@!$&'()*+,;=~-._[]"), ""))


def _request(method, url, body, headers):
    parts = urlsplit(url)
    maker = http.client.HTTPSConnection if parts.scheme == "https" else http.client.HTTPConnection
    link = maker(parts.hostname, parts.port, timeout=ANSWER_SECS)
    try:
        link.request(method, (parts.path or "/") + (f"?{parts.query}" if parts.query else ""), body, headers)
        answer = link.getresponse()
        text, stop = b"", time.monotonic() + ANSWER_SECS
        while len(text) < BIGGEST_PAGE:
            piece = answer.read1(65536)
            if not piece:
                break
            text += piece
            if time.monotonic() > stop:
                raise TimeoutError
        return answer.status, answer.headers, text.decode("utf-8", "replace")
    finally:
        link.close()


def _typed(form, values):
    """What was typed into which field, for whoever has to find out why it was refused."""
    said = []
    for words, value in values.items():
        field = form.field(words)
        if not isinstance(value, bool):
            text = " ".join(_clean(value).split())
            said.append(f"'{field.title()[:40]}': '{text if len(text) <= 40 else text[:39] + '…'}'")
    return f" with {', '.join(said[:8])}" if said else ""


def _kind(field):
    return field.type, field.title().strip(" *:").lower()


def _fill(form, values, page, checked=True, typed=None):
    """What a person puts in each field, as (name, value) in the order of the page. `checked`: only
    what a browser would send. `typed`: what they typed before; a page that asks for it again gets it
    again."""
    chosen, picked, filled = {}, {}, []
    for words, value in values.items():
        field = form.field(words)
        if field.type == "radio":
            picked[field.name] = field if value is True else _one_of(form, field.name, str(value), page)
        else:
            chosen[id(field)] = value
    for field in form.fields:
        name = field.name or field.id
        value = chosen.get(id(field))
        if field.type in ("checkbox", "radio"):
            if field.type == "radio":
                on = picked[name] is field if name in picked else field.checked
            else:
                on = (field.checked or field.required) if value is None else bool(value)
            if not on:
                continue
            value = field.value or "on"
        elif field.type == "select":
            if value is not None:
                fits = [v for v, said in field.options if str(value) == v or re.search(str(value), said, re.I)]
                if not fits:
                    said = ", ".join(f"'{s}'" for _, s in field.options[:14])
                    raise Stuck(f"On {page.path} the choice '{field.title()}' has no option like '{value}'; it has {said}.")
                value = fits[0]
            else:
                value = field.value
        elif field.type == "file":
            continue
        elif value is None:
            value = field.value
            if field.required and not value:
                value = (typed or {}).get(_kind(field), "")
                if not value:
                    raise Stuck(
                        f"The form on {page.path} also needs '{field.title()}', which is not filled in and which the test "
                        f"does not type: whoever does only what the step says cannot send it."
                    )
                note(f"{page.path} asks for '{field.title()}' again")
        elif checked and (asks := field.refuses(str(value))):
            raise Refused(
                f"The field '{field.title()}' on {page.path} takes only {asks}, and the test typed '{value}'. No browser "
                f"sends that, so no customer can do it."
            )
        if name:
            filled.append((name, str(value)))
    return filled


def _one_of(form, name, words, page):
    """The radio button of the group `name` that is about `words`."""
    group = [f for f in form.fields if f.type == "radio" and f.name == name]
    for field in group:
        if field.value == words or field.is_about(words):
            return field
    said = ", ".join(f"'{f.label or f.value}'" for f in group)
    raise Stuck(f"On {page.path} none of the choices for '{name}' is like '{words}'; they are {said}.")


def _body(form, filled):
    if "multipart" not in form.enctype:
        return "application/x-www-form-urlencoded", urlencode(filled).encode()
    line = "----robot" + hashlib.sha256(f"{SEED}:line".encode()).hexdigest()[:16]
    rows = [f'--{line}\r\nContent-Disposition: form-data; name="{k}"\r\n\r\n{v}\r\n' for k, v in filled]
    return f"multipart/form-data; boundary={line}", ("".join(rows) + f"--{line}--\r\n").encode()


# ---- around the product ------------------------------------------------------------------------


def ask(method, url, data=None, headers=None):
    """Asks a stand-in, or a payment notice's receiver, directly: (status, data or text).

    `url` is the whole address. Bytes and text are sent as they are, everything else as JSON.
    """
    raw = data if data is None or isinstance(data, bytes) else data.encode() if isinstance(data, str) else json.dumps(data).encode()
    kind = {} if raw is None else {"Content-Type": "application/json"}
    try:
        status, _, text = _request(method, url, raw, {**kind, **(headers or {})})
    except (OSError, http.client.HTTPException) as problem:
        raise Wrong(f"{method} {urlsplit(url).path} got no answer ({type(problem).__name__}).") from None
    try:
        return status, json.loads(text)
    except ValueError:
        return status, text


def place(setting):
    """A place of the run's own at the service whose address is in `setting`, such as "PROXMOX_URL".

    Returns what the service says of it, as a dict. It waits for a free one. The run has it until it
    ends, and what is in it goes then. Without one the run says nothing about the product.
    """
    _asked.append(setting)
    # The product's settings may put a stand-in there, which gives no places.
    address = (os.environ.get(f"REAL_{setting}") or os.environ.get(setting, "")).rstrip("/")
    if not address:
        raise Later(f"`{setting}` is not set where the test runs")
    _makers.add(urlsplit(address).netloc)
    end = time.monotonic() + PLACE_SECS
    while True:
        wait = 5
        try:
            with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(f"{address}/.place", timeout=120) as answer:
                return json.load(answer)
        except urllib.error.HTTPError as problem:
            why = problem.read(2000).decode("utf-8", "replace")
            if problem.code != 503:
                raise Later(f"`{setting}` gives no place: {why}") from None
            wait = min(int(problem.headers.get("Retry-After") or wait), WAITS_FOR)
        except (OSError, http.client.HTTPException, ValueError) as problem:
            why = f"{type(problem).__name__}: {problem}"
        if time.monotonic() + wait > end:
            raise Later(f"`{setting}` gave no place for {PLACE_SECS} s: {why}")
        time.sleep(wait)


def restart():
    """Stops the whole product and starts it again with the data it has. Stand-ins go on."""
    script = os.environ.get("RESTART", "")
    if not script:
        raise Stuck("The test was started without a way to restart the product.")
    done = subprocess.run(["sh", script], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    if done.returncode != 0:
        why = done.stderr.decode("utf-8", "replace").strip()
        raise Wrong(f"The whole product was stopped and started again with its data, and did not come up: {why}")


def switch_off(name):
    """Stops one program of the product or one stand-in, by its name in the recipe. All others go on."""
    _switch("off", name)


def switch_on(name):
    """Starts a program or stand-in again that was switched off."""
    _switch("on", name)


def _switch(way, name):
    script = os.environ.get("RESTART", "")
    if not script:
        raise Stuck("The test was started without a way to switch a program on and off.")
    done = subprocess.run(
        ["sh", script, way, name], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE
    )
    why = done.stderr.decode("utf-8", "replace").strip()
    if done.returncode == 1:
        raise Wrong(f"`{name}` was switched off and on again, and did not come up: {why}")
    if done.returncode != 0:
        raise Unfit(f"`{name}` cannot be switched {way}: {why}")


def wait_until(true, secs, wrong):
    """Asks `true()` again and again until it holds. After `secs` seconds it is wrong, for the reason `wrong`."""
    end = time.monotonic() + secs
    while True:
        got = true()
        if got:
            return got
        if time.monotonic() > end:
            raise Wrong(f"{wrong() if callable(wrong) else wrong} (waited {secs} s)")
        time.sleep(0.5)


def run(*steps):
    """Carries the steps out in order and prints how each went; ends at the first that does not work.

    While the test itself is tried, `GO_ON_TO` names the step that has to notice what is wrong. An earlier one that
    notices it too does not end it then: what counts is whether that step would have."""
    go_on_to = int(os.environ.get("GO_ON_TO") or 0)
    first = None  # the earlier step that noticed it, and what it said
    for stream in (sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8", errors="replace")
    for n, step in enumerate(steps, 1):
        try:
            step()
        except Exception as problem:
            kinds = {Wrong: "wrong", Stuck: "stuck", Refused: "refused", Unfit: "unfit", Later: "later"}
            how = next((word for kind, word in kinds.items() if isinstance(problem, kind)), None)
            if how == "wrong" and n < go_on_to:
                first = first or (n, _clean(problem))
                continue
            _tell_talks(problem)
            if how is None and getattr(problem, "later", False):  # a machine could not be made
                how = "later"
            elif how == "later" and not _asked:
                how = "unfit"
                problem = (
                    f"the step gives up (\"{problem}\") although the test never asked `robot.place` for a machine, which "
                    "gives one in every run, also with the pretend product: take one there, and have no other way without"
                )
            if first and how in ("wrong", "refused", "unfit"):
                for earlier in range(first[0], n):
                    print(f"STEP {earlier} ok", flush=True)
            elif first and how == "later":
                n = first[0]
            elif first:
                why = problem if how else repr(problem)
                _ends_at(first, f"and then step {n} could not go on: {_clean(why)}")
            if how is None:
                raise
            print(f"STEP {n} {how} {_clean(problem)}", flush=True)
            sys.exit(1)
        if first and n >= go_on_to:
            _ends_at(first, f"and step {n} says that all is well")
        if not first:
            print(f"STEP {n} ok", flush=True)
    sys.exit(0)


def _ends_at(first, then):
    """Ends the test at the step that noticed something first, with what the step that had to made of it."""
    _tell_talks(first[1])
    print(f"STEP {first[0]} wrong {first[1]} ({then})", flush=True)
    sys.exit(1)
