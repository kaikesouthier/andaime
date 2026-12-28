"""Makes real servers on a Proxmox VE for a test, and uses them. Python 3 and ssh, nothing else.

    import proxmox_server as pve

    place = pve.place()                                  # or robot.place("PROXMOX_URL") in the test of an outcome
    box = pve.server(place, "debian-13", cores=2, memory_mb=4096, disk_gb=20)
    box.put(".", "/root/product")                        # a folder or a file, without .git
    done = box.run("cd /root/product && sh install.sh", secs=600)
    print(done.returncode, done.stdout, done.stderr)     # one that fails is no error here: look at it
    box.wait_for(443, secs=60)                           # until a port answers from outside
    box.restart()                                        # as with `reboot`; box.power_cut() pulls the plug
    print(box.address, box.seconds)                      # its public address, and what each step took

All of it has to happen in one command: when that ends, the place and every server in it are removed.
A second server is `pve.server(place, "ubuntu-24.04")`; both reach each other by `address`. `pve.NoServer`: no server could be made or reached, which says nothing about the product.

By hand, from the root of the checkout:

    python3 proxmox_server.py debian-13 'sh install.sh'  # copies the checkout, runs it, prints what came of it
"""

import io
import ipaddress
import json
import os
import shlex
import socket
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

# The templates with cloud-init by their id: whoever sets the service up gives theirs these. The pool and the
# router are found out: a copy of this file with those of another place made servers that nobody could reach.
IMAGES = {"debian-13": 8013, "ubuntu-24.04": 8024}

READY_SECS = 180  # so long a new server has until ssh answers
SKIPPED = {".git", "node_modules", "target", "__pycache__", ".venv"}

_open = urllib.request.build_opener(urllib.request.ProxyHandler({})).open
_node = []


class NoServer(Exception):
    """No server could be made or reached. It says nothing about the product, and is tried again later."""

    later = True


def _base():
    # In the test of an outcome the product's settings may put a stand-in at PROXMOX_URL.
    base = (os.environ.get("REAL_PROXMOX_URL") or os.environ.get("PROXMOX_URL", "")).rstrip("/")
    if not base:
        raise NoServer("PROXMOX_URL is not set here")
    return base


def place(secs=300):
    """A place of this command's own: ids and addresses nobody else uses. Asked again, it is the same."""
    end = time.monotonic() + secs
    while True:
        try:
            with _open(f"{_base()}/.place", timeout=120) as answer:
                return json.load(answer)
        except urllib.error.HTTPError as problem:
            why = problem.read(2000).decode("utf-8", "replace")
            if problem.code != 503 or time.monotonic() > end:
                raise NoServer(f"no place: {why}") from None
        except OSError as problem:
            if time.monotonic() > end:
                raise NoServer(f"no place: {problem}") from None
        time.sleep(5)


def api(method, path, **fields):
    """Asks the Proxmox: `api("GET", "version")`. What it starts is waited for."""
    body = urllib.parse.urlencode(fields).encode() if method in ("POST", "PUT") else None
    request = urllib.request.Request(f"{_base()}/api2/json/{path}", body, method=method)
    for turn in range(4):
        try:
            with _open(request, timeout=120) as answer:
                data = json.load(answer).get("data")
            break
        except urllib.error.HTTPError as problem:
            why = f"{method} {path}: {problem.code} {problem.reason} {problem.read(1500).decode('utf-8', 'replace')}"
            # Two that copy the same image at once wait for each other.
            if turn == 3 or problem.code < 500 or "exist" in why:
                raise NoServer(why) from None
        except OSError as problem:
            if turn == 3:
                raise NoServer(f"{method} {path}: {problem}") from None
        time.sleep(3)
    if isinstance(data, str) and data.startswith("UPID:"):
        _wait(data, path)
    return data


