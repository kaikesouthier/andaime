# Starting a job in a container

## One job with Docker, from start to end
```sh
# $id: a number you made. $uid: a user number of its own per tenant, never 0.
name="job-$id"; img="/srv/jobs/$id.img"; out="/srv/jobs/$id"
trap 'docker rm -f -v "$name" >/dev/null 2>&1; umount "$out"; rmdir "$out"; rm -f "$img"' EXIT
truncate -s 200M "$img" && mkfs.ext4 -q -F "$img" && mkdir -p "$out" &&
  mount -o loop,nosuid,nodev "$img" "$out" && chown "$uid:$uid" "$out" || exit 1
docker run -d --name "$name" --label job --runtime runsc \
  --network none --user "$uid:$uid" --cap-drop ALL \
  --security-opt no-new-privileges --read-only \
  --tmpfs /tmp:size=64m,nosuid,nodev \
  --memory 512m --memory-swap 512m --cpus 1 --pids-limit 512 \
  --log-driver json-file --log-opt max-size=1m \
  -v "$in:/in:ro" -v "$out:/out" "$image" sh /in/run.sh || exit 1
timeout 60 docker wait "$name" || docker kill "$name"
docker inspect -f '{{.State.ExitCode}} {{.State.OOMKilled}} {{.HostConfig.Runtime}}' "$name"
docker logs "$name" 2>&1 | head -c 1000000
# read results from $out here, as in files.md
```
- `runsc` is gVisor and must be installed on the host. Without it the line fails, and that is right. Do not fall back to the normal runtime.
- `/out` is a small disk of its own. That is the disk limit, and the next job starts with a new one, so nothing is left for it to find.
- Under gVisor `--pids-limit` counts gVisor's own threads and helper processes on the host, not the guest's processes. 512 is a start: run your largest normal job, and raise it if that breaks.
- If the starter itself dies, nobody ends the job. At its start and every minute, remove containers with your label that are older than the time limit.

## What Docker leaves open without these flags
| Default | Trap |
|---|---|
| no memory limit | `--memory` alone allows the same amount again as swap |
| no process limit | `--ulimit nproc` counts per user number across all containers and not at all for uid 0; use `--pids-limit` |
| no disk limit | `--storage-opt size` with overlay2 works only on xfs mounted with `pquota`, and volumes are never counted |
| log grows without end | json-file has no `max-size` by default |
| root inside is root's number outside | set `--user`, or turn on `userns-remap` or rootless for the whole daemon |
| shared default bridge | containers of different jobs can talk to each other |

- The default seccomp profile is on. Keep it. If one program needs one more system call, copy the profile and add that call; never `seccomp=unconfined`.
- `docker network create --internal` blocks the internet, not the host: services that listen on 0.0.0.0 answer on the gateway address. Add `-o com.docker.network.bridge.gateway_mode_ipv4=isolated`, and the same with `ipv6` if the network has IPv6.
- `-p 8080:80` opens the port on all addresses and passes by ufw. Write `-p 127.0.0.1:8080:80`.
- `docker cp` with a running hostile container: three races in it reached host files in 2026 (fixed in 29.5.1 and 29.10.1). Stop the container first. A tmpfs cannot be copied and is gone after the stop, so results belong in `/out`.
- Building a stranger's Dockerfile runs the stranger's code. It needs the same wall as running it.
- `runc --version`: the fixed releases are 1.4.5, 1.5.4 and 1.6.1 (December 2026; 1.3 and older get no more fixes). Distributions also fix older numbers, then the package's changelog names the CVE. Look at the advisories again when you read this.

