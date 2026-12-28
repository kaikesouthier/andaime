# Where the products differ

As of December 2026 (PostgreSQL 19, MySQL 8.4 and 9.7, MariaDB 11 and later, SQLite 3.55).

| | PostgreSQL | MySQL | MariaDB | SQLite |
|---|---|---|---|---|
| CREATE and ALTER in a transaction | yes, can be rolled back | no, commits by itself | no, commits by itself | yes |
| Foreign keys | always | InnoDB. `REFERENCES` behind the column is ignored without a word in 8.4, works in 9.7: write `FOREIGN KEY (…) REFERENCES …` | works in both forms | only after `PRAGMA foreign_keys = ON`, per connection |
| Index on the foreign key column | by hand | by itself | by itself | by hand |
| CHECK | yes | from 8.0.16, before that ignored | yes | yes |
| Wrong type or too long | error | error in strict mode (the default) | error in strict mode (the default) | stored as it is, except in STRICT tables |
| `'Ana' = 'ana'`, also for UNIQUE | different | the same by default | the same by default | different |
| Upsert | `ON CONFLICT (…) DO UPDATE SET x = excluded.x` | `… VALUES (…) AS new ON DUPLICATE KEY UPDATE x = new.x` | `ON DUPLICATE KEY UPDATE x = VALUES(x)` | as PostgreSQL |
| RETURNING | yes | no | INSERT, DELETE, REPLACE; UPDATE from 13.0 | from 3.35 |
| `FOR UPDATE`, `SKIP LOCKED` | yes | yes | yes | syntax error: `BEGIN IMMEDIATE` |
| Index over part of the rows | `WHERE …` | no | no | `WHERE …` |

- Several NULLs fit into a UNIQUE column in all four. PostgreSQL from 15 has `UNIQUE NULLS NOT DISTINCT`.
- A CHECK whose result is NULL passes. `CHECK (price > 0)` lets NULL in: add NOT NULL.
- "Unique among those not deleted": in PostgreSQL and SQLite a unique index with `WHERE deleted_at IS NULL`; the upsert must
  repeat that condition: `ON CONFLICT (email) WHERE deleted_at IS NULL`. In MySQL from 8.0.13 a unique index on
  `((CASE WHEN deleted_at IS NULL THEN email END))`, in MariaDB the same expression as a generated column with UNIQUE.
- `ON CONFLICT DO NOTHING RETURNING …` gives no row when the row was there. Read it afterwards; PostgreSQL 19 has
  `ON CONFLICT (…) DO SELECT RETURNING …`.
- `INSERT OR REPLACE` (SQLite) and `REPLACE` (MySQL) delete the old row first: columns you do not name are lost and child rows
  may be deleted with it. Use the upsert.
- MySQL `INSERT IGNORE` turns other errors into warnings as well. Do not use it to skip duplicates.
- Text that only differs in case: decide it. For addresses that count as one, store them in lower case or put a unique index on
  `lower(email)`. For codes and tokens in MySQL, give the column `COLLATE utf8mb4_bin`.

## Time

| Product | A moment | Trap |
|---|---|---|
| PostgreSQL | `timestamptz` | `timestamp` drops the `+02` of the input without a word. `timestamptz` does not keep the zone it was given. |
| MySQL, MariaDB | `DATETIME(6)`, written in UTC | `TIMESTAMP` is converted by the time zone of the connection; in MySQL it ends in January 2038. Without `(6)` fractions of a second are lost. |
| SQLite | TEXT in one form such as `2026-03-01T09:30:00Z`, or INTEGER seconds | `CURRENT_TIMESTAMP` writes `2026-03-01 09:30:00`. Mixed with the form above, comparing and sorting go wrong. |

- A day (birthday, due date) is a `DATE`, not a moment at midnight.
- An appointment in the future at a place: local date and time plus the zone name (`Europe/Lisbon`). Rules for zones change, and
  a UTC value calculated today would then be wrong.
- One clock: let either the database or the program set the times of one table, not both.

## Money and large numbers

- Whole minor units in BIGINT with a `currency CHAR(3)` beside it. The number of decimals depends on the currency (JPY 0, KWD 3).
  Prices below one minor unit and rates: `NUMERIC(20,8)`. Never FLOAT or REAL. In SQLite INTEGER, since DECIMAL becomes a float.
- The usual PostgreSQL driver for Node gives BIGINT, `COUNT(*)` and NUMERIC as **text**: `total + 1` becomes `"51"`. Convert at
  the place where the row is read, and test it with a real row.

## SQLite tables that check their types

`CREATE TABLE … ( … ) STRICT` (from 3.37) refuses text in an INTEGER column; allowed types are INT, INTEGER, REAL, TEXT, BLOB and
ANY. Dates still need a check: `CHECK (day IS date(day))` refuses `2026-13-40`. A `TEXT PRIMARY KEY` accepts NULL
unless the table is STRICT or says NOT NULL. A deleted highest `INTEGER PRIMARY KEY` is given out again; `AUTOINCREMENT` prevents it.

## Append-only, kept by the database

```sql
-- SQLite
CREATE TRIGGER log_no_update BEFORE UPDATE ON log BEGIN SELECT RAISE(ABORT, 'log is append-only'); END;
CREATE TRIGGER log_no_delete BEFORE DELETE ON log BEGIN SELECT RAISE(ABORT, 'log is append-only'); END;
PRAGMA recursive_triggers = ON;   -- on every connection; without it INSERT OR REPLACE deletes past the trigger

-- PostgreSQL
CREATE FUNCTION refuse_change() RETURNS trigger LANGUAGE plpgsql AS
$$ BEGIN RAISE EXCEPTION '% is append-only', TG_TABLE_NAME; END $$;
CREATE TRIGGER log_no_change BEFORE UPDATE OR DELETE OR TRUNCATE ON log
FOR EACH STATEMENT EXECUTE FUNCTION refuse_change();

-- MySQL, MariaDB: the same once more for DELETE
CREATE TRIGGER log_no_update BEFORE UPDATE ON log
FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'log is append-only';
```

In MySQL and MariaDB, TRUNCATE and deletes that come from a parent (`ON DELETE CASCADE`) do not start triggers: no cascade on such a
table, and the program's user gets only INSERT and SELECT on it. Test UPDATE, DELETE and, in SQLite, INSERT OR REPLACE; and that
`INSERT … ON CONFLICT DO NOTHING` still passes, if the program repeats inserts. A BEFORE INSERT trigger that looks for the key breaks that.

## Old MySQL tables

Look first: `SHOW CREATE TABLE t`.

- `ENGINE=MyISAM`: no transactions and no foreign keys, both without an error. A ROLLBACK leaves the rows there.
- `utf8` or `utf8mb3`: at most three bytes for a character, so an emoji is refused or cut. New tables: `utf8mb4`. Two columns with
  different character sets or collations join slowly or not at all.
- Dates `0000-00-00`: the default mode of today refuses them, so an ALTER that copies the table can stop. Count them before.
- Changing engine or character set copies the whole table. That is its own task, not a side effect of yours.

Sources: postgresql.org/docs/current (ddl-constraints, sql-insert, datatype-datetime); dev.mysql.com/doc/refman/8.4/en
(ansi-diff-foreign-keys, insert-on-duplicate, datetime); mariadb.com/docs; sqlite.org (stricttables, lang_conflict, foreignkeys)
