# ---- around the product ------------------------------------------------------------------------


def ask(method, url, data=None, headers=None):
    """Asks a stand-in, or a payment notice's receiver, directly: (status, data or text).

    `url` is the whole address. Bytes and text are sent as they are, everything else as JSON.
    """
    raw = data if data is None or isinstance(data, bytes) else data.encode() if isinstance(data, str) else json.dumps(data).encode()
    kind = {} if raw is None else {"Content-Type": "application/json"}
    try:
        status, _, text = _request(method, url, raw, {**kind, **(headers or {})})
    except (OSError, http.client.HTTPException) as problem:
        raise Wrong(f"{method} {urlsplit(url).path} got no answer ({type(problem).__name__}).") from None
    try:
        return status, json.loads(text)
    except ValueError:
        return status, text


def place(setting):
    """A place of the run's own at the service whose address is in `setting`, such as "PROXMOX_URL".

    Returns what the service says of it, as a dict. It waits for a free one. The run has it until it
    ends, and what is in it goes then. Without one the run says nothing about the product.
    """
    _asked.append(setting)
    # The product's settings may put a stand-in there, which gives no places.
    address = (os.environ.get(f"REAL_{setting}") or os.environ.get(setting, "")).rstrip("/")
    if not address:
        raise Later(f"`{setting}` is not set where the test runs")
    _makers.add(urlsplit(address).netloc)
    end = time.monotonic() + PLACE_SECS
    while True:
        wait = 5
        try:
            with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(f"{address}/.place", timeout=120) as answer:
                return json.load(answer)
        except urllib.error.HTTPError as problem:
            why = problem.read(2000).decode("utf-8", "replace")
            if problem.code != 503:
                raise Later(f"`{setting}` gives no place: {why}") from None
            wait = min(int(problem.headers.get("Retry-After") or wait), WAITS_FOR)
        except (OSError, http.client.HTTPException, ValueError) as problem:
            why = f"{type(problem).__name__}: {problem}"
        if time.monotonic() + wait > end:
            raise Later(f"`{setting}` gave no place for {PLACE_SECS} s: {why}")
        time.sleep(wait)


def restart():
    """Stops the whole product and starts it again with the data it has. Stand-ins go on."""
    script = os.environ.get("RESTART", "")
    if not script:
        raise Stuck("The test was started without a way to restart the product.")
    done = subprocess.run(["sh", script], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    if done.returncode != 0:
        why = done.stderr.decode("utf-8", "replace").strip()
        raise Wrong(f"The whole product was stopped and started again with its data, and did not come up: {why}")


def switch_off(name):
    """Stops one program of the product or one stand-in, by its name in the recipe. All others go on."""
    _switch("off", name)


def switch_on(name):
    """Starts a program or stand-in again that was switched off."""
    _switch("on", name)


def _switch(way, name):
    script = os.environ.get("RESTART", "")
    if not script:
        raise Stuck("The test was started without a way to switch a program on and off.")
    done = subprocess.run(
        ["sh", script, way, name], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE
    )
    why = done.stderr.decode("utf-8", "replace").strip()
    if done.returncode == 1:
        raise Wrong(f"`{name}` was switched off and on again, and did not come up: {why}")
    if done.returncode != 0:
        raise Unfit(f"`{name}` cannot be switched {way}: {why}")


def wait_until(true, secs, wrong):
    """Asks `true()` again and again until it holds. After `secs` seconds it is wrong, for the reason `wrong`."""
    end = time.monotonic() + secs
    while True:
        got = true()
        if got:
            return got
        if time.monotonic() > end:
            raise Wrong(f"{wrong() if callable(wrong) else wrong} (waited {secs} s)")
        time.sleep(0.5)
