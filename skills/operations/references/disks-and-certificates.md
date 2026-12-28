# Full disks, logs, certificates

## The disk is full: find out what

```bash
df -h; df -i                                  # bytes, and file entries: either can be used up
du -xhd1 /var 2>/dev/null | sort -h | tail    # -x stays on this disk; go down step by step
du -x --inodes -d1 /var | sort -n | tail      # when df -i is at 100 %
lsof -nP +L1                                  # deleted files that a program still holds open
journalctl --disk-usage; docker system df
```

- `df` says full and `du` finds far less: a deleted file is still open (restart or reload that program), or files lie
  under a folder on which another disk was mounted later.
- Root still writes and the program does not: ext4 keeps 5 % for root by default.
- Emptying an open log: `: > file` works when the program opened it for appending. Otherwise the next line lands at the
  old position and `ls` shows the old size again.
- Never delete by hand in the database's folder: not `pg_wal`, not `*-wal`, not binary logs. If `pg_wal` grows, look for
  a replication slot nobody reads: `select slot_name, active, restart_lsn from pg_replication_slots`. By default a slot
  keeps logs without limit (`max_slot_wal_keep_size` is -1).
- `docker system prune` keeps volumes. With `--volumes` it deletes unused ones without a name. Look first at what is in
  them. `-a` also takes the image you would roll back to.
- Free some space first with what can be made again (build caches, old packages, archived journal), then find the cause.
  A cleanup without the cause is back next week.

## What grows without limit unless you say so (defaults in 2026)

| What | Default | Set |
| --- | --- | --- |
| Docker `json-file` logs | no limit | `max-size` and `max-file` in the compose file or `daemon.json`, as strings. Holds only for containers created afterwards. The `local` driver rotates by itself. |
| systemd journal | 10 % of the disk, at most 4 GB | `SystemMaxUse=`. To shrink it now: `journalctl --rotate --vacuum-size=500M`; without `--rotate` the active files stay. |
| MySQL binary logs | 30 days | `binlog_expire_logs_seconds` |
| Own log files | no limit | logrotate with `maxsize`. The program has to open the file again after it: a signal in `postrotate`. `copytruncate` loses the lines written in between. |
| Own tables: sessions, events, tokens, jobs done | no limit | a job that deletes in small steps, with an index on the time |
| Uploads, exports, temporary files | no limit | an age limit, and a cleanup of what a crash left over |

Check of a rotation: `logrotate -d <config>` shows only what it would do. Then run it once with `-f` in the sandbox while
the program is on, let the program write another line, and see it arrive in the new file.

The program itself when the disk is full: it writes to a temporary file and renames it, so the old file survives, and it
reports the error. Try it with the output at `/dev/full`, which answers every write with "no space left".

## When will it be full

Free space now divided by growth per day, both measured over at least a week. As a rule for Prometheus:

```
predict_linear(node_filesystem_avail_bytes{mountpoint="/"}[6h], 4 * 86400) < 0
and node_filesystem_avail_bytes{mountpoint="/"} / node_filesystem_size_bytes{mountpoint="/"} < 0.25
```

The second line keeps a short burst on an empty disk quiet. A fixed "over 80 %" can mean years on a big
disk and minutes on a small one. Without a metrics system: warn when the free space is less than a week of growth.

## Certificates

Look at what is served, for every name and every port, from outside:

```bash
h=example.com
openssl s_client -connect $h:443 -servername $h -verify_return_error -verify_hostname $h </dev/null >/dev/null 2>&1 \
  || echo "$h: not reachable, not trusted, or the wrong name"
openssl s_client -connect $h:443 -servername $h </dev/null 2>/dev/null \
  | openssl x509 -noout -serial -enddate -checkend $((10 * 86400)) || echo "$h: ends within 10 days, or no answer"
```

- Without `-verify_return_error` the first command ends with 0 for an untrusted certificate too.
- A browser may show a page although the server leaves out the intermediate certificate. `s_client` and most programs
  refuse it: the server has to send the full chain.
- Renewed but not loaded: the serial number of the file differs from the served one. With certbot, put the reload into
  `/etc/letsencrypt/renewal-hooks/deploy/`. `certbot renew --dry-run` does not run these hooks unless you add
  `--run-deploy-hooks`.
- Renew by the share of the lifetime, or by what the issuer advises (ARI), not after a fixed number of days. Certbot
  from 4.0 renews with a third left, older ones 30 days before the end.
- Set the alert by the share as well: less than a quarter left. A fixed "30 days left" rings in every cycle once a
  certificate lives 45 days and is renewed at 15.
- Let's Encrypt has sent no reminder e-mails since June 2025. Your own alert is the only one.

| From | Public certificates, longest lifetime | Let's Encrypt, default profile |
| --- | --- | --- |
| 15 March 2026 | 200 days | 90 days |
| 10 February 2027 | | 64 days |
| 15 March 2027 | 100 days | |
| 16 February 2028 | | 45 days |
| 15 March 2029 | 47 days | |

Put everything with an end date on the same watch: the domain, your own certificate authority (often made once for ten
years), client certificates, access tokens of other services, signing keys, licences.

## Sources (read in December 2026)

- https://github.com/cabforum/servercert/blob/main/docs/BR.md, section 6.3.2
- https://letsencrypt.org/2025/12/02/from-90-to-45, https://letsencrypt.org/2025/01/22/ending-expiration-emails
- https://eff-certbot.readthedocs.io/en/stable/using.html
- https://docs.docker.com/engine/logging/drivers/json-file/
- https://www.freedesktop.org/software/systemd/man/latest/journald.conf.html
- https://www.postgresql.org/docs/current/runtime-config-replication.html
