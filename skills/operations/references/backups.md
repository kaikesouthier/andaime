# Backups, retention, restore

## Commands and traps

| What | Take it | Trap |
| --- | --- | --- |
| PostgreSQL | `pg_dump -Fc -f app.part app` and `pg_dumpall --globals-only > globals.sql` | `pg_dump` leaves out roles and tablespaces. It refuses a server with a newer major version than its own. |
| MySQL | `mysqldump --single-transaction --routines --events app` | Without the last two options procedures and events are missing. Only InnoDB tables are consistent. A schema change during the dump can spoil it, so keep migrations out of that time. |
| SQLite | `sqlite3 app.db "VACUUM INTO '/backup/app.part'"` | The target must not exist: remove an old `.part` first. A plain `cp` of a database in use misses what is still in `app.db-wal`, and `PRAGMA integrity_check` on that copy still says `ok`. |
| Uploaded files | after the database, never before | This order gives at worst a file without a row. The other order gives rows whose file is missing. It holds only when files are not deleted at once: delete them some days after their row. |
| restic | `restic backup`, then `restic check --read-data-subset=10%` | `check` alone does not read the stored data. `forget` alone frees no space: add `--prune`. |

A nightly dump may lose a day, and a replica copies a wrong delete within seconds: neither is a way back to 14:05. Where
less may be lost, keep the log as well (PostgreSQL: `pg_basebackup` with WAL archiving, or the provider's point-in-time
restore). How much may be lost is the owner's decision: write the number you built for into the report.

Passwords come from the environment or a password file. On the command line every user of the machine can read them.

Restoring:

- `pg_restore --exit-on-error --no-owner -d restore_test app.dump`. Without `--exit-on-error` it goes on after errors.
- A plain SQL dump: `psql -X -v ON_ERROR_STOP=1 -d restore_test -f app.sql`. Without the setting `psql` goes on after an
  error and ends with 0.
- Run `ANALYZE` after a PostgreSQL restore, before you judge how fast the program is.

## The job

```bash
#!/usr/bin/env bash
set -euo pipefail
umask 077
: "${BACKUP_DIR:?is not set}" "${OFFSITE:?is not set}"
name="app-$(date -u +%Y%m%dT%H%M%SZ).dump"
part="$BACKUP_DIR/.$name.part"
trap 'rm -f "$part"' EXIT
pg_dump -Fc -f "$part" app
pg_restore --list "$part" | grep -c 'TABLE DATA'   # has tables. Not -q: see below
mv "$part" "$BACKUP_DIR/$name"
rsync -a "$BACKUP_DIR/$name" "$OFFSITE/"           # another machine
date +%s > "$BACKUP_DIR/last-success"
prune-backups "$BACKUP_DIR"                        # only after a good copy
```

What each part is for:

- The final name exists only for a finished copy, so nobody restores or counts half of one.
- `grep -q` stops at the first hit, the program before it dies from the closed pipe, and `pipefail` turns a good long
  list into a failure. `grep -c` reads to the end.
- `--list` reads only the list at the start of the file: a copy that was cut off later still passes.
  `pg_restore -f /dev/null FILE` reads all of it. Use that where a copy may have been damaged on its way.
- `last-success` is written after the copy elsewhere, not before. The alert reads it (see `alerts.md`).
- Cleaning comes last. When the dump fails, nothing old is deleted.
- Two runs at the same time: start it from one timer of the service manager, or take a lock with `flock -n`, and end
  with an error when the lock is held.
- A sudden drop in size is a warning too: compare with the copy before and report when it is under half.

See it fail: a wrong database name, a full target (`mount -t tmpfs -o size=1m` where you may, or point the output to
`/dev/full`), an unreachable other machine. Each time: exit code not 0, `last-success` unchanged, all old copies still
there, and no new final file (only for the unreachable machine may the local copy stay).

## Retention

Say it as numbers per level, for example the newest copy of each of the last 7 days, 4 weeks and 12 months. Count only
days that have a copy: then a pause in backups deletes nothing. One rule decides, a second function deletes, and a dry
run prints both lists.

| Put in | Must come out |
| --- | --- |
| one copy a day for 400 days, limits 7, 4 and 12 | 19 to 21 kept (some count for two levels), the rest to delete |
| the same, but the newest is 60 days old | again 19 to 21 kept |
| three copies on one day | the newest of them |
| copies at 23:30 and 00:30 local time | sorted into days by UTC, or by the one zone you wrote down |
| a file with an unknown name, a `.part` file | not touched, named in the output |
| a date in the future | reported, and it pushes no real copy out |
| an empty list, one copy | nothing deleted |
| a limit of 0 or below for all levels | refused with an error |

Also ask who can delete. If the machine that is backed up can delete the copies elsewhere, one break-in or one wrong
script takes both. Let it only add, and let the other side clean up. If that is outside your task, say it in the report.

## The restore that counts

1. Take a copy from the other machine, not the local one, and the key from where it is stored for that day.
2. Restore into a new, empty database or folder. Never over the running one.
3. Compare the number of rows of the main tables, and the time of the newest row, with the source at backup time.
4. Start the program against it and do one thing a user does: sign in, open a record, open an uploaded file.
5. Write down the date, which copy, how long it took, how much was lost (backup time against newest row), what was missing.

Numbers 3 to 5 are what the reviewer looks for. "The archive lists fine" is not a restore. A sandbox without the real
data does the same with made data: fill, back up, drop, restore, compare.

A restore on the running system replaces data: the runbook for it starts with a fresh copy of what is there now, and
stops the program before it writes.

## Sources (read in December 2026)

- https://www.postgresql.org/docs/current/app-pgdump.html, `app-pgrestore.html`, `backup-dump.html`,
  `continuous-archiving.html`
- https://dev.mysql.com/doc/refman/8.4/en/mysqldump.html
- https://www.sqlite.org/howtocorrupt.html
- https://restic.readthedocs.io/en/stable/060_forget.html, `045_working_with_repos.html`
