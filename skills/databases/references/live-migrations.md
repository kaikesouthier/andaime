# Changing tables that hold data or serve traffic

Versions as of December 2026: PostgreSQL 19, MySQL 8.4 and 9.7, MariaDB 11 and later, SQLite 3.55.

## The order while old code still runs

| Change | Release 1 | Between | Later release |
|---|---|---|---|
| New required column | add it nullable or with a constant default; code writes it | fill old rows | set NOT NULL |
| Rename, new type, split | add the new column; code writes both, reads the old one | fill old rows, compare both | read the new one; then stop writing the old one; then drop it |
| Drop a column or table | code no longer names it (an ORM model names all its columns) | check that nothing runs the old release | drop |
| New UNIQUE, CHECK, foreign key | code obeys the rule | find and repair rows that break it | add the constraint |

Fill only after the writing code is live, otherwise rows written in between stay empty.

Fill in portions, each its own transaction, so that a stop loses nothing and a second start goes on:

```sql
UPDATE orders SET total_minor = total * 100
WHERE id > :last AND id <= :last + 5000 AND total_minor IS NULL;
```

Done when `SELECT count(*) FROM orders WHERE total_minor IS NULL` gives 0 and stays 0 while the program runs.

## PostgreSQL

A waiting `ALTER TABLE` stands in the queue, and every later query on that table waits behind it. So one long SELECT plus
one fast ALTER stops the site. Give up early and try again:

```sql
SET LOCAL lock_timeout = '3s';   -- inside the migration's transaction, SET outside one; the default waits for ever
```

| Step | What it does | Better |
|---|---|---|
| `ADD COLUMN` nullable or with a constant default (`now()` too) | no rewrite | |
| `ADD COLUMN` with `clock_timestamp()`, `gen_random_uuid()`, identity, STORED | rewrites the table, nobody reads | add it nullable, `SET DEFAULT`, then fill |
| `ALTER COLUMN TYPE` | mostly a rewrite; `varchar` to `text` is not | new column |
| `SET NOT NULL` | reads the whole table under the strongest lock | see below |
| `ADD FOREIGN KEY` or `CHECK` | checks all rows; writes wait (foreign key: on both tables), with CHECK reads too | `NOT VALID`, then `VALIDATE CONSTRAINT` |
| `CREATE INDEX` | writes wait until it is built | `CREATE INDEX CONCURRENTLY` |
| `ADD UNIQUE` | builds the index under the strongest lock | unique index CONCURRENTLY, then `ADD CONSTRAINT … UNIQUE USING INDEX …` |

`VALIDATE` lets reads and writes go on, but only in a transaction of its own: in the same one, the lock of the first step is
still held. Put the two into two migrations.

NOT NULL without the long lock:

```sql
-- version 18 and later
ALTER TABLE t ADD CONSTRAINT t_c_nn NOT NULL c NOT VALID;
ALTER TABLE t VALIDATE CONSTRAINT t_c_nn;          -- next migration
-- before 18
ALTER TABLE t ADD CONSTRAINT t_c_nn CHECK (c IS NOT NULL) NOT VALID;
ALTER TABLE t VALIDATE CONSTRAINT t_c_nn;          -- next migration
ALTER TABLE t ALTER COLUMN c SET NOT NULL;         -- uses the check, no scan
ALTER TABLE t DROP CONSTRAINT t_c_nn;
```

`CREATE INDEX CONCURRENTLY` cannot run in a transaction. Switch the tool's transaction off for that one file: Django
`atomic = False`, Rails `disable_ddl_transaction!`, Alembic `with op.get_context().autocommit_block():`. If it fails or runs into a
timeout, an invalid index stays; `IF NOT EXISTS` then skips it and all looks well. Look for it, drop it, build again:

```sql
SELECT indexrelid::regclass FROM pg_index WHERE NOT indisvalid;
```

A new enum value (`ALTER TYPE … ADD VALUE`) cannot be used in the transaction that adds it. An enum value cannot be
removed; where the list changes often, a CHECK or a small table is easier.

