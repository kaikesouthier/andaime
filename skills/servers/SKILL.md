---
name: servers
description: Docker, Kubernetes, systemd, firewalls, DNS, certificates, proxies, installers, VM images. For a change to how machines are set up or updated.
metadata:
  for: "Dockerfile Containerfile compose*.yml compose*.yaml docker-compose*.yml *.service *.timer *.tf *.nix *.nft **/ansible/**"
---
# Servers

A file that loads is not a machine that works. You are done when you saw the effect: the packet dropped, the service
back after a reboot, the second run that changes nothing.

## What comes back most

- **Right name, wrong effect.** A rule "against forged senders" that drops all outgoing traffic, or the allowed address
  itself, and a check that only finds its comment. Take address, card and port from the machine (`ip -br addr`), send
  one packet that must pass and one that must be dropped. With only a fake at hand, compare the match fields with the
  machine's values.
- **Works once.** Run an install script again on the same machine: it changes nothing, restarts nothing, keeps
  generated secrets and the owner's edits. Then stop it halfway and run it again, and run it over the version before,
  with data in it.
- **Started is not working.** `systemctl start` and `docker compose up -d` return before the program can answer. Wait
  for the real address to answer, with a time limit. At the limit print the last log lines and end with an error.
- **The change never arrives.** `docker compose restart` keeps the old settings, `up -d` alone does not build again,
  `systemctl enable --now` leaves a running service as it was, a renewed certificate waits for a reload. Ask the
  running thing for its version, setting or end date, not the file.
- **Gone after a reboot.** Started but not enabled, a rule loaded but not saved, a mount or kernel setting made by hand.
  Reboot the test machine, then `systemctl --failed`, `ss -tlnp`, `nft list ruleset`, `findmnt`. If you cannot reboot,
  name the file that brings each one back.
- **More open than meant.** `ports: "5432:5432"` listens on every address, and `ufw` does not stop it. Containers of
  one network need no `ports` to reach each other; for the host alone write `127.0.0.1:5432:5432`. Try it from another
  machine, over IPv4 and IPv6.
- **No way back.** Keep the version before, its settings and, if the data format changes, a copy of the data. Update,
  go back once, see the old version answer. If the old version cannot read the new data, say so before the update
  and open `databases`.
- **Locked out.** A change to firewall, network or ssh on a machine you reach only over the network gets a timed undo
  first (`references/network.md`).
- **Secrets in the wrong place.** Build arguments, image layers, `Environment=` in a unit (every local user can read
  it), user data of a VM, Terraform state, the Nix store. Give a file that only the service can read.
- **One value in several files.** A port, path, user or time limit stands in the unit, the proxy, the firewall, the
  health check and the install script. After changing it, search the tree for the old value.
- **Versions that move.** `latest`, or a script from a main branch. Name the version, check the checksum, stop when it
  differs. Say in the report who raises a fixed version, or it never gets a security fix.

## New version without a failed request

1. Start the new version beside the old one, on another port or socket.
2. Wait until its readiness address says yes. It must say no for as long as the program cannot serve.
3. Check the proxy's settings, switch, and reload it. A restart of the proxy cuts open requests.
4. Tell the old one to stop (SIGTERM). It finishes what is open before its manager kills it: after 10
   seconds in Docker, mostly 90 in systemd, unless you set another limit.
5. If 2 or 3 fails, the old one goes on serving and the command ends with an error.

Both versions run on the same data for a while, so change the data first in a way both can use. Proof: send requests
in a loop during the switch, a slow one among them, and count those refused, cut off or answered with 5xx. It is 0.

Where a short gap is fine (one container at home, an internal tool), restart it and write down how long the gap was.
Do not build this for a task that did not ask for it.

## Form first, then effect

Check the form with the tool's own command: `docker compose config -q`, `docker build --check .`,
`systemd-analyze verify`, `nft -c -f`, `nginx -t`, `apachectl configtest`, `caddy validate`, `terraform validate`,
`ansible-playbook --syntax-check`, `cloud-init schema -c`. Then try the effect in a container, a network namespace or
a VM. What the sandbox cannot try, name in the report with the command that would show it. Never write "tested" for a
form check.

Install and undo scripts belong to the change; try-out scripts, dumps and rules for test addresses do not.

Next to this: `operations` (what a health check asks, alerts, backups, full disks).

## More

- `references/containers.md`: when you write or change a Dockerfile, a Compose file or Kubernetes manifests.
- `references/services.md`: when you write a unit, a timer, a cron line, an install script or an update script.
- `references/network.md`: firewall rules and how to test them, DNS, certificates, reverse proxies.
- `references/machines.md`: VM images, cloud-init, Terraform, Ansible, NixOS.