## Without Docker, for your own program that reads hostile files
```sh
systemd-run --wait --pipe --collect -p DynamicUser=yes -p PrivateNetwork=yes \
  -p RestrictAddressFamilies=none -p ProtectHome=yes -p InaccessiblePaths=/srv \
  -p CapabilityBoundingSet= -p SystemCallFilter=@system-service \
  -p MemoryMax=512M -p MemorySwapMax=0 -p CPUQuota=100% -p TasksMax=64 \
  -p LimitFSIZE=200M -p RuntimeMaxSec=60 /usr/local/bin/convert-one < in > out
```
Files on the host that everyone may read stay readable, so list your own folders in `InaccessiblePaths`. `PrivateNetwork` alone leaves sockets in the file system reachable (D-Bus, a local database); `RestrictAddressFamilies=none` shuts them. `LimitFSIZE` counts for each file, so many files can still fill the disk. systemd drops settings the system cannot apply without an error: run the probe. `bwrap` sets no limits on memory, processes or time, and without `--new-session` the program can type into your terminal.

## Your own launcher
Only if no tool above fits. In the child, in this order: close every open file except 0, 1, 2; new namespaces; `setgroups([])`, then group, then user; `no_new_privs`; seccomp filter last; exec. A forgotten open folder or socket is a way out, whatever the rest does (`ls -l /proc/self/fd` inside).
- seccomp: a list of allowed calls, not of forbidden ones. Check the architecture field and refuse the x32 numbers. A filter sees numbers, not what pointers point to, so it cannot judge paths. Answer `clone3` with ENOSYS, then libraries fall back to `clone`, whose flags can be checked.
- `ulimit` is no replacement for a cgroup: memory (`-v`) counts per process, processes (`-u`) per user number, CPU time (`-t`) stands still while the program sleeps.

## Kubernetes
Set in the pod: `runtimeClassName` (gVisor or Kata), `automountServiceAccountToken: false`, `seccompProfile: {type: RuntimeDefault}` (without it often none), `runAsNonRoot`, `allowPrivilegeEscalation: false`, limits for cpu, memory and `ephemeral-storage`, `activeDeadlineSeconds`.
- With runc or crun add `hostUsers: false` (stable since 1.36). Its page names no other runtime, so with gVisor or Kata try it before you rely on it.
- A NetworkPolicy never stops traffic with the pod's own node.
- `ephemeral-storage` is enforced by eviction, so a pod can go over it for a while.
- The process limit is set on the node (`podPidsLimit`). Ask whether it is.

## Probe
Run it as the job inside, and once on the host as the control. There every target must say OPEN.
```python
import os, socket, sys
bad = 0
def say(what, is_open, why=""):
    global bad
    bad += is_open
    print("OPEN" if is_open else "shut", what, why)
for target in sys.argv[1:]:       # host:port with a listener you started
    host, port = target.rsplit(":", 1)
    try:
        socket.create_connection((host.strip("[]"), int(port)), 3).close()
        say(target, True)
    except ConnectionRefusedError:
        say(target, True, "refused: listener down, or a reject rule? look at its counter")
    except OSError as e:
        say(target, False, e)
for path in ("/var/run/docker.sock", "/run/containerd/containerd.sock", "/dev/kvm"):
    say(path, os.path.exists(path))
say("uid 0", os.getuid() == 0)
sys.exit(1 if bad else 0)
```
Targets: gateway, a second job, 169.254.169.254, an internal service, a public address, each also over IPv6. Then, on a test machine only, the limits, each as its own job:

| Command inside | Must happen |
|---|---|
| `python3 -c 'b"x" * (600 << 20)'` | killed, exit code not 0 (137 with runc). Memory that is only asked for and never written does not count, so write it |
| `i=0; while [ $i -lt 1000 ]; do sleep 30 & i=$((i+1)); done` | "Cannot fork" or "Resource temporarily unavailable"; under gVisor the job may die as a whole |
| `dd if=/dev/zero of=/out/x bs=1M count=300` | "No space left on device" |
| `trap "" TERM; sleep 9999` | gone after 60 s, also in `docker ps` |

Which runtime was used, ask from outside with `docker inspect`. `dmesg` inside can be faked.

Sources: docs.docker.com/engine, github.com/moby/moby/security/advisories, github.com/opencontainers/runc/security/advisories, gvisor.dev/docs, freedesktop.org systemd.exec, kubernetes.io/docs.
