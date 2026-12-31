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

    def speaks_of(self, what):
        """Whether it is about the thing `what`, such as an id: that stands in one of its fields, its address or its words."""
        whole = re.compile(r"(?<![\w-])" + re.escape(what) + r"(?![\w-])", re.I)
        said = [unquote(self.action), self.around, *(f.value for f in self.fields)]
        said += [part for button in self.buttons for part in button if part]
        return any(whole.search(text) for text in said)

    def sends(self):
        """Where it goes and what goes along unseen, without what is only for the browser: that tells like forms apart."""
        unseen = [(f.name, f.value) for f in self.fields if f.type == "hidden" and not SECRET.search(f.name)]
        return [("the address", self.action), *((n, v) for n, v in unseen if not re.search("csrf|nonce", n, re.I))]
