# Units, timers, cron, install and update scripts

Form: `systemd-analyze verify --recursive-errors=no ./example.service` (systemd 250 and later). Without the option it
prints warnings and still ends with 0. In a sandbox it also reports program files that are not there; that says nothing
about the unit.

## A unit

```ini
[Unit]
Description=Example API

[Service]
Type=exec
User=example
ExecStart=/opt/example/current/bin/api --config /etc/example/api.toml
LoadCredential=db_password:/etc/example/db_password
StateDirectory=example
Restart=on-failure
RestartSec=5
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
NoNewPrivileges=yes

[Install]
WantedBy=multi-user.target
```

- **An option the installed systemd does not know is skipped with only a log line.** Ask the target machine
  (`systemctl --version`): `exec` needs 240, `LoadCredential=` 247, and RHEL 8 has 239.
- **`Type`.** `simple`, the usual default, reports "started" even when the program file or the user is missing. `exec`
  reports that. `notify` waits until the program itself says it is ready. `oneshot` runs to its end and has no time
  limit until you set `TimeoutStartSec=`.
- **Restart.** The default waits 100 ms and gives up after 5 starts in 10 seconds; then the unit stays failed until
  somebody starts it. With `RestartSec=5` it never reaches that limit and tries for ever. Choose one on purpose.
- **`#` after a value belongs to the value.** Comments get a line of their own.
- **`ExecStart` is no shell**: no `>`, `|`, `&&`, `~`. A literal `%` is `%%`, a literal `$` is `$$`.
- **`EnvironmentFile`** knows no `export` and does not fill in `$OTHER`.
- **Secrets**: the program reads `$CREDENTIALS_DIRECTORY/db_password`. Every local user can read
  `Environment=` with `systemctl show`, and all variables, also those from a file, reach every child process.
- **`ProtectSystem=strict`** makes everything read-only except what `StateDirectory`, `CacheDirectory`,
  `LogsDirectory` or `ReadWritePaths` name. Use every function that writes once: upload, log, lock file, socket.
- **Data on its own disk**: `RequiresMountsFor=/data`. Without it the service writes into the empty folder below when
  the disk is late.
- **Network at the start**: only a program that needs it to start gets `Wants=` and `After=network-online.target`,
  both. `After=` alone does not pull the target in.
- **Changing a unit of a package**: `/etc/systemd/system/NAME.service.d/10-local.conf`, never the file in
  `/usr/lib`. To replace `ExecStart`, first an empty `ExecStart=`, then the new one. See it with `systemctl cat NAME`.
- **An update started from inside the service it restarts is killed with it.** Start it as its own unit:
  `systemd-run --unit=example-update …`.

Is it running? `systemctl is-active` says yes in the middle of a crash loop. Look at
`systemctl show -p NRestarts,ExecMainStatus NAME` twice, some seconds apart, and at the program's own address.

## A timer

- Enable the `.timer`, not the `.service`. The service is `oneshot` with a `TimeoutStartSec=`: while a run hangs, no
  other starts, and nobody hears of it.
- `OnCalendar=` is in the machine's time zone; write `UTC` at the end if you mean that. `Persistent=true` makes up for a
  run missed while the machine was off; it works only with `OnCalendar=`.
- See it: `systemd-analyze calendar --iterations=3 '…'`, `systemctl list-timers`, and run the service once by hand.

## A cron line

Where the project uses cron, stay with it. A line that works in your shell fails there, and nobody sees it:

- `%` means a new line: write `\%`, also in `date +\%F`.
- Cron does not read your profile. Set `PATH=` at the top of the file, without `$PATH`: nothing is filled in there.
- A file in `/etc/cron.d` has the user as its sixth field, belongs to root, ends with a new line, and on Debian and
  Ubuntu has no dot in its name, or it is ignored.
- Nothing stops a second run beside the first: `flock -n /run/lock/NAME.lock COMMAND`.
- See it: `env -i HOME="$HOME" PATH=/usr/bin:/bin sh -c 'COMMAND'`, then a real run a minute later and its output.

## An install script that can run twice

- Check everything first: root, system, processor, free port, disk space, tools. Only then change the first thing.
- Put the body into `main()` and call it in the last line. A download cut in half then does nothing.
- Download with `curl -fsSL -o FILE`: without `-f` an error page is saved as the program. Then `sha256sum -c`.
- `apt-get` on a fresh machine fails while the automatic updates hold its lock, and it stops to ask questions. So:
  `DEBIAN_FRONTEND=noninteractive apt-get install -y -o DPkg::Lock::Timeout=300 -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold …`
- Settings the owner may edit are written only when missing. A new default goes beside them, with a line that says so.
- A unit, timer or rule that the new version no longer has is still on every machine with the old one. Disable and
  remove it by its name.
- `set -e` is off inside a function that is called as `if f` or `f || …`: a failed step in it goes on.

```sh
set -eu; state=/var/lib/example-install; mkdir -p "$state" /etc/example
put() {                                     # put <new file> <target> <mode>
  cmp -s "$1" "$2" && return 0
  touch "$state/restart-needed"             # before the change: a run cut here must not forget the restart
  install -m "$3" "$1" "$2.new"
  mv -f "$2.new" "$2"
}
id example >/dev/null 2>&1 || useradd --system --home-dir /var/lib/example --shell /usr/sbin/nologin example
if [ ! -s /etc/example/key ]; then          # made once, never again
  (umask 077; openssl rand -hex 32 > /etc/example/key.new)
  mv /etc/example/key.new /etc/example/key
fi
put example.service /etc/systemd/system/example.service 0644
if [ -e "$state/restart-needed" ]; then
  systemctl daemon-reload
  systemctl restart example.service
  wait_ready 60                             # asks the real address, prints the log and fails at the limit
  rm "$state/restart-needed"
fi
systemctl enable example.service
```

Proof that the second run changes nothing; the two lists are equal:

```sh
snap() { find /etc /opt /usr/local -xdev \( -type f -o -type l \) -printf '%p %m %u %T@ %l\n' | sort
         systemctl show -p ExecMainPID example.service; }
snap > /tmp/a; ./install.sh; snap > /tmp/b; diff /tmp/a /tmp/b
```

A plain container has no systemd. Use a VM, or a container that runs systemd as process 1, and say which.

## An update with a way back

1. Unpack into `/opt/example/releases/VERSION.part`, never over the running one, and rename it when it is complete.
2. If the data format will change: stop the program or use the database's own backup command, copy, and read the copy.
3. `ln -sfn releases/VERSION current.new && mv -T current.new current`: there is no moment without `current`. With plain
   `ln -s`, a `current.new` left by a run that was cut off keeps pointing to the old version, and no error comes.
4. Restart and wait for the real address to answer with the new version.
5. If it does not: stop it, point `current` back, start, wait again, end with an error that names the version now running.
   If the new version already changed the data, put the copy back first. What was written since is lost: keep the changed
   data under another name and say so in the error.
6. Remove old versions only after success, and keep the last one.

Break it on purpose once: an update with a program that ends at once must leave the old version answering.

Sources (read in December 2026): the systemd manuals systemd.service, systemd.exec, systemd.unit, systemd.timer and
systemd-analyze at freedesktop.org/software/systemd/man/latest, systemd.io/NETWORK_ONLINE,
manpages.debian.org (dpkg, crontab(5), cron(8))
