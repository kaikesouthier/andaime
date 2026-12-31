def later(days=0, hours=0, minutes=0):
    """Lets so much time go by at once, and starts the whole product again with the data it has.

    The product, its stand-ins, which go on running, and this test all see the later time, and what was written before
    is so much older. Whoever was signed in may have to sign in again, as after any such time. What the product does at
    an hour of its own, such as 3 at night, it does not do because that hour was passed over: move the clock to a minute
    before it, and wait.
    """
    clock, by = os.environ.get("CLOCK", ""), round((days * 1440 + hours * 60 + minutes) * 60 * 10**9)
    if by <= 0:
        raise Unfit("`later` has to let some time go by, such as `later(days=15)`.")
    if not clock:
        raise Stuck("The test was started without a clock that can be moved.")
    with open(clock, "r+b") as file:
        moves = [move for move in struct.iter_unpack("=qq", file.read()) if move[0]]
        file.seek(16 * len(moves))
        file.write(struct.pack("=qq", time.time_ns() - sum(by for _, by in moves), by))
    restart()
    folder = os.path.join(os.path.dirname(clock), "pid")
    for name in sorted(os.listdir(folder)) if os.path.isdir(folder) else []:
        if name.endswith(".end"):
            continue
        with open(os.path.join(folder, name), encoding="ascii") as file:
            family = _family(int(file.read() or 0))
        if any("CLOCK=" + clock in _reads(pid, "environ").split("\0") and "clock.so" not in _reads(pid, "maps") for pid in family):
            raise Stuck(f"The clock cannot be moved for `{name}`: it asks for the time past the C library, as Go programs do.")
