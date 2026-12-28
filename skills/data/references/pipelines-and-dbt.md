# Pipelines that run again, and dbt

Versions named here are those of 2026. Sources stand at the end.

## Choose how a run writes

| Data | Way | What to watch |
|---|---|---|
| Events with a date | delete the day and insert it again, in one transaction | the day is cut in one fixed zone |
| Records that change and have a key | upsert by key, only if the new row is newer | deleted records stay: compare the keys with a full extract now and then |
| A small table | build it new beside the old one, then swap | readers never see it empty |
| Files | one folder per slice, the folder is replaced | see the Parquet traps below |
| Delivered files | note name and checksum of each file loaded, in the same transaction | the same file under a new name |

Upsert that an old delivery cannot spoil (PostgreSQL, SQLite):

```sql
INSERT INTO customer (id, name, updated_at) VALUES (…)
ON CONFLICT (id) DO UPDATE SET name = excluded.name, updated_at = excluded.updated_at
WHERE excluded.updated_at > customer.updated_at;
```

## "Everything since the last run"

- Take the mark from the data (highest `updated_at` that was stored), not from the clock of your machine, and store it in
  the transaction that writes the rows.
- Rows with the same time as the mark, and rows that were committed late, are missed with `>`. Read again from a bit
  before the mark (hours or days, measured from the real delay between event and arrival) and let the upsert take care
  of the repeats.
- The time of the event decides the day in a report, the time of arrival decides what to load. Keep both columns. A row
  that arrives late means that its old day is built again.

## Parquet traps

- pandas `to_parquet(path, partition_cols=[…])` gives its files new random names in every run. The second run leaves the
  first files there, and each row counts twice. With pyarrow pass `existing_data_behavior="delete_matching"`. It clears
  only the partitions that appear in the new data: a day that has become empty keeps its old rows.
- DuckDB's partitioned `COPY` stops when the folder exists. `APPEND` doubles rows like the case above. `OVERWRITE` and,
  on a local disk, `OVERWRITE_OR_IGNORE` remove what is in the folder, other days too. Write one day into its own folder.
- One single file: write `x.parquet.tmp` in the same folder, check it, then `os.replace("x.parquet.tmp", "x.parquet")`.

## Checks that stop the run

Run them on the new data before the swap, and end with a code other than 0:

- key unique and never empty; the fields that later steps need are filled;
- count and one sum equal to the source for the same slice;
- count not far from earlier slices. Take the limit from the history with room to grow (half the lowest and twice the
  highest same weekday of the last eight weeks), and name it in the message with the value found;
- rows set aside go to a table with the reason. Read = new + changed + unchanged + set aside; the run prints this line.

An alert nobody acts on is no check. A fault in a side column may warn; a doubled key must stop.

## Try these before you hand in

In a test schema or folder, those that your change can touch: 1. The same day twice. 2. Stop it in the middle, then
repeat. 3. Day 2, then day 1 again. 4. A record corrected at the source. 5. A row that arrives three days late. 6. An
empty delivery. 7. A new column and a missing one. After each: count, sum and number of doubled keys.

## dbt

- `dbt debug` first: the target must be your own schema, not production.
- Test inputs such as `values`, `to` and `field` stand under `arguments:` (possible from 1.10.5, required in version 2).
- Each model says in its description what one row is, and has `unique` and `not_null` on that key. Both are needed:
  `unique`, `relationships` and `accepted_values` pass over NULL.
- `dbt build` runs models and tests in order and skips what depends on a failed test. `dbt run` tests nothing.
- **Incremental without `unique_key`** appends on most databases, and `merge` without one does the same. A NULL in a
  key column never matches, so the row comes in again: build the key from filled columns.
- **Filter of the incremental part:** go back some days before the highest stored time when rows can arrive late
  (PostgreSQL form; elsewhere `dbt.dateadd`):

```sql
{{ config(materialized='incremental', unique_key='order_id') }}
select order_id, status, updated_at from {{ ref('stg_orders') }}
{% if is_incremental() %}
where updated_at >= (select coalesce(max(updated_at), '1900-01-01') from {{ this }}) - interval '3 days'
{% endif %}
```

- **Changed logic of an incremental model** holds only for new rows until someone runs `--full-refresh`. A new column
  does not even appear, because `on_schema_change` is `ignore` by default. Write in the report that the refresh is
  needed and what it rebuilds.
- **microbatch** takes all times as UTC, goes back one batch by default (`lookback`), and reads a source in full for each
  batch if that source has no `event_time`.
- Unit tests of an incremental model: one case with `is_incremental: true` and one with `false`. `expect` holds the rows
  that will be written, not the table afterwards.

See that an incremental model is right: build it twice in your own schema and compare count and sums; then
`--full-refresh` and compare again. A difference between the two ways is the fault. `dbt parse` proves only that the
project can be read. If you have no database for the project, say which commands did not run.

## Sources

docs.getdbt.com (incremental models, incremental strategy, microbatch, data tests, unit tests, build),
arrow.apache.org/docs/python (`write_to_dataset`), duckdb.org/docs (partitioned writes), postgresql.org/docs (INSERT).
