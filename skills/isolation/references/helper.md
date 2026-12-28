# A helper with root rights and a fixed list of actions

For the case that a web app or a guest must cause something that needs root: start a VM, set a limit, add a firewall rule. The app stays without rights. The helper is a small program of its own that knows only these actions.

## The request says what, never how
Good: `{"action": "stop", "tenant": 17}`. Bad: a path, a unit name, a command, an option, file content. The helper builds all of these from the number.

Plan for the day the web app is taken over. Then every action can be called with every allowed value. Write next to each action the worst that comes of it. Is that too much, change the action: "delete" becomes "stop and mark", and the helper deletes marked guests after seven days by itself.

```python
#!/usr/bin/python3 -I
# /usr/local/libexec/guest-helper, owner root, mode 0755. One request per connection.
import json, os, socket, struct, subprocess, sys

CALLER = 990                     # user number of the web app; not 0
SOCKET = "/run/guest-helper.sock"
CTL = "/usr/bin/systemctl"

def unit(r):
    n = r["tenant"]
    if type(n) is not int or not 1 <= n <= 99999:      # True is no int here
        raise ValueError("tenant")
    return f"guest@{n}.service"

ACTIONS = {                      # worst case: every guest is started or stopped
    "start": lambda r: [CTL, "start", unit(r)],
    "stop": lambda r: [CTL, "stop", unit(r)],
}

def command(uid, raw):           # no side effects, so the tests call this directly
    if uid != CALLER:
        raise ValueError("caller")
    r = json.loads(raw)
    if type(r) is not dict or set(r) != {"action", "tenant"} or type(r["action"]) is not str:
        raise ValueError("shape")
    if r["action"] not in ACTIONS:
        raise ValueError("action")
    return ACTIONS[r["action"]](r)

def serve(conn):
    conn.settimeout(5)
    _, uid, _ = struct.unpack("iII", conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    raw = b""
    try:
        while not raw.endswith(b"\n") and len(raw) <= 1000 and (part := conn.recv(1001)):
            raw += part
        argv = command(uid, raw[:1001])
        code = subprocess.run(argv, env={"PATH": "/usr/bin"}, stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL, timeout=60).returncode
        print("done", uid, argv, code, file=sys.stderr, flush=True)
        reply = {"ok": code == 0}
    except Exception as e:
        print("not done", uid, repr(raw[:200]), repr(e), file=sys.stderr, flush=True)
        reply = {"ok": False}    # the reason goes to the log, not to the caller
    conn.sendall(json.dumps(reply).encode() + b"\n")

if __name__ == "__main__":
    old = os.umask(0o177)
    server = socket.socket(socket.AF_UNIX)
    if os.path.exists(SOCKET):
        os.unlink(SOCKET)
    server.bind(SOCKET)
    os.umask(old)
    os.chown(SOCKET, CALLER, -1)
    server.listen(16)
    while True:
        conn, _ = server.accept()
        with conn:
            try:
                serve(conn)
            except OSError as e:
                print("lost", e, file=sys.stderr, flush=True)
```
It serves one request after the other. That is on purpose: two changes to one guest never overlap. If actions take minutes, queue them and answer at once.

## Traps
- **Paths a tenant can write to.** Between a check and the use, the tenant swaps a folder for a link, and root writes to `/etc`. No `chown -R`, `cp`, `tar` or `rm -rf` as root in there. Do that work as the tenant: `subprocess.run(argv, user=uid, group=gid, extra_groups=[])`. If it must be root: `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` (Linux 5.6 or later; glibc has a function for it only from 2.43, 2026, before that use `syscall`).
- **The program itself.** The helper, every file it loads and every folder above belong to root and nobody else may write there: `namei -l /usr/local/libexec/guest-helper`. For Python `-I` in the first line, else modules may come from the environment.
- **sudo instead of a socket.** `*` in the arguments also matches spaces: a rule for `/bin/cat /var/log/messages*` allows `/bin/cat /var/log/messages /etc/shadow`. Allow one own script with a checked number, for example `^[0-9]{1,5}$` (sudo 1.9.10 or later). No editor, pager, `tar`, `find` or `git`: they start other programs.
- **Who is calling.** Root in a container without user namespaces arrives as user 0. Do not accept 0, and never mount the socket into a guest.
- **The Docker socket is no helper.** Who can write to it is root on the host. A proxy that filters its paths must also check the body of "create": the mounts are in there.
- The check in the web app does not replace the one here. The app decides whether this customer may act on this guest; the helper cannot know that, so say it in the design.

## Proof
Unit tests on `command`: each good action gives exactly the expected list; and each of these raises: wrong user, no JSON, a list, an unknown action, `"17"`, `"17; id"`, `-1`, `0`, `100000`, `true`, `1.0`, a missing field, an extra field.

On the running helper, as the web app's user and once as `nobody`:
```sh
ask() { printf '%s\n' "$1" | timeout 10 nc -U /run/guest-helper.sock; }
ask '{"action":"stop","tenant":17}'            # control: works for the app, "Permission denied" for nobody
ask '{"action":"stop","tenant":"../17"}'       # {"ok": false}, and a line in the log
head -c 1000000 /dev/zero | timeout 10 nc -U /run/guest-helper.sock    # refused, next request works
```
Then as the app's user try the direct way: `systemctl stop guest@17`, `sudo -n -l`, `docker ps`, write to the helper's file. All four must fail, or the helper is only a detour.

Sources: man7.org (unix.7, openat2.2), the NEWS file of glibc 2.43, sudo.ws/docs/man/sudoers.man, docs.docker.com/engine/security, docs.python.org/3/library/subprocess.html.
