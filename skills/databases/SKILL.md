---
name: databases
description: Tables, constraints, migrations, transactions, locks, indexes, paging. For a change to a schema, a migration or the SQL a program runs.
metadata:
  for: "*.sql **/migrations/** **/schema.prisma **/alembic/** db/**"
---

# Databases

First find out which product and version runs in production (`SELECT version()`, `SELECT sqlite_version()`) and how the
project applies migrations. Try your SQL on that product; if it is not at hand, say so in your result. SQLite in a test
proves nothing about locks or types elsewhere.

## What comes back most

- **Stored, but not read back.** The value stays in memory only, or the start sets it to its default again. See it:
  store a row with NULLs and with values that are not the defaults, stop the program, start it on the same database,
  read it back.
- **Settings that only the test's connection has.** In SQLite, `foreign_keys`, `busy_timeout` and the driver's switch
  for reading columns by name (`row_factory`) belong to each connection. Open every connection, also in tests, through
  one function that sets them. See it: search for other connect calls.
- **Read first, write later.** Two requests read the same value and both write. Let one statement decide:
  `UPDATE … SET stock = stock - 1 WHERE id = ? AND stock > 0`, then check that one row changed; or a UNIQUE constraint
  with an upsert. Store a running number under the key of its request, so that a repeat gets the same one. See it: start
  20 at once, each with its own connection. A script that one person starts by hand needs no such test.
- **A rule that only the code keeps.** "Unique", "never negative", "append-only" belong in the database: NOT NULL,
  UNIQUE, CHECK, FOREIGN KEY, a trigger. See it: run the forbidden statement directly and expect an error. The program
  turns that error into a clear answer, not a crash.
- **The schema in two places.** No CREATE or ALTER TABLE outside the migrations. A small program without migrations has
  one function that creates the tables, but `CREATE TABLE IF NOT EXISTS` adds no column to a file that exists: keep a
  version (`PRAGMA user_version`) and ALTER. See it: start on a database made by the last release.
- **A commit added or demanded by belief.** In Python's `sqlite3` the default needs `commit()` after a write; with
  `isolation_level=None` each statement is stored at once unless you wrote BEGIN. See it: write, then read through a
  second connection.
- **Pages that repeat or lose rows.** The sort needs a unique last column, and the cursor holds all sort values with
  their types. Ids compared as text put 9 after 10. See it: page size 2 over five rows with ids 9 and 10 and two equal
  sort values; each row comes once and the last page ends.
- **One query per row of a list.** See it: count the statements for 2 rows and for 50; the number is the same.

## Migrations

- Files numbered by hand: take the next number after the newest on the main branch, and look again before you hand in.
  Never edit a migration that has run elsewhere, write a new one.
- Run it on tables with rows: NULLs, duplicates, a child row for each parent. Count the rows of the changed table
  **and of the tables that point to it** before and after.
- Read generated SQL. Tools that compare models write a rename as "drop column, add column", and the data is gone.
  Write a rename. If a tool offers to reset the database or to accept data loss, stop: only a database you
  made for this task may be emptied.
- Changing the model without a migration file is half a change. See that both agree: `alembic check`,
  `manage.py makemigrations --check`, `prisma migrate diff … --exit-code`.
- SQLite: rebuilding a table while `foreign_keys` is on empties child tables with ON DELETE CASCADE, without an error.
  Open `references/live-migrations.md` first.
- If the old program still runs while you migrate, each step must suit old and new code: add, fill, switch, and remove
  in a later release. For a small table without traffic one plain migration is right.

## Transactions

- No network call and no waiting for a person inside one.
- A transaction does not make "read, decide, write" safe at the default level. Lock the row you decide on
  (`FOR UPDATE`; in SQLite `BEGIN IMMEDIATE`) or put the condition into the write.
- After a deadlock or serialization error run the whole transaction again, reads included, a few times.

## Columns

- Time: one instant type and one format per column, in UTC. SQLite stores any text, so `2026-13-40` and mixed formats
  get in and sort wrongly: check before writing.
- Money (`money`): never a float. SQLite stores `DECIMAL(10,2)` as one, so take whole minor units there.

## Indexes

- An index follows a query: equality columns first, then the sort or range column. Look at the plan with 100,000 rows,
  not ten. PostgreSQL and SQLite do not index foreign key columns by themselves.
- No index without a query that uses it, and none for a table that stays small.

## More

- `references/live-migrations.md`: a table with data or traffic changes, or SQLite must rebuild one.
- `references/concurrency.md`: counters, numbers without gaps, job claims, isolation levels, errors to retry.
- `references/queries-and-pages.md`: paging, a slow query, reading a plan, filling test rows.
- `references/products.md`: where the products differ, column types, append-only triggers, old MySQL tables.
