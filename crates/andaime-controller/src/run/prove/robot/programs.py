_ran = []  # the programs the test started last, oldest first
RAN = 4
LINES = 14  # so many lines of all they printed are told
PRINTED = 400_000  # so many bytes of it are looked at


class _Ran:
    """A program the test started, with the words of its command."""

    def __init__(self, process, words, out, err):
        words = words if len(words) == 1 else [os.path.basename(words[0]), *words[1:]]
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


def _words(command):
    """The words of a command, however it was given: as one text, as a path or as a list."""
    words = [command] if isinstance(command, (str, bytes, os.PathLike)) else list(command)
    return [os.fsdecode(w) if isinstance(w, (bytes, os.PathLike)) else str(w) for w in words]


def _watch():
    """Keeps the last programs that are started, and what they print where the test itself reads it."""
    begin, talk = subprocess.Popen.__init__, subprocess.Popen.communicate

    def starts(self, args, *more, **named):
        self.ran = None
        begin(self, args, *more, **named)
        try:
            words, restart = _words(args), os.environ.get("RESTART")
            if restart and any(restart in word for word in words):
                return  # the machine's own, which starts the product again
            out, err = named.get("stdout"), named.get("stderr")
            self.ran = _Ran(self, words, out, None if err is out else err)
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
    _helps(_tell_heard)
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
