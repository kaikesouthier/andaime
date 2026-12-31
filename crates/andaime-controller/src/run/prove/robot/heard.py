# ---- what the product asked outside services, and what they answered ----------------------------

_mine = []  # what the test itself asked of somebody else than the product: when, how and where
_begun = _since = time.time()  # when the test began, and the step that is carried out
HEARD_TALKS = 12
HEARD_OF_ONE = 5  # so many of each stand-in are told of a test whose steps all work
HEARD_CHARS = 4500  # of all of them together
HEARD_EACH = 1200


def _heard():
    """What the stand-ins noted of this run: all talks, oldest first, each with the name of the stand-in."""
    folder, talks = os.path.join(os.path.dirname(os.environ.get("PROOF") or "-/-"), "heard"), []
    for name in os.listdir(folder) if os.path.isdir(folder) else []:
        with open(os.path.join(folder, name), encoding="utf-8", errors="replace") as file:
            for line in file:
                if line.endswith("\n"):
                    talks.append((name.removesuffix(".old"), json.loads(line)))
    return sorted(talks, key=lambda talk: talk[1]["at"])


def _by_the_product(talks, since):
    """Those `since` then that the test did not begin itself. What is asked again counts once, with its last answer."""
    mine, asked = list(_mine), {}
    for name, talk in talks:
        way = (talk["method"], talk["path"])
        own = next((m for m in mine if m[1:] == way and -0.5 < talk["at"] - m[0] < 2 * ANSWER_SECS), None)
        if own:
            mine.remove(own)
        elif talk["at"] >= since and "/_test/" not in talk["path"]:
            asked.pop((name, *way), None)
            asked[(name, *way)] = talk
    return list(asked.items())


def _told(way, talk, most):
    name, method, path = way
    sent = _gist(talk["sent"], keys=30, most=most)
    back = _gist(talk["back"], "html" in talk["kind"], keys=30, most=most)
    text = f"{name}: {method} {path}{' with ' + sent if sent else ''} -> {talk['status']}{': ' + back if back else ''}"
    return _clean(text, most)


def _tell_all_heard():
    """What each stand-in was asked, where all steps work: the machine tries them once more without one of them, and says
    this if they work all the same."""
    talks = _heard()
    asked = _by_the_product(talks, _begun)
    for name in sorted({name for name, _ in talks}):
        own = [one for one in asked if one[0][0] == name][-HEARD_OF_ONE:]
        for one in own:
            print("HEARD " + _told(*one, 300), flush=True)
        if not own:
            print(f"HEARD {name}: nothing", flush=True)


def _tell_heard():
    """No builder sees a stand-in, but what an outside service answers they have to know."""
    talks = _heard()
    asked = _by_the_product(talks, _since)[-HEARD_TALKS:]
    if talks and not asked:
        names = ", ".join(sorted({name for name, _ in talks}))
        print(f"HEARD nothing: during this step the product asked none of {names}", flush=True)
    told = [_told(*one, HEARD_EACH) for one in asked]
    room = HEARD_EACH
    while sum(min(len(text), room) for text in told) > HEARD_CHARS:
        room = room * 3 // 4
    for text in told:
        print("HEARD " + (text if len(text) <= room else text[:room] + "..."), flush=True)


def _helps(tell):
    """Tells what only helps: whatever goes wrong with it, the test goes on."""
    try:
        tell()
    except Exception as problem:
        print(f"HEARD nothing that can be read ({type(problem).__name__})", flush=True)
