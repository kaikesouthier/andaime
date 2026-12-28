# Jobs, retries, crashes and long connections

Take the queue the project has. If it has none, a table in its database is enough; a new broker is for the owner to
decide. No queue runs a job exactly once: each one can lose it or hand it out twice, by product and setting. So ask for
each step: what if it runs a second time, and what if the program dies right after it?

## Handing work to the queue

- Queue in the same database: insert the job in the transaction that writes the data. Nothing else is needed.
- Queue elsewhere: sent before the commit, the worker finds no record or the commit fails afterwards; sent after it, a
  crash in between loses the job. Write the message to a table in the same transaction and let a sender pass it on. It
  can send twice, so the worker must recognise an id it has already done.
- The job carries ids, not a copy of the record. The worker reads the present state and stops if the work is no longer
  wanted (cancelled, deleted, done).

## Claiming work (PostgreSQL; for SQLite and MySQL see the skill `databases`)

```sql
UPDATE jobs SET state = 'running', attempts = attempts + 1,
       lease_token = gen_random_uuid(), lease_until = now() + interval '60 seconds'
WHERE id = (
  SELECT id FROM jobs
  WHERE attempts < max_attempts
    AND ((state = 'queued'  AND run_at      <= now())
      OR (state = 'running' AND lease_until <  now()))
  ORDER BY run_at, id LIMIT 1
  FOR UPDATE SKIP LOCKED)
RETURNING id, lease_token, attempts, payload;
```

- Commit the claim at once and do the work outside that transaction. `now()` stands still inside a transaction; in a
  long one use `clock_timestamp()`.
- Count the attempt when claiming, not when failing. A job that kills its worker never reaches the failure code and
  would otherwise come back for ever.
- A worker that dies on the last attempt leaves the job in "running". A regular sweep moves such jobs to "failed".
- Renew the lease at about a third of its length, from something that keeps running while the work blocks.
- After a failure that can pass: back to "queued" with a later `run_at`. After the last attempt: "failed". Both with the
  token in the WHERE, as below.
- Finish with the token: `UPDATE jobs SET state = 'done' WHERE id = $1 AND lease_token = $2`. No row changed means
  another worker has the job: throw the result away. A paused worker does wake up after its lease has ended.
- Take times from the database, not from the clocks of several machines.
- Told to stop (SIGTERM, at each release): claim nothing new, finish or put the job back. The kill follows after 10 s in
  Docker, 30 s in Kubernetes, 90 s in systemd unless set otherwise.

## Crash in the middle

- Results in the same database: write them and "done" in one transaction.
- A call to another service: give it a key made from the job id, the same on every attempt. If it takes no key, store
  "about to do X with reference R" first, and after a crash ask the service for R before doing it again. If it cannot be
  asked, stop and show the case to a person when doing it twice does harm.
- Work of several steps: store after each step that it is done, and begin at the first open one.
- See it: let the stand-in for the other service record the call and then kill the worker (`kill -9`). Do the same
  before the call and after the commit. Start again: one effect, one result, job done.

## Trying again

- Again: no connection, time ran out, 408, 429, 500, 502, 503, 504 from the other side, a deadlock or serialization
  failure (40P01, 40001; repeat the whole transaction). Not again: other 4xx, or a fault in our own code.
- Time ran out on a write means "unknown", not "failed". Repeat it only with a key, or ask first.
- Wait a random time between 0 and min(cap, base x 2^attempt). Obey `Retry-After`. Set a last attempt, then "failed"
  with the last error, where a person sees it and can start it again.
- Retry in one layer. Three tries in each of five layers are 243 calls at the bottom.
- All tries together must fit into the lease and into the time limit of whoever is waiting.

## Timers

- The next run can start while the last one still works, on a second machine too. Take a lock in the shared store (or
  `flock -n` when there is only one machine) and log that a run was left out.
- Work from the last stored success up to now, not "the last 24 hours", or a missed run leaves a hole.
- State the time zone. In zones with summer time 02:30 can be missing one day and come twice on another.

## What the products do unless told otherwise (checked December 2026)

| Product | Trap |
|---|---|
| Celery | confirms the job before it runs, so a crash loses it. `acks_late=True` confirms afterwards, but a job whose child process is killed is still lost. `task_reject_on_worker_lost` brings it back, and a job that always kills its worker can then come back for ever; from 5.7 `task_retry_on_worker_lost` counts the tries |
| Celery on Redis | hands a job out again after 1 hour without confirmation, also one that only waits for a later start time |
| Sidekiq (free version) | takes the job out of Redis when it starts, so a crash loses it. 25 tries over about 20 days |
| BullMQ | no second try unless `attempts` is set, and no wait without `backoff`. The lock lasts 30 s; code that blocks the event loop loses it and the job runs twice |
| SQS | visible again after 30 s; extend it while working, 12 hours at most. No dead-letter queue until you set one |
| RabbitMQ | takes unconfirmed messages back after 30 minutes (from 4.3 on only in quorum queues) |
| Kubernetes CronJob | may start twice or not at all; runs overlap unless `concurrencyPolicy: Forbid` |

## State kept in a file

Write to a temporary file in the same folder, flush and `fsync` it, then rename it over the old one (`os.replace`,
`fs.rename`). Another file system makes the rename fail. If it must survive a power cut, `fsync` the folder too. Two
writers need a lock, or the later one wipes out the earlier.
At start: no file is a first start, and the log says so; a damaged file means stop, name its path and keep it.
See it: cut the file in half and start.

## Long connections (WebSocket, event stream, console)

- One connection holds a thread or worker until it ends. Gunicorn's `sync` worker is killed after 30 s without a sign
  of life. Use an async worker or a process of its own, with a limit on open connections.
  See it: hold ten open and time a normal request beside them.
- With a proxy in the chain, only one layer answers the handshake; the others pass it on.
- Two directions, one owner: when one side ends, a single place closes both and stops timers and retries.
  See it: send a message through the real chain and back, close once from each side, look at the log and open sockets.

Sources: postgresql.org/docs/current/sql-select.html (SKIP LOCKED), /functions-datetime.html; docs.celeryq.dev (tasks,
redis); github.com/sidekiq/sidekiq/wiki/Reliability; docs.bullmq.io; docs.aws.amazon.com (SQS visibility timeout);
rabbitmq.com/docs/consumers; kubernetes.io (cron-jobs); man7.org fsync(2), rename(2).
