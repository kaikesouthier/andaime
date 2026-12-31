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
programs that it started with `subprocess` printed, into a file or a pipe: the lines nearest to what is wrong. And
so is what the product asked the stand-ins during that step and what they answered, if these are made with
`http.server`; what is asked of them below `/_test/` is left out.

A page may have the same button many times, such as one in each row of a list. Say which is meant:
`ana.press(page, "remove", of=mod_id)`. Without `of` it is the first that fits.

How long a program takes, and how much memory: `ran = measure([tool, site], secs=60)` runs it to its end and gives
`ran.secs`, `ran.peak_mb`, `ran.code`, `ran.out` and `ran.err`, with all the programs it starts. What one holds that goes
on running says `holds_mb(pid)`. Do not read that yourself: of a program that has ended `/proc` says nothing any more, and
`RUSAGE_CHILDREN` gives the most that any program before it took.

To see what happens after days: `later(days=15)`. The product starts again, and for it, its stand-ins and this test it is
15 days later. Never ask the product for an address that makes something older: no real product has one.

What a browser would not send, `send` does not send either: an e-mail field takes only an address, and a
field that asks for 8 characters no 7. Then the test is wrong, not the product, and the machine has it
mended. To try what a browser would stop, say `refused=True`.
"""

import hashlib
import http.client
import json
import mimetypes
import os
import re
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from email.utils import parsedate_to_datetime
from html.parser import HTMLParser
from urllib.parse import quote, unquote, urlencode, urljoin, urlsplit, urlunsplit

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
