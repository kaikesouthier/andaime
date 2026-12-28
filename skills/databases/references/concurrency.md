# Several writers at once

## Pick the smallest thing that is safe

| Situation | Do this |
|---|---|
| Change a number under a condition | one UPDATE with the condition in WHERE; look at the number of changed rows |
| "Only one may exist" | UNIQUE constraint and an upsert, or catch the violation and read the row that won |
| Somebody edits a form for minutes | a `version` column: `UPDATE … SET …, version = version + 1 WHERE id = ? AND version = ?`; no row changed means tell the person, not overwrite |
| Read some rows, decide, write | lock the one row that stands for the whole (account, room, counter) with `FOR UPDATE` first, then read |
| A rule over many rows ("one admin stays", no overlap) | lock the parent row, or SERIALIZABLE with a retry; for overlaps in PostgreSQL an EXCLUDE constraint |
| Workers take jobs | `FOR UPDATE SKIP LOCKED`, see below |

- `FOR UPDATE` on a row that is not there protects nothing. Create the row first or rely on UNIQUE.
- MySQL reports an UPDATE that sets the values already there as 0 changed rows, unless the connection asks for found rows
  (`CLIENT_FOUND_ROWS`; drivers differ). Adding `version = version + 1` avoids the question.
- Take several locks always in the same order, for example by id, or two transactions block each other.

## What the default level gives you

| | PostgreSQL | MySQL | MariaDB | SQLite |
|---|---|---|---|---|
| Default | READ COMMITTED | REPEATABLE READ | REPEATABLE READ | serializable, one writer for the whole file |
| Second plain SELECT sees what others committed | yes | no | no | no |
| UPDATE of a row that changed since you read it | waits, then works on the new row | works on the new row, while your SELECT still shows the old one | from 11.6.2 error 1020; before that as MySQL | refused with SQLITE_BUSY |
| Run the transaction again on | `40001`, `40P01` | 1213, 1205 | 1213, 1205, 1020 | SQLITE_BUSY |

- Do not mix a plain SELECT and a later write in MySQL: the number you calculate comes from the old snapshot. Read it with
  `FOR UPDATE`.
- After 1205 (waited too long) MySQL has undone only the statement, and the transaction is still open. Roll back yourself.
- In PostgreSQL any error ends the transaction: all that follows fails with `25P02` until the rollback. To go on after a
  duplicate use `ON CONFLICT` or a savepoint. MySQL and SQLite undo only the failed statement.
- Retry from BEGIN, with every read and decision, at most about five times, with a short random pause that grows. Not
  inside the transaction, and no mail or payment call in the repeated part.

## SQLite

Set on every connection, and WAL once for the file:

```sql
PRAGMA journal_mode = WAL;     -- stays with the file; not on network drives
PRAGMA busy_timeout = 5000;    -- milliseconds; node:sqlite starts with 0, Python with 5000
PRAGMA foreign_keys = ON;      -- node:sqlite does it for you, Python's sqlite3 does not
```

Start each transaction that will write with `BEGIN IMMEDIATE`. With a plain BEGIN, a transaction that has read first and then
wants to write fails at once with "database is locked" if another one wrote in between. The timeout does not help there, only
starting again does. With Python's `sqlite3` in its default mode, a BEGIN comes only before INSERT, UPDATE, DELETE and REPLACE,
so a SELECT before it stands outside the transaction: use `isolation_level=None` and write BEGIN IMMEDIATE and COMMIT yourself.

Copying the `.db` file of a running program loses what is in `-wal`. Use `VACUUM INTO 'copy.db'` or the backup call of the driver.

## Example: a number without gaps, one per request

A sequence or AUTO_INCREMENT leaves gaps when a transaction fails. For plain ids that is fine, keep it. Where the task asks for
numbers without gaps (often invoices), use a counter row; all writers of one scope then wait for each other.

```sql
CREATE TABLE counter (scope VARCHAR(40) PRIMARY KEY, value BIGINT NOT NULL);
CREATE TABLE invoice (
  request_key VARCHAR(80) NOT NULL UNIQUE,
  scope VARCHAR(40) NOT NULL,
  number BIGINT NOT NULL,
  UNIQUE (scope, number)
);

BEGIN;                                                       -- SQLite: BEGIN IMMEDIATE
INSERT INTO counter (scope, value) VALUES (:scope, 0) ON CONFLICT (scope) DO NOTHING;
SELECT value FROM counter WHERE scope = :scope FOR UPDATE;   -- SQLite: leave FOR UPDATE out
SELECT number FROM invoice WHERE request_key = :key;         -- found: COMMIT and return this one
UPDATE counter SET value = value + 1 WHERE scope = :scope;
INSERT INTO invoice (request_key, scope, number)
  SELECT :key, scope, value FROM counter WHERE scope = :scope;
COMMIT;
```

- The lock comes before the search for the key. The other way round, two equal requests both find nothing.
- MySQL: `ON DUPLICATE KEY UPDATE value = value` in place of `ON CONFLICT … DO NOTHING`, and expect 1213 now and then.
- Shorter, where a repeated request may take a new number: `INSERT INTO counter VALUES (:scope, 1) ON CONFLICT (scope) DO UPDATE SET value =
  counter.value + 1 RETURNING value` (PostgreSQL, SQLite), `UPDATE counter SET value = LAST_INSERT_ID(value + 1) WHERE …` and
  then `SELECT LAST_INSERT_ID()` (MySQL, MariaDB).

## Example: take one job

```sql
UPDATE job SET state = 'running', locked_until = now() + interval '5 minutes', tries = tries + 1
WHERE id = (
  SELECT id FROM job
  WHERE tries < 5 AND (state = 'waiting' OR (state = 'running' AND locked_until < now()))
  ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED
) RETURNING *;
-- when the work is done; 0 rows: the time ran out and another worker has the job
UPDATE job SET state = 'done' WHERE id = :id AND state = 'running' AND tries = :tries;
```

The time limit brings back jobs of a worker that died; a job that takes longer runs twice, so give more time than the longest one
needs or extend it while working. `tries` ends a job that kills each worker: list those with five tries as failed. In SQLite the same statement
works without `FOR UPDATE SKIP LOCKED` and with its own time functions. MySQL, and MariaDB before 13, have no UPDATE … RETURNING: SELECT … FOR UPDATE SKIP LOCKED,
UPDATE and COMMIT in one short transaction. Do the work after the commit, not while the row is locked.

## See that it holds

Start 20 threads or processes, **each with its own connection**, and let them begin together. Expect: 20 results, no error that
reaches the caller, 20 different numbers, counter = 20. Then send one key twice: same number, counter unchanged. On one shared
connection, or with SQLite `:memory:`, the test proves nothing.

Sources: postgresql.org/docs/current/transaction-iso.html and mvcc-serialization-failure-handling.html;
dev.mysql.com/doc/refman/8.4/en/innodb-error-handling.html and innodb-locking-reads.html; mariadb.com/docs (SET TRANSACTION);
sqlite.org/rescode.html and wal.html
