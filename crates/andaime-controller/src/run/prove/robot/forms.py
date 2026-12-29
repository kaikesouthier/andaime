def _typed(form, values):
    """What was typed into which field, for whoever has to find out why it was refused."""
    said = []
    for words, value in values.items():
        field = form.field(words)
        if not isinstance(value, bool):
            text = " ".join(_clean(value[0] if isinstance(value, tuple) else value).split())
            said.append(f"'{field.title()[:40]}': '{text if len(text) <= 40 else text[:39] + '…'}'")
    return f" with {', '.join(said[:8])}" if said else ""


def _left_empty(form, values):
    """What nobody filled in because the page does not say that it is needed, for whoever has to find out why it was
    refused."""
    given = [id(form.field(words)) for words in values]
    asked = [f for f in form.fields if f.type in (*TYPED, "number", "checkbox") and id(f) not in given and not f.required]
    left = [f"'{f.title()[:60]}'" for f in asked if not (f.checked if f.type == "checkbox" else f.value)]
    if not left:
        return ""
    return (
        f" Left empty, as the page does not mark it as needed: {', '.join(left[:6])}. If the product takes the form only with "
        f"it, the page has to say so (`required`): no browser stops a visitor otherwise."
    )


def _kind(field):
    return field.type, field.title().strip(" *:").lower()


class _File:
    """What a form sends of a file: its name, its kind and what is in it."""

    def __init__(self, field, given):
        try:
            self.name, content = given if isinstance(given, tuple) else (os.path.basename(given), _read(given))
            self.content = content.encode() if isinstance(content, str) else bytes(content)
        except (OSError, TypeError, ValueError):
            raise Unfit(
                f"'{field.title()}' takes a file: give (name, content), or the path of a file that is there."
            ) from None
        self.kind = mimetypes.guess_type(self.name)[0] or "application/octet-stream"


def _read(path):
    with open(path, "rb") as file:
        return file.read()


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
            if name and value is not None:
                filled.append((name, _File(field, value)))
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
    if "multipart" not in form.enctype and not any(isinstance(value, _File) for _, value in filled):
        return "application/x-www-form-urlencoded", urlencode(filled).encode()
    line = "----robot" + hashlib.sha256(f"{SEED}:line".encode()).hexdigest()[:16]
    body = b"".join(f"--{line}\r\n".encode() + _part(name, value) + b"\r\n" for name, value in filled)
    return f"multipart/form-data; boundary={line}", body + f"--{line}--\r\n".encode()


def _part(name, value):
    head = f'Content-Disposition: form-data; name="{name}"'
    if not isinstance(value, _File):
        return f"{head}\r\n\r\n{value}".encode()
    called = value.name.replace('"', "%22").replace("\r", "%0D").replace("\n", "%0A")
    return f'{head}; filename="{called}"\r\nContent-Type: {value.kind}\r\n\r\n'.encode() + value.content
