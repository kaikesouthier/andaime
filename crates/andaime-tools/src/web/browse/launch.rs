//! The script that starts Chromium where the agent's commands run.

/// Starts Chromium with the DevTools protocol on its descriptors 3 and 4, which are this
/// script's standard input and output, in a fresh profile under `/tmp` that is removed when it
/// exits. With Xvfb it runs as a normal, headed browser on a virtual screen; without, in
/// Chromium's own headless mode.
///
/// - `--no-sandbox`: Chromium's sandbox needs user namespaces (Docker's default seccomp profile
///   refuses them) or a setuid helper (`no-new-privileges` refuses that). The container is the
///   sandbox instead: no capabilities, no new privileges, a read-only root, limits on memory
///   and processes, its own network, and a user of its own that cannot touch the agent's files.
/// - `--disable-blink-features=AutomationControlled`: attached over the DevTools protocol,
///   Chromium sets the automation flag sites read (`navigator.webdriver`); Codado turns that
///   one flag off, and so does this, with no user-agent override, no fingerprint spoofing and
///   no other stealth patch. `--enable-automation` is left out (it shows an automation infobar
///   and sets the flag too).
/// - `--enable-unsafe-swiftshader --use-gl=angle --use-angle=swiftshader`: without a GPU,
///   recent Chromium refuses WebGL contexts and its GPU process can exit during start-up;
///   software rendering (SwiftShader through ANGLE) gives the page a real WebGL context and a
///   stable browser in the container.
/// - The proxy of the agent's network, when it has one, so the egress profile applies.
/// - A managed policy in the sandbox image allows session-only cookies (needed by bot checks;
///   the profile is fresh per call and deleted after), and turns off passwords, autofill and
///   downloads.
pub(in crate::web) const HELPER: &str = r#"set -u
b=
for c in chromium chromium-browser google-chrome; do
  if command -v "$c" >/dev/null 2>&1; then b=$(command -v "$c"); break; fi
done
if [ -z "$b" ]; then echo "andaime-browse: no chromium" >&2; exit 3; fi
d=$(mktemp -d /tmp/andaime-browse.XXXXXX) || exit 4
x=
w=
y=
cleanup() {
  if [ -n "$y" ]; then kill "$y" 2>/dev/null; fi
  if [ -n "$w" ]; then kill "$w" 2>/dev/null; fi
  if [ -n "$x" ]; then kill "$x" 2>/dev/null; fi
  rm -rf "$d"
}
trap cleanup EXIT
trap 'exit 143' TERM INT
export HOME="$d" XDG_CONFIG_HOME="$d/config" XDG_CACHE_HOME="$d/cache"
mode=--headless=new
if command -v Xvfb >/dev/null 2>&1 && mkfifo "$d/display"; then
  Xvfb -displayfd 5 -screen 0 1920x1080x24 -nolisten tcp -ac -terminate 5>"$d/display" >/dev/null 2>&1 &
  x=$!
  n=$(head -n 1 "$d/display")
  if [ -n "$n" ]; then
    export DISPLAY=":$n"
    mode=
  fi
fi
set -- --no-sandbox --disable-blink-features=AutomationControlled --enable-unsafe-swiftshader \
  --use-gl=angle --use-angle=swiftshader \
  --no-first-run --no-default-browser-check \
  --disable-dev-shm-usage --disable-gpu-compositing --password-store=basic --disable-sync \
  --disable-background-networking --disable-component-update --disable-default-apps \
  --disable-breakpad --mute-audio --window-size=1920,1080 \
  --disable-background-timer-throttling --disable-backgrounding-occluded-windows \
  --disable-features=Translate,MediaRouter,OptimizationHints,AcceptCHFrame,BackForwardCache,InterestCohort \
  --no-service-autorun --disable-search-engine-choice-screen \
  --user-data-dir="$d/profile" --remote-debugging-pipe
p=${HTTPS_PROXY:-${https_proxy:-}}
case "$p" in
  *@*)
    # An authenticated proxy: a local relay adds the Proxy-Authorization header from the URL in
    # the environment (never in a command line, so no password appears in /proc), and Chromium
    # talks to the relay on loopback without credentials. One relay per browser call.
    cat > "$d/relay.py" <<'PYEOF'
import asyncio, base64, os, secrets, sys, urllib.parse

