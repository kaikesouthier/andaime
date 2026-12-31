def run(*steps):
    """Carries the steps out in order and prints how each went; ends at the first that does not work.

    While the test itself is tried, `GO_ON_TO` names the step that has to notice what is wrong. An earlier one that
    notices it too does not end it then: what counts is whether that step would have."""
    global _since
    go_on_to = int(os.environ.get("GO_ON_TO") or 0)
    first = None  # the earlier step that noticed it, and what it said
    for stream in (sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8", errors="replace")
    for n, step in enumerate(steps, 1):
        _since = time.time()
        try:
            step()
        except Exception as problem:
            kinds = {Wrong: "wrong", Stuck: "stuck", Refused: "refused", Unfit: "unfit", Later: "later"}
            how = next((word for kind, word in kinds.items() if isinstance(problem, kind)), None)
            if how == "wrong" and n < go_on_to:
                first = first or (n, _clean(problem))
                continue
            _tell_talks(problem)
            if how is None and getattr(problem, "later", False):  # a machine could not be made
                how = "later"
            elif how == "later" and not _asked:
                how = "unfit"
                problem = (
                    f"the step gives up (\"{problem}\") although the test never asked `robot.place` for a machine, which "
                    "gives one in every run, also with the pretend product: take one there, and have no other way without"
                )
            if first and how in ("wrong", "refused", "unfit"):
                for earlier in range(first[0], n):
                    print(f"STEP {earlier} ok", flush=True)
            elif first and how == "later":
                n = first[0]
            elif first:
                why = problem if how else repr(problem)
                _ends_at(first, f"and then step {n} could not go on: {_clean(why)}")
            if how is None:
                raise
            print(f"STEP {n} {how} {_clean(problem)}", flush=True)
            sys.exit(1)
        if first and n >= go_on_to:
            _ends_at(first, f"and step {n} says that all is well")
        if not first:
            print(f"STEP {n} ok", flush=True)
    _helps(_tell_all_heard)
    sys.exit(0)


def _ends_at(first, then):
    """Ends the test at the step that noticed something first, with what the step that had to made of it."""
    _tell_talks(first[1])
    print(f"STEP {first[0]} wrong {first[1]} ({then})", flush=True)
    sys.exit(1)
