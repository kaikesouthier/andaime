class Words(str):
    """What is searched as a whole and told in short: in a message only its beginning stands."""

    most = 160

    def __str__(self):
        return self[:] if len(self) <= self.most else self[: self.most].rstrip() + "..."

    def __format__(self, spec):
        return format(str(self), spec)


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
        """What a person reads here besides the menu, or the message inside a JSON answer. A message that names it says
        only the first `most` characters."""
        if "json" in self.kind:
            data = self.json
            while isinstance(data, dict):
                data = next((data[k] for k in ("error", "message", "detail", "data", "code") if data.get(k)), "")
            text = str(data or self.source)
        else:
            text = _line(self.html.main) or self.text
        words = Words(" ".join(text.split()))
        words.most = most
        return words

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
