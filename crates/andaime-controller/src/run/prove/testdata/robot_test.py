"""What the robot customer reads on a page and how it fills in a form."""

import io
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
import unittest.mock
import urllib.request
from contextlib import redirect_stdout
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qsl

seen = []
PAGES = {
    "/": '<title>Shop</title><nav><a href="/buy"><span>Buy</span> now</a> <a href="//elsewhere.example/x">Partner</a></nav>'
    "<script>var a = '<a href=\"/no\">Hidden</a>';</script><main>Wel<b>come</b> ana&#64;example.com</main>",
    "/long": "<nav>Menu</nav><main>" + "Status active. " * 20 + "Certificate valid until May</main>",
    "/buy": """<form action="/search"><input name="q" aria-label="Search"><button>Search</button></form>
      <form method="post" action="/order" enctype="{enctype}"><input type="hidden" name="csrf" value="c7">
      <label>Amount * <input name="amount" required></label>
      <label for="p">Place</label><select id="p" name="place"><option value="nl">Netherlands<option value="br" >Brazil</select>
      <label><input type="checkbox" name="terms" value="yes"> I accept the rules</label>
      <label><input type="checkbox" name="news" checked> Tell me news</label>
      <label><input type="radio" name="pay" value="card" checked> Card</label>
      <label><input type="radio" name="pay" value="btc"> Bitcoin</label>
      <label>Remarks <textarea name="remarks"></textarea></label>
      <button name="do" value="save">Save</button><button name="do" value="order">Order</button></form>""",
    "/script": '<label for="e">E-mail</label><input id="e"><button>Send it</button>',
    "/strict": '<form method="post" action="/order"><label>Name <input name="n"></label><label>Phone <input name="p" '
    "required></label><button>Go</button></form>",
    "/join": """<form method="post" action="/order">{fields}<button>Join</button></form>""",
    "/mods": '<form method="post" action="/order"><input type="hidden" name="csrf" value="a1"><input type="hidden" '
    'name="mod" value="lib"><button>Remove</button></form><form method="post" action="/order"><input type="hidden" '
    'name="csrf" value="b2"><input type="hidden" name="mod" value="lib-two"><button>Remove</button></form>'
    '<form method="post" action="/mods/lib%203/off"><b>Third</b><button>Remove</button></form>',
    "/code": '<form method="post" action="/order"><label>It: <input type="email" name="email" required></label>'
    '<label>Code <input name="code"></label><button>Go</button></form>',
}


class Shop(BaseHTTPRequestHandler):
    enctype = ""
    busy = 0

    def log_message(self, *_):
        pass

    def reply(self, status, body="", kind="text/html", **headers):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        for name, value in headers.items():
            for one in value if isinstance(value, list) else [value]:
                self.send_header(name.replace("_", "-"), one)
        self.end_headers()
        self.wfile.write(body.encode())

    def do_GET(self):
        seen.append((self.path, self.headers.get("Cookie", "")))
        if self.path == "/in":
            self.reply(302, Location="/", Set_Cookie=["sid=0123456789abcdef; Path=/; HttpOnly", "old=1; Path=/"])
        elif self.path == "/out":
            self.reply(302, Location="/", Set_Cookie=["sid=; Path=/; Max-Age=0"])
        elif self.path == "/loop":
            self.reply(302, Location="/loop")
        elif self.path == "/away":
            self.reply(302, Location="https://pay.example/checkout/9")
        elif self.path == "/keys":
            keys = [{"id": n, "token": "abc"} for n in (1, 2, 3)]
            self.reply(200, json.dumps({"data": {"ssh_keys": keys}}), kind="application/json")
        elif self.path in PAGES:
            self.reply(200, PAGES[self.path].replace("{enctype}", Shop.enctype))
        else:
            self.reply(500 if self.path == "/broken" else 404, "<main>No such page</main>")

    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"])).decode()
        if Shop.busy:
            Shop.busy -= 1
            self.reply(429, "slow down", Retry_After="1")
            return
        seen.append((self.path, self.headers["Content-Type"], body))
        self.reply(422, '{"error": {"message": "Too little"}}', kind="application/json")