def _wait(task, what, secs=300):
    end = time.monotonic() + secs
    where = f"nodes/{task.split(':')[1]}/tasks/{urllib.parse.quote(task, safe='')}/status"
    while True:
        now = api("GET", where)
        if now.get("status") == "stopped":
            if now.get("exitstatus") not in ("OK", None) and not str(now["exitstatus"]).startswith("WARNINGS"):
                raise NoServer(f"{what}: {now['exitstatus']}")
            return
        if time.monotonic() > end:
            raise NoServer(f"{what} was not done after {secs} s")
        time.sleep(0.5)


def _ids(text):
    for part in text.split(","):
        first, _, last = part.partition("-")
        yield from range(int(first), int(last or first) + 1)


def _pool():
    """The pool in which the key may make guests."""
    may = api("GET", "access/permissions")
    here = (at.split("/")[2] for at, rights in may.items() if at.startswith("/pool/") and rights.get("VM.Allocate"))
    pools = sorted(here)
    if not pools:
        raise NoServer("the key may make guests in no pool")
    return pools[0]


def _router(address):
    """The router of an address such as 203.0.113.7/24: the first one of its network."""
    return str(ipaddress.ip_interface(address).network.network_address + 1)


def server(place, image="debian-13", cores=2, memory_mb=2048, disk_gb=10):
    """A new server with nothing but its system, once it answers by ssh as root."""
    return Server(place, image, cores, memory_mb, disk_gb)


