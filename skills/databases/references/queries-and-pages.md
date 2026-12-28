# Paging, plans and indexes

## Paging by position in the sort (keyset)

Sort newest first, ties broken by the unique id. The cursor carries both values of the last row shown.

```sql
-- first page
SELECT id, created_at, title FROM entry
WHERE account_id = :account
ORDER BY created_at DESC, id DESC LIMIT :one_more;   -- page size + 1, added in the program: MySQL allows no sum here

-- next page, PostgreSQL and SQLite
  AND (created_at, id) < (:created_at, :id)

-- next page, MySQL and MariaDB, and always when the directions are mixed (with id ASC: id > :id)
  AND (created_at < :created_at OR (created_at = :created_at AND id < :id))
```

Index for it: `(account_id, created_at, id)`. Databases read an index backwards too, so DESC in the index is only needed when the
directions are mixed. In MySQL, write the long form also for equal directions: with the short one it often uses only part of the index. For the
long form in PostgreSQL put `created_at <= :created_at AND` in front, so that it can start at the right place in the index.

What goes wrong:

- **Fetch one row more than the page.** If it is there, there is a next page; do not show it. `rows == size` alone gives an
  empty last page.
- **The type of the cursor.** A number that travels as text must come back as a number. Otherwise 9 stands after 10.
- **Lost precision.** PostgreSQL keeps microseconds, a JavaScript `Date` only milliseconds. A cursor made from the `Date`
  repeats or jumps rows. Select the time as text for the cursor (`created_at::text`), or sort by an id that rises.
- **NULL in the sort column.** A comparison with NULL is never true, so these rows vanish. Sort by
  `COALESCE(done_at, <far date>)` with an index on the same expression, or make the column NOT NULL. NULLs come last with ASC
  in PostgreSQL and first in SQLite and MySQL.
- **A column that changes while people page** (`updated_at`, a score): rows move, and one may be missed or seen twice. Page by
  something fixed, or say that it is so.
- **Filters.** The same filters must come with each page. A cursor for another filter or sort is refused with a clear error, and so
  is a broken one; it does not start again at page 1.
- A cursor is input from outside: bound as a parameter, and access is checked on each page.

`LIMIT … OFFSET` is right for short lists and where people jump to page 7. It needs the unique last sort column too. It
gets slower with depth, and rows added in between shift the pages.

Test: ids 8 (oldest), 9, 10, 11 (these three at the same time), 100 (newest); page size 2. Put all pages together: exactly
`[100, 11, 10, 9, 8]`, three pages, the last one without a cursor. Without row 100 it is two pages, no empty third. Once more
while a new row is added after page 1.

## Which index

- Take the real query. Columns compared with `=` first, then the one column with a range or the sort, then what only has to be
  read. `WHERE account_id = ? AND state = ? ORDER BY created_at` wants `(account_id, state, created_at)`.
- An index on `(a, b)` also serves `a` alone, so a second one on `(a)` is mostly waste. For `b` alone do not count on it.
- Few rows of many (`state = 'waiting'`): in PostgreSQL and SQLite a partial index `… WHERE state = 'waiting'`. The query
  must contain the same condition written out; PostgreSQL cannot match it to a parameter (`state = $1`).
- The child side of a foreign key: PostgreSQL and SQLite need it by hand, or each delete of a parent reads the whole child table.

The index is there but not used, because:

- a function stands around the column: `date(created_at) = …`, `lower(email) = …`. Write a range (`>= day AND < next day`) or an
  index on the expression;
- `LIKE '%x'` starts with a wildcard. `LIKE 'x%'` works in PostgreSQL only with collation C or an index with
  `text_pattern_ops`; in SQLite not with a plain index;
- MySQL compares a text column with a number (`phone = 123`): bind it as text;
- the table is small or most rows match. Then reading all of it is right; leave it.

`x NOT IN (SELECT y …)` gives no row at all as soon as one `y` is NULL. Use `NOT EXISTS`.

Children for a page of parents: one second query with `WHERE parent_id IN (…)`, and none when the page is empty (`IN ()` is an error
outside SQLite). A join before the LIMIT counts child rows, not parents, and the page gets too short.

## Reading the plan

| Product | Command | A bad sign |
|---|---|---|
| PostgreSQL | `EXPLAIN (ANALYZE, BUFFERS) SELECT …` | `Seq Scan` with a large `Rows Removed by Filter`; estimated and actual rows differ by ten times or more; `Sort` below a small `Limit` |
| MySQL | `EXPLAIN ANALYZE SELECT …` | `Table scan`; in plain EXPLAIN `type: ALL`, `Using filesort` |
| MariaDB | `ANALYZE SELECT …` | `r_rows` far above the rows you need, `type: ALL` |
| SQLite | `EXPLAIN QUERY PLAN SELECT …` | `SCAN` of a large table, `USE TEMP B-TREE FOR ORDER BY` |

- ANALYZE **runs** the statement. For UPDATE or DELETE in PostgreSQL: BEGIN, look, ROLLBACK.
- Time and rows in PostgreSQL are for one loop: multiply by `loops`.
- Good looks like this: the rows read are about the rows given back, and the work stays the same when the table is ten times larger.
- Do not write a test that compares the text of a plan word by word; it changes with versions. Check that the name of the index is in it.

## Enough rows to see something

At least 100,000, spread as in real life (many accounts, one very large), then refresh the statistics with `ANALYZE` (MySQL
`ANALYZE TABLE t`):

```sql
-- PostgreSQL
INSERT INTO entry (account_id, created_at, title)
SELECT 1 + i % 500, now() - i * interval '1 minute', 'row ' || i FROM generate_series(1, 200000) AS i;
-- SQLite; MySQL 8 with INSERT first, CONCAT and its own time functions,
-- after SET SESSION cte_max_recursion_depth = 200000 (the default stops at 1000)
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200000)
INSERT INTO entry (account_id, created_at, title)
SELECT 1 + i % 500, strftime('%Y-%m-%dT%H:%M:%SZ', 1767225600 - i * 60, 'unixepoch'), 'row ' || i FROM n;
```

Put the time before and after, the plan and the number of rows into your report. Do not commit the filling script unless
the task asks for one.

Sources: postgresql.org/docs/current/using-explain.html, indexes-multicolumn.html and functions-comparisons.html;
dev.mysql.com/doc/refman/8.4/en/row-constructor-optimization.html and type-conversion.html; sqlite.org/eqp.html