## MySQL and MariaDB

- Every CREATE, ALTER and DROP commits by itself. If the third statement of a file fails, the first two stay, and a second
  run stops at the first one. One such statement per migration file.
- Name the way you expect, so that the server refuses instead of copying the table while writes wait:
  `ALTER TABLE t ADD COLUMN c INT NULL, ALGORITHM=INSTANT;` or
  `ALTER TABLE t ADD INDEX i (c), ALGORITHM=INPLACE, LOCK=NONE;`
- INSTANT: add or drop a column (64 times in 8.4, 255 from 9.1, until the table is rebuilt), change a default, add enum values at the end. INPLACE with writes going on: add an index,
  set NOT NULL, lengthen a VARCHAR, but not across 255 bytes. A new type is a COPY, and writes wait: use a new column.
  MariaDB from 11.2 can also do most copies with writes going on.
- A foreign key goes INPLACE only with `foreign_key_checks = 0`, and then old rows are not checked. Search for orphans first.
- DDL waits for every open transaction that touched the table, by default up to a year in MySQL, and new queries can pile up
  behind it. `SET SESSION lock_wait_timeout = 5;` and try again.

## SQLite

`ALTER TABLE` can rename a table or column and add or drop a column. A new column must not be UNIQUE, must not have
`CURRENT_TIMESTAMP` as default, and with NOT NULL needs a default. From 3.53 (April 2026) it can also add and remove NOT NULL
and CHECK; programs often bundle an older version, so ask `SELECT sqlite_version()`. All else is a rebuild:

```sql
PRAGMA foreign_keys = OFF;        -- outside any transaction, inside it does nothing
BEGIN IMMEDIATE;
CREATE TABLE item_new (…);        -- the full new form
INSERT INTO item_new (id, name) SELECT id, name FROM item;
DROP TABLE item;                  -- its indexes and triggers go with it
ALTER TABLE item_new RENAME TO item;
-- create indexes, triggers and views again
PRAGMA foreign_key_check;         -- must give no row, otherwise ROLLBACK
COMMIT;
PRAGMA foreign_keys = ON;
```

**The trap:** many runners open the transaction themselves. Then the first line does nothing, `DROP TABLE` counts as deleting
all rows, and `ON DELETE CASCADE` empties the child tables, `SET NULL` clears their column, both without an error.
`defer_foreign_keys` does not help. The runner has to switch foreign keys off before its BEGIN. See it: a test with one child
row per parent that counts the children afterwards.

- Before it, keep `SELECT type, name, sql FROM sqlite_schema WHERE sql LIKE '%item%'` and compare after it. A search by
  `tbl_name` misses the views.
- A view, or a trigger of another table, that names `item` stops the RENAME with "no such table". Drop those before the
  RENAME and create them again at the end.
- Python's `executescript()` opens no transaction: a script that fails in the middle stays half applied. Write BEGIN and
  COMMIT into the script and roll back on an error.

## Prisma

`prisma migrate dev --create-only --name …` writes the file without running it; correct the SQL (a rename!), then run
`migrate dev`. `db push` leaves no migration file. Does the folder give the model? In version 7:
`prisma migrate diff --from-migrations prisma/migrations --to-schema prisma/schema.prisma --exit-code` (0 same, 2 different; it
needs the shadow database of the config).

## Try the lock before others do

In a test database: session 1 `BEGIN; SELECT * FROM t LIMIT 1;` and leave it open; session 2 runs the migration; session 3
`SELECT 1 FROM t LIMIT 1`. Good: session 2 gives up after the limit and session 3 answers right after it.

Sources: postgresql.org/docs/current/sql-altertable.html and sql-createindex.html; dev.mysql.com/doc/refman/8.4/en/innodb-online-ddl-operations.html
and implicit-commit.html; sqlite.org/lang_altertable.html; prisma.io/docs/orm/reference/prisma-cli-reference
