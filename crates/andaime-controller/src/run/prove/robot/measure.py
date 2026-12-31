LOOKS_EVERY = 0.03  # so often is looked at how much memory a program holds, in seconds


class Measured:
    """What a program took that ran to its end: `code`, `out`, `err`, and `secs`, how long it ran."""

    def __init__(self, what, code, out, err, secs, peak):
        self.what, self.code, self.out, self.err, self.secs, self._peak = what, code, out, err, secs, peak

    @property
    def peak_mb(self):
        """The most memory that it and the programs it started held at one time."""
        if not self._peak:
            raise Stuck(f"How much memory `{self.what}` took could not be seen here.")
        return self._peak / 1024


def measure(command, secs, **more):
    """Runs a program to its end, which has to come within `secs` seconds. `more` goes to `subprocess.Popen`."""
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        began = time.monotonic()
        child = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=out, stderr=err, **more)
        peak, late = 0, False
        try:
            while child.poll() is None and not late:
                now, most = _held(child.pid)
                peak = max(peak, now, most)
                late = time.monotonic() - began > secs
                try:
                    child.wait(LOOKS_EVERY)
                except subprocess.TimeoutExpired:
                    pass
            took = time.monotonic() - began
        finally:
            _end(child)
        texts = []
        for file in (out, err):
            file.seek(0)
            texts.append(file.read().decode("utf-8", "replace"))
    if child.ran:
        child.ran.heard, child.ran.kept = [text for text in texts if text], True
    what = _words(command)[0]
    if late:
        raise Wrong(f"`{os.path.basename(what)}` did not end within {secs} s.")
    return Measured(os.path.basename(what), child.returncode, *texts, took, peak)


def holds_mb(pid):
    """The memory that the program `pid`, which goes on running, and those it started hold now."""
    now, _ = _held(pid)
    if not now:
        raise Stuck(f"How much memory the program {pid} holds could not be seen: it runs no more, or not here.")
    return now / 1024


def _held(first):
    """What `first` and all programs under it hold now, and the most that one of them ever held, in kB."""
    held = [_memory(pid) for pid in _family(first)]
    return sum(now for now, _ in held), max((most for _, most in held), default=0)


def _family(first):
    """`first` and all that it started, and what these started."""
    above = {}
    for pid in os.listdir("/proc") if os.path.isdir("/proc") else []:
        # The name of a program stands in brackets and may hold anything.
        stat = _reads(pid, "stat").rpartition(")")[2].split() if pid.isdigit() else []
        if len(stat) > 1:
            above[int(pid)] = int(stat[1])
    family, more = set(), {first} & above.keys()
    while more:
        family |= more
        more = {pid for pid, parent in above.items() if parent in family} - family
    return family


def _memory(pid):
    """What one program holds now, and the most it ever held. What it shares with others counts for each in part."""
    status = _reads(pid, "status")
    return _kb(_reads(pid, "smaps_rollup"), "Pss") or _kb(status, "VmRSS"), _kb(status, "VmHWM")


def _reads(pid, name):
    try:
        with open(f"/proc/{pid}/{name}", encoding="utf-8", errors="replace") as file:
            return file.read()
    except OSError:
        return ""  # it has ended meanwhile, or is somebody else's


def _kb(text, name):
    found = re.search(rf"^{name}:\s+(\d+) kB", text, re.M)
    return int(found[1]) if found else 0


def _end(child):
    """Ends a program that still runs, with all it started."""
    if child.poll() is not None:
        return
    family = _family(child.pid)
    child.kill()
    for pid in family - {child.pid}:
        try:
            os.kill(pid, 9)
        except OSError:
            pass  # it has ended by itself
    child.wait()
