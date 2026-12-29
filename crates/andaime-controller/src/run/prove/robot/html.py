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
