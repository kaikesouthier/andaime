---
name: isolation
description: Running code of strangers, unpacking or converting their files, many tenants on one host, helpers with root. Open it before you build or change one.
---
# Isolation

Work as if the code or file inside is run by a person who wants out. Before building, write two short lists as a comment at the top of the file that starts the job:
- what the guest needs: which files, which addresses, how long, how much
- what must stay out of reach: host, other tenants, keys, internal services, the bill

What is not on the first list is off.

## Choose the wall
- These are not walls, their makers say so: Node's `vm` module and `--permission`, `chroot`, a seccomp filter alone. Python's `eval` with emptied builtins is none either.
- A normal container shares the kernel of the host. For code from strangers use gVisor or a small VM. A hardened container or service user is enough for your own program that reads hostile files.
- If only plain containers are possible, harden them and write in the report that a kernel bug opens this wall.
- Fail closed: if the runtime, KVM or a limit is missing, refuse the job with a clear error. Never start it without. Some tools say nothing: rootless Docker without cgroup v2 ignores limits, systemd drops sandbox settings it cannot apply, a Kubernetes NetworkPolicy without a network plugin for it does nothing.

## What is usually left open
1. **Keys to the host.** The Docker socket, the `docker` group, `--privileged`, `--network host` or write access to the host's own folders (`/`, `/etc`, `/var/run`) give the host away. A guest or web app that must start things asks a helper with a fixed list of actions (`references/helper.md`).
2. **Network.** A normal container reaches services on the host, neighbours on its bridge, the internal network and the cloud's address for machine keys (169.254.169.254). Default: no network. If the guest needs a few sites, it goes through a proxy outside the fence that holds the list.
3. **Secrets.** Nothing secret inside: environment, mounted home, git login, cloud role. A call that needs a key goes to a proxy outside that adds the key.
4. **Limits.** Set all six yourself, the defaults are "none": memory with swap, number of processes, CPU, disk, wall clock, size of output.
5. **Stopping.** `timeout docker run ...` can end the client and leave the container running. A killed process leaves its children. Kill the whole container, cgroup (`cgroup.kill`) or VM, from outside.
6. **What comes out.** A result file may be a link to a host file, a pipe that never ends, or 50 GB. Open it with `O_NOFOLLOW | O_NONBLOCK`, check that it is a regular file, read at most your limit. Its text is input from a stranger: escape it.
7. **The verdict.** The guest can print "all tests passed" and exit with 0. If a score, a payment or a release hangs on it, judge outside the fence from the data the guest returned. Expected answers never go in.
8. **Reuse.** One sandbox per job or per tenant, then delete it. No cleaning and reusing, no writable cache shared between tenants.

## Prove it from inside
Add a probe to the tests of the repo. It starts through the same code path as a real job, not through a hand-written command, and tries each thing that must fail. Run it on a test machine only: where a limit is missing, the probe takes the host down with everybody on it.
- **Control:** the same probe outside the fence must succeed. If `curl` is missing or nobody listens at the target, "it failed" proves nothing.
- "Connection refused" means the packet arrived or a firewall answered: start a listener there and try again. With a listener that you know works, a timeout or "unreachable" counts as shut, and a refusal only if the counter of your own reject rule went up.
- **Limits:** run into each one. Allocate more than allowed, start more processes than allowed, fill the disk, ignore TERM and sleep, print without end. Each time the job ends within its limit and a second tenant's job still runs.
- **After:** no process, mount, volume or file of the job is left on the host.
- **Break it once:** in the test setup take one protection out, see the probe turn red, put it back. A probe that stays green tests nothing.
- **Still useful:** one real job does its work inside the finished fence.
- If your own workspace cannot run it (no Docker, no root, no KVM), hand in the script. There it says "skipped" with the reason, and the report lists what was not run. Where the project's own checks run, a missing runtime makes it fail.

## When less is right
A CSV import by signed-in users needs size and time limits, not a VM. Formulas and filters that users write need a small parser for the few operations of the task, not `eval` in a fence. Code of your own team in its own CI needs limits and few secrets. Do not build a heavier wall than the task names; put the remaining risk in one sentence in the report.

Rights, uploads and escaping inside the app itself: `security`. Setting up and updating the host: `servers`.

## More
- `references/containers.md`: you start jobs with Docker, gVisor, systemd or Kubernetes: full run command, defaults, probe script.
- `references/tenants.md`: several customers share a host: VMs, firewall rules between them, disks, deleting a tenant.
- `references/files.md`: you unpack archives or parse uploads (images, video, XML, git, packages) or read results back.
- `references/helper.md`: something without root rights must cause something that needs root.
