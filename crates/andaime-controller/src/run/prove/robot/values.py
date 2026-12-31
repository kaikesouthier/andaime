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


def _clean(text, most=700):
    """One line, at most `most` characters, without a value of this run. A short one (a rate of 5, a code of four
    digits) is hidden where it stands for itself: taken out of 0.501 s or of a word, it hides what happened."""
    text = str(text)
    for value in sorted(_hidden, key=len, reverse=True):
        for form in {value, quote(value), quote(value, safe="")}:
            form = re.escape(form)
            if len(value) < 6:
                form = rf"(?<![^\W_])(?<!\d\.){form}(?![^\W_]|\.\d)"
            text = re.sub(form, lambda _, v=value: _hidden[v], text, flags=re.I)
    text = " ".join("".join(c if c.isprintable() else " " for c in text).split())
    return text if len(text) <= most else text[: most - 3] + "..."


def note(text):
    """Tells the owner something. No builder reads it."""
    print("NOTE " + _clean(text), flush=True)
