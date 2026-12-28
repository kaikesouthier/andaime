---
name: operations
description: Health checks, metrics, logs, alerts, backups, retention, full disks, expiring certificates, runbooks, incidents. Open it for a change to one.
---

# Operations

This work is only used on a bad day. So cause the bad day once in the sandbox, never on the live system: break the
thing, see the check, the alert or the restore do its job, repair it, see the all-clear. Put both outputs into your
report.

## What comes back most

- **Switched on nowhere.** The feature needs a variable, a timer or a mounted folder that no start command sets, so it
  is silently off. Set it in the normal start and the example configuration, and write one line or stop when it is
  missing. See it: search for the name; hits only in the reading code and in tests are the fault. Then start the product
  the normal way and look.
- **A check that cannot fail.** A health address with a fixed `ok`, a caught error that counts as healthy, `curl`
  without `-f` (it ends with 0 on a 500), a redirect to the login page taken as success. See it: stop the
  database, or point to a closed port, and ask again: the answer meant for traffic or people must change.
- **Unknown shown as good.** No measurement is not 0 and not green. Show a third state with the time of the last
  measurement, and turn to it when that is older than about three intervals. See it: stop the collector and wait.
- **Cleaning that deletes nothing, or everything.** "Newest of each day" without a number of days keeps all. "Older than
  14 days" deletes the last good copy when backups stopped 14 days ago. Limit the number of periods and count only
  copies that exist. See it: 400 daily copies in, about the sum of the limits left.
- **A failed job that ends well.** `dump | gzip > file` ends with 0 and leaves a valid small archive when the dump fails.
  Use `set -o pipefail`, write to a temporary name, check, then rename.
- **A runbook about things that are not there.** Commands nobody ran, a section, file or severity table that does not
  exist. Follow every link and run every command that the sandbox allows; mark the others "not tried".

## Health checks

- Ask what the caller does with a "no". If it restarts the program, check only the program itself: a database outage
  must not restart every copy. If it stops sending traffic, check also what every request needs.
- Something only some requests need does not make the answer "no". Name it as degraded in the body.
- The check has its own time limit, shorter than the caller's (Kubernetes waits 1 second by default, Docker 30), and
  does no heavy work.
- Docker only marks a container as unhealthy, it does not restart it.
- A worker without an address is healthy when it finished work lately or its queue is empty, not when its process exists.
- Outsiders get the state only: no versions, host names or error texts.

## Metrics and logs

- Export the time of the last success, not "seconds since": that number stops growing when the program hangs.
- Count attempts and failures, both starting at 0, so that a missing series means "not running".
- No user, address, id or raw path as a label: each value is a new series. These belong in the log.
- With several worker processes each has its own counters. Ask the metrics address ten times: numbers that jump back are
  this fault.
- One log line per event, with the id that joins it to the request or job. A state that lasts is logged when it begins
  and ends, not in every round. "Error" means that somebody has to look.
- No secret and no whole request body in the log, also when a request fails. How to mask and to test it: `security`.

## Alerts

- Wake a person only for what users feel or soon will, and what that person can change now. The rest is a ticket or a
  line on a page. High CPU alone is neither.
- A scheduled job is watched for "no success for two runs". An alert only for "failed" misses the job that never started.
- The text says what is broken for whom, since when, the value and the limit, and the runbook.
- What watches must not die with what it watches: something outside notices when it goes quiet.
- Use what the project has. A small product needs a stored "last success" and one message, not a new metrics system.

## Backups, disks, certificates

- A backup counts after a restore into an empty place where the program starts and the rows are counted. It lies on
  another machine, and the key to read it is not only on the machine that is backed up.
- Everything your change adds per request or per day has an end: a rotation, a limit, a cleanup that runs in the normal
  start. Try it on old data that you made.
- Watch the end date of the certificate that is served, not of the file.
- For capacity name the limit that is hit first, the value now, the growth per day, and so the date.

Next to this: `servers` (units, timers, containers, getting a certificate).

## More

- `references/backups.md`: when you write or change a backup, a retention rule or a restore: commands and traps for each
  database, a job script, test cases, the restore record.
- `references/alerts.md`: when you write alert rules, their tests, or a watcher of your own.
- `references/disks-and-certificates.md`: when a disk fills up, logs need a limit, or a certificate is renewed or
  watched; with the dates on which lifetimes shrink.
- `references/runbooks.md`: when you write a runbook, an incident report or a status message, or an incident is going on.