server = ThreadingHTTPServer(("127.0.0.1", 0), Shop)
os.environ.update(SITE_URL=f"http://127.0.0.1:{server.server_port}", SEED="s1")
threading.Thread(target=server.serve_forever, daemon=True).start()

import robot  # noqa: E402  (it reads where the product is when it is imported)
from robot import Browser, Refused, Stuck, Unfit, Wrong  # noqa: E402

FILLED = [
    ("csrf", "c7"),
    ("amount", "25"),
    ("place", "br"),
    ("terms", "yes"),
    ("news", "on"),
    ("pay", "btc"),
    ("remarks", ""),
    ("do", "order"),
]


class RobotTest(unittest.TestCase):
    def setUp(self):
        self.me = Browser()
        seen.clear()
        robot._talks.clear()
        robot._ran.clear()
        Shop.enctype, Shop.busy = "", 0

    def order(self, **more):
        values = {"amount": 25, "place": "brazil", "accept": True, "bitcoin": True}
        return self.me.send(self.me.open("/buy"), values, button="order", refused=True, **more)

    def test_reads_what_a_person_reads(self):
        page = self.me.open("/")
        self.assertTrue(page.shows("welcome") and page.shows("ana@example.com") and page.shows("Buy now"))
        self.assertFalse(page.shows("Hidden") or page.shows("Shop"))
        self.assertEqual(page.words(), "Welcome ana@example.com")
        self.assertEqual(self.me.follow(page, "^buy now$").path, "/buy")

    def test_searches_the_whole_page_and_tells_its_beginning(self):
        # Seen live: a test searched `page.words()` for a certificate, got the first 160 characters, and ten builders
        # worked on a product that showed it further down.
        words = self.me.open("/long").words()
        self.assertTrue("Certificate valid until May" in words and robot.re.search("until may$", words.lower()))
        self.assertEqual(f"it says '{words}'", "it says '" + ("Status active. " * 11)[:160] + "...'")
        self.assertEqual(f"{self.me.open('/long').words(13)}", "Status active...")
        self.assertIn("a page that says 'Status active. ", robot._talks[-1].told())

    def test_fills_a_form_in_as_a_browser_would(self):
        page = self.order()
        self.assertEqual((page.status, page.words()), (422, "Too little"))
        path, kind, body = seen[-1]
        self.assertEqual((path, kind), ("/order", "application/x-www-form-urlencoded"))
        self.assertEqual(parse_qsl(body, keep_blank_values=True), FILLED)
        Shop.enctype = "multipart/form-data"
        self.order()
        self.assertIn("multipart/form-data; boundary=", seen[-1][1])
        self.assertIn('name="amount"\r\n\r\n25\r\n', seen[-1][2])
        self.me.send(self.me.open("/buy"), {"amount": 1, "^pay$": "card"}, button="save", refused=True)
        self.assertIn('name="pay"\r\n\r\ncard\r\n', seen[-1][2])
        with self.assertRaisesRegex(Stuck, "'pay' is like 'gold'; they are 'Card', 'Bitcoin'"):
            self.me.send(self.me.open("/buy"), {"amount": 1, "^pay$": "gold"}, button="save")
        found = self.me.send(self.me.open("/buy"), {"search": "a b"}, refused=True)
        self.assertEqual((found.path, seen[-1][0]), ("/search", "/search?q=a+b"))

    def test_waits_when_it_is_asked_to_and_takes_a_refusal_only_when_told(self):
        Shop.busy = 1
        with redirect_stdout(io.StringIO()) as said:
            self.assertEqual(self.order().status, 422)
        self.assertIn("NOTE", said.getvalue())
        with self.assertRaisesRegex(Wrong, "422.*Too little"):
            self.me.send(self.me.open("/buy"), {"amount": 1}, button="order")

    def test_says_what_is_there_when_it_cannot_go_on(self):
        with self.assertRaisesRegex(Stuck, "link like 'sell'.*links 'Buy now', 'Partner'"):
            self.me.follow(self.me.open("/"), "sell")
        with self.assertRaisesRegex(Stuck, "field like 'colour'.*fields .*'Amount \\*'.*buttons 'Search', 'Save'"):
            self.me.send(self.me.open("/buy"), {"colour": "red"})
        with self.assertRaisesRegex(Stuck, "no option like 'france'.*'Netherlands', 'Brazil'"):
            self.me.send(self.me.open("/buy"), {"amount": 1, "place": "france"}, button="order")
        with self.assertRaisesRegex(Stuck, "also needs 'Phone'"):
            self.me.send(self.me.open("/strict"), {"name": "Ana"})
        with self.assertRaisesRegex(Stuck, "until a script runs"):
            self.me.send(self.me.open("/script"), {"e-?mail": "a@example.com"})
        self.me.send(self.me.open("/script"), {"e-?mail": "a@example.com"}, api="/api/letters", refused=True)
        self.assertEqual(seen[-1], ("/api/letters", "application/json", '{"e": "a@example.com"}'))

    def test_presses_the_button_of_the_one_that_is_meant(self):
        page = self.me.open("/mods")
        for of, sent in (("lib-two", "csrf=b2&mod=lib-two"), (page.html.forms[1], "csrf=b2&mod=lib-two"), ("lib", "csrf=a1&mod=lib")):
            self.me.press(page, "remove", of=of, refused=True)
            self.assertEqual(seen[-1][2], sent)
            self.assertNotIn("the first of", robot._talks[-1].told())
        for of in ("lib 3", "third"):
            self.me.press(page, "remove", of=of, refused=True)
            self.assertEqual(seen[-1][0], "/mods/lib%203/off")
        with self.assertRaisesRegex(Stuck, "a button like 'remove' and a word 'two' in a field, its address or its text"):
            self.me.press(page, "remove", of="two")
        # Whoever does not say it gets the first, and reads that there were others.
        self.me.press(page, "remove", refused=True)
        self.assertIn(
            "mod=lib (the first of 3 forms on /mods that fit; others have mod=lib-two; the address=/mods/lib%203/off) -> 422",
            robot._talks[-1].told(),
        )
        self.me.open("/mods")
        self.assertNotIn("the first of", robot._talks[-1].told())

    def join(self, field, value, form='<form method="post" action="/order">', **more):
        PAGES["/join"] = f"{form}<label>It {field}</label><button>Join</button></form>"
        return self.me.send(self.me.open("/join"), {"it": value}, **more)

    def test_sends_nothing_a_browser_would_stop(self):
        for field, value, asks in (
            ('<input type="email" name="i" required>', "ana-3f", "an e-mail address"),
            ('<input type="email" name="i">', "ana@", "an e-mail address"),
            ('<input name="i" required>', "", "something"),
            ('<input type="password" name="i" minlength="8">', "short", "at least 8 characters"),
            ('<input name="i" maxlength="3">', "long", "at most 3 characters"),
            ('<input name="i" pattern="[A-Z]{2}">', "xy", r"what fits the pattern \[A-Z\]"),
            ('<input type="number" name="i">', "ten", "a number"),
            ('<input type="number" name="i" min="5" max="9">', 4, "at least 5"),
            ('<input type="number" name="i" min="5" max="9">', 10, "at most 9"),
            ('<input type="date" name="i">', "24.12.2026", "a date as"),
            ('<input type="url" name="i">', "example.com", "a whole address"),
        ):
            with self.assertRaisesRegex(Refused, f"'It' on /join takes only {asks}"):
                self.join(field, value)
        self.assertFalse([s for s in seen if s[0] == "/order"], "none of it was sent")
        # What a test tries on purpose, and what the form itself does not have checked, goes out.
        wrong = '<input type="email" name="i" required>'
        self.assertEqual(self.join(wrong, "ana-3f", refused=True).status, 422)
        self.assertEqual(seen[-1][2], "i=ana-3f")
        with self.assertRaisesRegex(Wrong, "422"):
            self.join(wrong, "ana-3f", form='<form method="post" action="/order" novalidate>')

    def test_types_what_the_field_asks_for_and_says_what_it_typed(self):
        secret = robot.fresh("the password", 12)
        for field, value, shown in (
            ('<input type="email" name="i" required>', "ana.b+c@mail.example.com", "ana.b+c@mail.example.com"),
            ('<input type="email" name="i">', "ana@localhost", "ana@localhost"),
            ('<input type="password" name="i" minlength="8" maxlength="20">', f"Pw!{secret}", "Pw!<the password>"),
            ('<input name="i" pattern="(?<bad">', "anything", "anything"),
            ('<input type="number" name="i" min="5" max="x">', 7.5, "7.5"),
            ('<input type="date" name="i">', "2026-12-24", "2026-12-24"),
            ('<input type="url" name="i">', "https://example.com/a", "https://example.com/a"),
            ('<textarea name="i"></textarea>', "x" * 60, "x" * 39 + "…"),
        ):
            with self.assertRaises(Wrong) as refused:
                self.join(field, value)
            said = robot._clean(refused.exception)
            self.assertIn(f"Sending the form 'Join' on /join with 'It': '{shown}': /order answered 422", said)

    def test_says_what_the_page_did_not_mark_as_needed(self):
        with self.assertRaises(Wrong) as refused:
            self.me.send(self.me.open("/buy"), {"amount": "5"}, button="Order")
        self.assertIn(
            "it says 'Too little'. Left empty, as the page does not mark it as needed: 'I accept the rules', "
            "'Remarks'. If the product takes the form only with it, the page has to say so (`required`)",
            str(refused.exception),
        )
        with self.assertRaises(Wrong) as refused:
            self.me.send(self.me.open("/buy"), {"accept": True, "amount": "5", "remarks": "none"}, button="Order")
        self.assertNotIn("Left empty", str(refused.exception))

    def test_types_again_what_a_page_asks_for_again(self):
        again, code, mail = Browser().open("/code"), {"code": "123456"}, '<input type="email" name="i">'
        with self.assertRaisesRegex(Stuck, "also needs 'It:', which is not filled in"):
            self.me.send(again, code)
        self.join(mail, "typed-wrong@example.com", refused=True)
        with self.assertRaises(Stuck):
            self.me.send(again, code)
        with self.assertRaises(Wrong):  # the shop refuses every order; it was typed all the same
            self.join(mail, "ana@example.com")
        self.me.send(again, code, refused=True)
        self.assertEqual(seen[-1][2], "email=ana%40example.com&code=123456")
        with self.assertRaises(Stuck):  # another person never typed it
            self.me.copy().send(again, code)

    def test_keeps_cookies_and_lets_them_go(self):
        self.me.open("/in")
        self.assertEqual(seen[-1], ("/", "sid=0123456789abcdef; old=1"))
        thief = self.me.copy()
        self.me.open("/out")
        self.assertEqual(seen[-1], ("/", "old=1"))
        thief.open("/")
        self.assertIn("sid=", seen[-1][1])
        self.assertEqual(robot._clean("got sid 0123456789abcdef"), "got sid <cookie>")

    def test_a_broken_product_is_wrong_and_another_site_is_not_visited(self):
        for path, why in [
            ("/broken", "answered 500"),
            ("/nothing", "answered 404"),
            ("/loop", "without end"),
            ("/away", "leads away from the product, to https://pay.example/checkout/9"),
        ]:
            with self.assertRaisesRegex(Wrong, why):
                self.me.open(path)

    def test_values_are_new_in_every_run_and_never_printed(self):
        first, robot.SEED = robot.fresh("ana"), "s2"
        second = robot.fresh("ana")
        self.assertNotEqual(first, second)
        self.assertEqual(second, robot.fresh("ana"))
        self.assertTrue(all(5 <= robot.number(str(n), 5, 7) <= 7 for n in range(30)))
        self.assertEqual(robot._clean(f"it says {second.upper()}\nand more"), "it says <ana> and more")

    def test_a_short_value_is_hidden_where_it_stands_for_itself(self):
        robot.hide(5, "rate")
        robot.hide("7731", "code")
        self.assertEqual(
            robot._clean("rate 5, 5/s and '5' but 0.501s, 125 ms, 5.0 and id5; code=7731, a77310b"),
            "rate <rate>, <rate>/s and '<rate>' but 0.501s, 125 ms, 5.0 and id5; code=<code>, a77310b",
        )

    def test_a_password_is_one_that_the_usual_rules_let_through(self):
        for what in ("pass", "pw", "ana password", "user-pw", "a17crdpw", "ana passphrase 2", "senha"):
            word = robot.fresh(what)
            self.assertRegex(word, r"^(?=.*[A-Z])(?=.*[a-z])(?=.*\d)(?=.*[^A-Za-z0-9]).{16,40}$", what)
            self.assertEqual(word, robot.fresh(what))
        for what in ("ana", "passenger", "compass point", "power", "pwned"):
            self.assertRegex(robot.fresh(what), r"^[0-9a-f]{10}$", what)
        self.assertRegex(robot.fresh("ana password", 12), r"^[0-9a-f]{12}$", "its length was asked for")

    def test_ends_at_the_first_step_that_does_not_work(self):
        def bad():
            raise Wrong("no\nroom")

        def good():
            pass

        for steps, code, lines in [
            ((good, bad, bad), 1, "STEP 1 ok\nSTEP 2 wrong no room\n"),
            ((good,), 0, "STEP 1 ok\n"),
        ]:
            out = io.TextIOWrapper(io.BytesIO(), newline="\n")
            with redirect_stdout(out), self.assertRaises(SystemExit) as end:
                robot.run(*steps)
            out.seek(0)
            self.assertEqual((end.exception.code, out.read()), (code, lines))

    def ends(self, *steps):
        out = io.TextIOWrapper(io.BytesIO(), newline="\n")
        with redirect_stdout(out), self.assertRaises(SystemExit):
            robot.run(*steps)
        out.seek(0)
        return out.read().splitlines()

    def test_goes_on_to_the_step_that_has_to_notice_a_fault(self):
        def bad(why):
            def step():
                raise Wrong(why)

            return step

        def good():
            pass

        def cannot():
            raise robot.Stuck("no button")

        def falls():
            return {}["id"]

        def unfit():
            raise robot.Unfit("no such thing")

        def refuses():
            raise robot.Refused("only digits")

        for steps, lines in [
            ((good, bad("one"), good, bad("two"), bad("three")), ["STEP 1 ok", "STEP 2 ok", "STEP 3 ok", "STEP 4 wrong two"]),
            ((good, good, good, bad("two")), ["STEP 1 ok", "STEP 2 ok", "STEP 3 ok", "STEP 4 wrong two"]),
            ((good, good, good, good), ["STEP 1 ok", "STEP 2 ok", "STEP 3 ok", "STEP 4 ok"]),
            ((good, bad("one"), good, good), ["STEP 1 ok", "STEP 2 wrong one (and step 4 says that all is well)"]),
            (
                (good, bad("one"), cannot, bad("two")),
                ["STEP 1 ok", "STEP 2 wrong one (and then step 3 could not go on: no button)"],
            ),
            ((bad("one"), good, good, falls), ["STEP 1 wrong one (and then step 4 could not go on: KeyError('id'))"]),
            ((good, cannot, bad("two"), good), ["STEP 1 ok", "STEP 2 stuck no button"]),
            ((good, bad("one"), unfit, good), ["STEP 1 ok", "STEP 2 ok", "STEP 3 unfit no such thing"]),
            ((good, bad("one"), refuses, good), ["STEP 1 ok", "STEP 2 ok", "STEP 3 refused only digits"]),
        ]:
            with unittest.mock.patch.dict(os.environ, {"GO_ON_TO": "4"}):
                self.assertEqual(self.ends(*steps), lines)
        self.assertEqual(self.ends(bad("one"), bad("two")), ["STEP 1 wrong one"], "a product is judged as always")

    def test_says_what_was_asked_and_what_came_back(self):
        site = robot.SITE

        def looks_in_the_wrong_place():
            key = robot.fresh("key name")
            self.me.open("/buy")
            with urllib.request.urlopen(f"{site}/keys") as got:
                self.assertEqual(len(json.load(got)["data"]["ssh_keys"]), 3, "it is read as if nobody listened")
            for _ in range(3):
                robot.ask("POST", f"{site}/order", {"name": key, "password": "geheim", "public_key": "k" * 80})
            raise Wrong("the key is not there")

        self.assertEqual(
            self.ends(looks_in_the_wrong_place),
            [
                "WENT GET /buy -> 200: a page that says 'Search Amount * Place Netherlands Brazil I accept the rules "
                "Tell me news Card Bitcoin Remarks Save Order'",
                'WENT GET /keys -> 200: {"data": {"ssh_keys": [{"id": 1, "token": "..."}, {"id": 2, "token": "..."}, '
                '"and 1 more"]}}',
                'WENT POST /order with {"name": "<key name>", "password": "...", "public_key": "' + "k" * 40 + '..."} '
                '-> 422: {"error": {"message": "Too little"}}',
                "STEP 1 wrong the key is not there",
            ],
        )

    def test_says_what_the_programs_printed_that_it_started(self):
        # Seen live: the test wanted `stays empty`, the program said it otherwise, and builder and writer each held
        # the other's part for wrong all night, for nobody saw what was printed.
        told = "".join(f"Warning: page /p{n} has no title\\n" for n in range(80)) + "Critical: /empty has no words\\n"
        told += "".join(f"Info: /p{n} is slow\\n" for n in range(80)) + "Done: 161 findings\\n"
        checks, fails = f"print('{told}', end='')", "import sys; sys.exit('no such site')"

        def reads_a_report():
            with tempfile.TemporaryFile() as lost, open(os.path.join(folder, "out.txt"), "wb") as out:
                subprocess.run([sys.executable, "-c", "print('unseen')"], stdout=lost)
                subprocess.run([sys.executable, "-c", "print('unseen, and'); raise SystemExit(3)"], stdout=lost)
                subprocess.run([sys.executable, "-c", "pass"], capture_output=True)
                subprocess.Popen([sys.executable, "-c", checks], stdout=out, stderr=subprocess.STDOUT).wait()
            subprocess.run([sys.executable, "-c", fails, "--password", "geheim"], capture_output=True, text=True)
            raise Wrong("The report names no page that stays empty: '/empty' is not in it.")

        with tempfile.TemporaryDirectory() as folder:
            said = self.ends(reads_a_report)
        self.assertEqual(said.pop(), "STEP 1 wrong The report names no page that stays empty: '/empty' is not in it.")
        heads = [n for n, line in enumerate(said) if line.startswith("WENT ran `")]
        self.assertEqual([said[n].rsplit("`: ", 1)[1] for n in heads], [
            "ended with exit code 3",
            "ended with exit code 0, printed nothing",
            "ended with exit code 1, printed 1 lines",
            "ended with exit code 0, printed 162 lines, of them",
        ])
        self.assertTrue("--password ...`" in said[heads[2]] and said[heads[2] + 1] == "WENT | no such site", said)
        shown = said[heads[3] + 1 :]
        self.assertIn("WENT | Critical: /empty has no words", shown)
        self.assertEqual(shown[-1], "WENT | Done: 161 findings")
        self.assertEqual(sum(line.startswith("WENT | ") for line in said), robot.LINES)

    def test_what_a_program_said_before_its_time_was_over_is_kept(self):
        slow = "import time; print('begins with /a', flush=True); time.sleep(60)"

        def waits():
            try:
                subprocess.run([sys.executable, "-c", slow], capture_output=True, timeout=5)
            except subprocess.TimeoutExpired:
                raise Wrong("It did not stop within 5 s.") from None

        *_, head, line, _ = self.ends(waits)
        self.assertRegex(head, r"ended with exit code -?\d+, printed 1 lines$")
        self.assertEqual(line, "WENT | begins with /a")

    def test_watches_a_program_however_its_command_is_given(self):
        words = [sys.executable, "-c", "print(1)"]
        text = f'"{sys.executable}" -c "print(1)"'
        ours = [*words, "/run/restart.sh"]
        for restart, command, watched in [
            ("", words, 1), ("", text, 1), ("", Path(sys.executable), 1), ("", ours, 1),
            ("/run/restart.sh", words, 1), ("/run/restart.sh", text, 1), ("/run/restart.sh", Path(sys.executable), 1),
            ("/run/restart.sh", ours, 0),
        ]:
            robot._ran.clear()
            with unittest.mock.patch.dict(os.environ, RESTART=restart):
                subprocess.run(command, shell=command is text, input=b"", capture_output=True)
            self.assertEqual(len(robot._ran), watched, (restart, command))

    def test_what_opens_a_door_is_not_printed(self):
        for text, told in [
            ('{"code": "123456", "mfa_token": "ab", "n": null}', '{"code": "...", "mfa_token": "...", "n": null}'),
            ('{"error": {"code": "invalid_code"}}', '{"error": {"code": "invalid_code"}}'),
            ("email=ana&password=geheim&totp_code=12", "email=ana&password=...&totp_code=..."),
            ("", ""),
        ]:
            self.assertEqual(robot._gist(text), told)

    def test_says_it_when_nobody_answers_or_another_program_does(self):
        def asks_two():
            for n in range(9):
                self.me.open(f"/script?{n}", refused=True)
            with unittest.mock.patch.object(robot, "SITE", "http://127.0.0.1:1"):
                robot.ask("GET", f"{robot_site}/in")
                robot.ask("GET", "http://127.0.0.1:1/health")

        robot_site = robot.SITE
        *_, other, silent, last = said = self.ends(asks_two)
        self.assertEqual(len(said), robot.TALKS + 1)
        self.assertRegex(other, r"^WENT GET 127\.0\.0\.1:\d+/in -> 302 to /, sets the cookies sid, old$")
        self.assertEqual(silent, "WENT GET /health -> no answer")
        self.assertRegex(last, "^STEP 1 wrong GET /health got no answer")

    def test_says_whose_fault_it_is_when_a_program_does_not_switch(self):
        with self.assertRaisesRegex(Stuck, "without a way"):
            robot.switch_off("backend")
        with tempfile.NamedTemporaryFile("w", suffix=".sh") as script:
            script.write('echo "$1 $2 failed" >&2; case $2 in good) exit 0;; late) exit 1;; esac; exit 3\n')
            script.flush()
            with unittest.mock.patch.dict(os.environ, RESTART=script.name):
                robot.switch_off("good")
                with self.assertRaisesRegex(Wrong, "did not come up: on late failed"):
                    robot.switch_on("late")
                with self.assertRaisesRegex(Unfit, "cannot be switched off: off nobody failed"):
                    robot.switch_off("nobody")

    def test_takes_a_place_and_says_nothing_of_the_product_without_one(self):
        said = iter([(503, {"Retry-After": "0"}, "{}"), (200, {}, '{"place": 2, "ids": "1-9"}'), (404, {}, "no")])

        class Service(BaseHTTPRequestHandler):
            def do_GET(self):
                code, headers, text = next(said)
                self.send_response(code)
                for name, value in headers.items():
                    self.send_header(name, value)
                self.end_headers()
                self.wfile.write(text.encode())

            def log_message(self, *_):
                pass

        service = ThreadingHTTPServer(("127.0.0.1", 0), Service)
        threading.Thread(target=service.serve_forever, daemon=True).start()
        here = f"http://127.0.0.1:{service.server_port}/box"
        with unittest.mock.patch.dict(os.environ, BOX_URL=here):
            self.assertEqual(robot.place("BOX_URL"), {"place": 2, "ids": "1-9"})
            self.assertEqual(self.ends(lambda: robot.place("BOX_URL")), ["STEP 1 later `BOX_URL` gives no place: no"])
        service.shutdown()
        self.assertEqual(self.ends(lambda: robot.place("BOX_URL"))[-1][:29], "STEP 1 later `BOX_URL` is not")

        class NoMachine(Exception):
            later = True

        def makes():
            raise NoMachine("the disk is full")

        self.assertEqual(self.ends(makes)[-1], "STEP 1 later the disk is full")

    def test_a_step_does_not_give_up_for_want_of_a_machine_nobody_asked_for(self):
        def gives_up():
            raise robot.Later("needs a real server")

        with unittest.mock.patch.object(robot, "_asked", []):
            self.assertRegex(self.ends(gives_up)[-1], r'^STEP 1 unfit the step gives up \("needs a real server"\) although')
        with unittest.mock.patch.object(robot, "_asked", ["BOX_URL"]):
            self.assertEqual(self.ends(gives_up)[-1], "STEP 1 later needs a real server")

    def test_waits_for_what_takes_a_moment(self):
        turns = iter([None, "", "there"])
        self.assertEqual(robot.wait_until(lambda: next(turns), 5, "never"), "there")
        with self.assertRaisesRegex(Wrong, "it stayed away .waited 0 s."):
            robot.wait_until(lambda: False, 0, lambda: "it stayed away")


if __name__ == "__main__":
    unittest.main()