raw = os.environ.get("HTTPS_PROXY") or os.environ.get("https_proxy") or ""
u = urllib.parse.urlsplit(raw)
UP_HOST = u.hostname or "127.0.0.1"
UP_PORT = u.port or 8080
USER = urllib.parse.unquote(u.username) if u.username is not None else None
PASS = urllib.parse.unquote(u.password or "")

def auth_for(user):
    if user is None:
        return ""
    cred = (user + ":" + PASS).encode()
    return "Proxy-Authorization: Basic " + base64.b64encode(cred).decode() + "\r\n"

AUTH = auth_for(USER)
CURRENT = [AUTH]

def auth_variants():
    # The first try is the session token already in use (so every connection of the browser
    # call leaves by the same exit). If the proxy answers a failed tunnel (a dead exit node),
    # a sticky session URL (`...-sid-<token>-ttl-...`) gets new tokens; the one that works is
    # kept for the rest of the call.
    yield CURRENT[0]
    if CURRENT[0] == AUTH and USER and "-sid-" in USER:
        head, rest = USER.split("-sid-", 1)
        cut = rest.find("-ttl-")
        if cut > 0:
            tail = rest[cut:]
            for _ in range(6):
                yield auth_for(head + "-sid-an" + secrets.token_hex(8) + tail)

async def pipe(reader, writer):
    try:
        while True:
            data = await reader.read(65536)
            if not data:
                break
            writer.write(data)
            await writer.drain()
    except Exception:
        pass
    finally:
        try:
            writer.close()
        except Exception:
            pass

async def handle(cr, cw):
    try:
        head = await asyncio.wait_for(cr.readuntil(b"\r\n\r\n"), 15)
        lines = head.split(b"\r\n")
        first = lines[0].decode("latin1")
        parts = first.split(" ")
        method = parts[0] if parts else ""
        target = parts[1] if len(parts) > 1 else ""
        ur = uw = None
        if method.upper() == "CONNECT":
            for auth in auth_variants():
                try:
                    ur, uw = await asyncio.open_connection(UP_HOST, UP_PORT)
                    req = ("CONNECT " + target + " HTTP/1.1\r\nHost: " + target + "\r\n" + auth +
                           "Proxy-Connection: Keep-Alive\r\n\r\n").encode("latin1")
                    uw.write(req)
                    await uw.drain()
                    resp = await asyncio.wait_for(ur.readuntil(b"\r\n\r\n"), 20)
                except Exception:
                    if uw is not None:
                        uw.close()
                    ur = uw = None
                    continue
                if resp.startswith(b"HTTP/1.1 200") or resp.startswith(b"HTTP/1.0 200"):
                    CURRENT[0] = auth
                    break
                uw.close()
                ur = uw = None
            if uw is None:
                cw.write(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                await cw.drain()
                cw.close()
                return
            cw.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            await cw.drain()
        elif target.startswith("http://"):
            ur, uw = await asyncio.open_connection(UP_HOST, UP_PORT)
            rest = b"\r\n".join(
                l for l in lines[1:] if not l.lower().startswith(b"proxy-authorization:")
            )
            uw.write(lines[0] + b"\r\n" + CURRENT[0].encode("latin1") + rest)
            await uw.drain()
        else:
            cw.write(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            await cw.drain()
            cw.close()
            return
        await asyncio.gather(pipe(cr, uw), pipe(ur, cw))
    except Exception:
        try:
            cw.close()
        except Exception:
            pass

async def main():
    path = sys.argv[1]
    srv = await asyncio.start_server(handle, "127.0.0.1", 0)
    port = srv.sockets[0].getsockname()[1]
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        f.write(str(port))
    os.replace(tmp, path)
    async with srv:
        await srv.serve_forever()

asyncio.run(main())
PYEOF
    python3 "$d/relay.py" "$d/relay.port" >/dev/null 2>&1 &
    y=$!
    i=0
    while [ ! -s "$d/relay.port" ] && [ "$i" -lt 60 ]; do sleep 0.05; i=$((i+1)); done
    r=$(cat "$d/relay.port" 2>/dev/null || true)
    if [ -n "$r" ]; then set -- "$@" --proxy-server="127.0.0.1:$r"; fi
    ;;
  ?*)
    # No credentials: host:port (the scheme is dropped; Chromium takes only host:port here).
    p=${p#*://}
    p=${p##*@}
    set -- "$@" --proxy-server="$p"
    ;;
esac
if [ -n "$mode" ]; then set -- "$@" "$mode"; fi
"$b" "$@" about:blank 3<&0 4>&1 </dev/null >&2
"#;