class Server:
    def __init__(self, place, image, cores, memory_mb, disk_gb):
        if image not in IMAGES:
            raise ValueError(f"there is no image {image}: {', '.join(IMAGES)}")
        if not _node:
            _node.append(api("GET", "nodes")[0]["node"])
        self._at, self.seconds, began = f"nodes/{_node[0]}/qemu", {}, time.monotonic()
        used = {int(guest["vmid"]) for guest in api("GET", self._at)}
        ids = [n for n in _ids(place["ids"]) if n not in used]
        mine = len(list(_ids(place["ids"]))) - len(ids)
        public = place["addresses"].split(",")
        if not ids or mine >= len(public):
            raise NoServer(f"the place is full: it has room for {len(public)} servers")
        self.id, self.address = ids[0], public[mine].split("/")[0]

        self._home = tempfile.TemporaryDirectory(prefix="server-")
        self._key = os.path.join(self._home.name, "key")
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "test", "-f", self._key], check=True)
        with open(self._key + ".pub", encoding="utf-8") as file:
            public_key = file.read().strip()

        at = f"{self._at}/{self.id}"
        name = f"test-{self.id}"
        api("POST", f"{self._at}/{IMAGES[image]}/clone", newid=self.id, name=name, pool=_pool())
        self._took("copy", began)
        api(
            "PUT",
            f"{at}/config",
            cores=cores,
            memory=memory_mb,
            ciuser="root",
            ciupgrade=0,  # a new system updates itself for a minute otherwise, and nobody can install meanwhile
            sshkeys=urllib.parse.quote(public_key, safe=""),
            ipconfig0=f"ip={public[mine]},gw={_router(public[mine])}",
        )
        api("PUT", f"{at}/resize", disk="scsi0", size=f"{disk_gb}G")
        api("POST", f"{at}/status/start")
        self._took("start", began)
        self._answers("a new server")
        self._took("ssh", began)

    def _took(self, what, began):
        self.seconds[what] = round(time.monotonic() - began, 1)

    def _ssh(self, *more):
        quiet = ["-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null", "-o", "LogLevel=ERROR"]
        alive = ["-o", "ConnectTimeout=5", "-o", "ServerAliveInterval=10", "-o", "BatchMode=yes"]
        return ["ssh", "-i", self._key, "-o", "IdentitiesOnly=yes", *quiet, *alive, f"root@{self.address}", *more]

    def _answers(self, what, before=None):
        """Waits until ssh answers, after a restart of another start than `before`."""
        end = time.monotonic() + READY_SECS
        while True:
            try:
                said = subprocess.run(
                    self._ssh("cat /proc/sys/kernel/random/boot_id"),
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    text=True,
                    timeout=20,
                )
                why = said.stderr.strip()
                if said.returncode == 0 and said.stdout.strip() != before:
                    break
            except subprocess.TimeoutExpired:
                why = "no answer"
            if time.monotonic() > end:
                raise NoServer(f"{what} did not answer by ssh within {READY_SECS} s: {why}")
            time.sleep(1)
        # The system goes on setting itself up after ssh answers, and holds the package tools meanwhile.
        self.run("command -v cloud-init >/dev/null && cloud-init status --wait >/dev/null 2>&1; true", secs=READY_SECS)

    def run(self, command, secs=300, stdin=None):
        """Runs a command as root: `.returncode`, `.stdout`, `.stderr`. After `secs` its returncode is 124."""
        try:
            return subprocess.run(
                self._ssh(command), input=stdin or "", capture_output=True, text=True, errors="replace", timeout=secs
            )
        except subprocess.TimeoutExpired as late:
            said = (late.stdout, late.stderr)
            out, err = (t.decode("utf-8", "replace") if isinstance(t, bytes) else t or "" for t in said)
            return subprocess.CompletedProcess(command, 124, out, f"{err}\nstopped after {secs} s")

    def put(self, what, to):
        """Copies a folder, or a file, to the path `to` on the server."""
        packed = io.BytesIO()
        with tarfile.open(fileobj=packed, mode="w:gz") as tar:
            tar.add(what, ".", filter=lambda f: None if os.path.basename(f.name) in SKIPPED else f)
        if os.path.isdir(what):
            into = f"mkdir -p {shlex.quote(to)} && tar xzf - --no-same-owner -C {shlex.quote(to)}"
        else:
            into = f"mkdir -p {shlex.quote(os.path.dirname(to) or '.')} && tar xzOf - > {shlex.quote(to)}"
        done = subprocess.run(self._ssh(into), input=packed.getvalue(), capture_output=True, timeout=300)
        if done.returncode != 0:
            raise NoServer(f"the files did not arrive: {done.stderr.decode('utf-8', 'replace')}")

    def wait_for(self, port, secs=60):
        """Whether `port` answers from outside within `secs` seconds."""
        end = time.monotonic() + secs
        while time.monotonic() < end:
            try:
                socket.create_connection((self.address, port), timeout=3).close()
                return True
            except OSError:
                time.sleep(0.5)
        return False

    def _boot(self):
        return self.run("cat /proc/sys/kernel/random/boot_id").stdout.strip()

    def restart(self):
        """Restarts the system in an orderly way, and waits until ssh answers again."""
        before = self._boot()
        self.run("systemctl reboot", secs=20)
        self._answers("the server that was restarted", before)

    def power_cut(self):
        """Switches the server off as a power cut does, and on again."""
        before = self._boot()
        api("POST", f"{self._at}/{self.id}/status/stop")
        api("POST", f"{self._at}/{self.id}/status/start")
        self._answers("the server that lost its power", before)


def main():
    if len(sys.argv) != 3 or sys.argv[1] not in IMAGES:
        sys.exit(f"python3 {sys.argv[0]} {'|'.join(IMAGES)} '<command>'")
    box = server(place(), sys.argv[1], memory_mb=4096, disk_gb=20)
    print(f"{sys.argv[1]} at {box.address}, seconds since the order: {box.seconds}", flush=True)
    box.put(".", "/root/product")
    began = time.monotonic()
    done = box.run(f"cd /root/product && {sys.argv[2]}", secs=1200)
    print(done.stdout + done.stderr)
    print(f"exit code {done.returncode} after {time.monotonic() - began:.0f} s")
    print(box.run("ss -Hltnup | awk '{print $1, $5, $7}'; systemctl --failed --no-legend").stdout)
    sys.exit(done.returncode)


if __name__ == "__main__":
    main()
