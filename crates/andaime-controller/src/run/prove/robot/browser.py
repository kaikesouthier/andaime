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

    def send(self, page, values, button=None, api=None, refused=False, of=None):
        """Fills in the form that has the fields named by `values` and presses its button.

        `values`: {pattern of a field's label or name: what to type}. A checkbox takes True or
        False; one that is needed (`required`) and not named here gets ticked, so to send the form without it give False and
        `refused=True`. A choice (a list or radio buttons) takes the words of the one that is meant. A file field takes
        (name, content), or the path of a file that is there; it goes with all other fields of the form, also those nobody
        sees. `button`: a pattern, when the page has several such forms or the form several buttons. `of`: which one, when
        several fit, such as one in each row of a list: a word that stands in a field of it (also one that nobody sees), in
        its address or between its tags, or the form itself, one of `page.html.forms`. `api`: where the page's script sends
        it, as JSON, when the form has no method of its own; give it only if that address is part of what the builders are
        told.
        """
        form, pressed, aside = self._form(page, values, button, of)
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
        files = any(isinstance(value, _File) for _, value in filled)
        if files and plain and (form.method == "get" or "multipart" not in form.enctype):
            raise Stuck(
                f"{what}: a browser sends only the name of the file and nothing of what is in it. The form needs "
                f"method=\"post\" and enctype=\"multipart/form-data\"."
            )
        for again in (True, False):
            _aside[:] = [aside] if aside else []
            if not plain and files:
                got = self._visit(api, "POST", *reversed(_body(form, filled)), page.address)
            elif not plain:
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
        return _good(got, what + _typed(form, values), refused, _left_empty(form, values))

    def press(self, page, words, api=None, refused=False, of=None):
        """Presses a button that needs nothing filled in, such as 'Log out' or 'Delete'. `of`: which one, as in `send`."""
        return self.send(page, {}, button=words, api=api, refused=refused, of=of)

    def call(self, method, address, data=None, headers=None, refused=False):
        """A request a program of the customer sends, such as to a public API. `data` goes as JSON."""
        body = None if data is None else json.dumps(data).encode()
        got = self._visit(address, method, body, "application/json", None, headers)
        return _good(got, f"{method} {urlsplit(address).path}", refused)

    def _form(self, page, values, button, of):
        forms = [of] if isinstance(of, Form) else [*page.html.forms, page.html.loose]
        if of is not None and not isinstance(of, Form):
            exactly = [f for f in forms if any(field.value == str(of) for field in f.fields)]
            forms = exactly or [f for f in forms if f.speaks_of(str(of))]
        fits = [f for f in forms if all(f.field(words) for words in values) and (button is None or f.button(button))]
        if button is not None and not fits:
            # A button that stands beside its form, or one a script gives its meaning.
            fits = [f for f in forms if values and all(f.field(words) for words in values)]
        if not fits:
            wanted = [f"field like '{w}'" for w in values] + ([f"button like '{button}'"] if button else [])
            wanted += [f"word '{of}' in a field, its address or its text"] if isinstance(of, str) else []
            raise Stuck(f"Looked on {page.path} for a form with a {' and a '.join(wanted)}. The page has instead: {page.controls()}.")
        form, aside = fits[0], ""
        others = [f.sends() for f in fits[1:] if f.sends() != form.sends()]
        if others:
            told = [", ".join(f"{n}={v}" for n, v in other if (n, v) not in form.sends())[:80] for other in others[:3]]
            told = "; ".join(t for t in told if t)
            aside = f" (the first of {len(others) + 1} forms on {page.path} that fit{told and f'; others have {told}'})"
        return form, form.button(button) if button else next(iter(form.buttons), None), aside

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


def _good(page, what, refused, left=""):
    if page.trouble:
        raise Wrong(f"{what}: the product {page.trouble}.")
    if page.status >= 500 or (page.status >= 400 and not refused):
        why = left if page.status in (400, 409, 422) else ""
        raise Wrong(f"{what}: {page.path} answered {page.status}; it says '{page.words()}'.{why}")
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
