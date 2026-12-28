# Reading data and silent defaults

Versions named here are those of 2026. Sources stand at the end.

## First look at a file

```sh
head -c 1500 f.csv | cat -A        # separator, quotes, ^M line ends, M-oM-;M-? = byte order mark
wc -l f.csv                        # compare with the rows loaded; line breaks inside quotes explain a difference
duckdb -c "SUMMARIZE SELECT * FROM 'f.parquet'"      # also 'f.csv': type, min, max, quartiles, share of NULL
```

Without DuckDB, read everything as text first and turn it into types column by column, with a count of the losses:

```python
raw = pd.read_csv("f.csv", dtype=str, keep_default_na=False)
for c in raw.columns:
    print(c, "empty", (raw[c].str.strip() == "").sum(), "distinct", raw[c].nunique(),
          raw[c].value_counts().head(5).to_dict())

amount = pd.to_numeric(raw["amount"], errors="coerce")
bad = raw.loc[amount.isna() & (raw["amount"].str.strip() != ""), "amount"]
print(len(bad), "unreadable:", bad.unique()[:10])
```

Look at the most frequent values for stand-ins of "unknown": -1, 0, 999, 1900-01-01, "n/a", "-", "test". The first rows
are often the oldest: look also at some from the middle and the end. Is the file larger than half the memory, query it
with DuckDB instead of loading it, and try your code on one day first.

A warehouse that charges for bytes read: name the columns, filter on the partition column, ask for the size first
(BigQuery: `bq query --dry_run`). In BigQuery a `LIMIT` on a table without clustering costs as much as the whole table.

Prove what one row is, and guard each lookup:

```python
key = ["order_id", "line"]
print(df.duplicated(key).sum(), "doubled,", df[key].isna().any(axis=1).sum(), "without key")
m = orders.merge(customers, on="customer_id", how="left", validate="many_to_one", indicator=True)
assert len(m) == len(orders)
print(m["_merge"].value_counts())            # left_only = no partner
```

In R: `left_join(orders, customers, by = "customer_id", relationship = "many-to-one")` stops by itself. In SQL compare
`count(*)` before and after.

Keys that should match and do not: compare type, spaces, upper and lower case, leading zeros, and `123` against `123.0`.

## Reading traps

| In the file | What happens | Do |
|---|---|---|
| Codes, post codes, phone numbers | leading zeros are lost | read as text |
| Long ids with some rows empty | pandas makes the column float; above 2^53 (16 digits) ids change | text, or `dtype="Int64"` |
| The words NA, None, null, N/A | pandas reads them as missing; readr only NA and empty; base R only NA | pandas `keep_default_na=False, na_values=[""]`, readr `na = ""` |
| 03/04/2026 | pandas takes the format from the first value, month first if both fit; in `read_csv` a column that does not fit stays text without an error | `pd.to_datetime(col, format="%d/%m/%Y")` |
| 1.234,50 | text, or a wrong number | pandas `decimal=",", thousands="."`; readr `locale(decimal_mark = ",", grouping_mark = ".")` |
| `Ã¼` instead of `ü` | UTF-8 was read as Latin-1 | set the encoding when reading, do not repair letters |
| Byte order mark | Python's `csv` calls the first column `\ufeffid` | `encoding="utf-8-sig"` |
| Odd values far down | DuckDB guesses types from 20,480 rows, for .gz only from the start; readr from 1,000 | give the types; DuckDB `store_rejects = true`, then count `reject_errors`; readr `problems(df)` |
| Excel sheet | at most 1,048,576 rows, so a file with exactly that many is cut off; numbers keep 15 digits; total rows and notes sit between the data | count rows, search for "total", check long ids |
| Parquet time | either an instant or a local time without zone | `DESCRIBE SELECT * FROM 'f.parquet'` shows `WITH TIME ZONE` or not |

`ignore_errors`, `on_bad_lines="skip"` and `errors="coerce"` without a count are how rows get lost.

## Days and time zones

- PostgreSQL, column `timestamptz`: `(t AT TIME ZONE 'Europe/Berlin')::date`.
- PostgreSQL, column `timestamp` that holds UTC: `(t AT TIME ZONE 'UTC' AT TIME ZONE 'Europe/Berlin')::date`. With one
  `AT TIME ZONE` the shift goes the wrong way.
- pandas: `tz_localize` says which zone the values are in, `tz_convert` changes the zone. `utc=True` treats values
  without a zone as UTC, also when they were local.
- When the clocks go back an hour comes twice, when they go forward one is missing: `tz_localize` stops there. Choose
  `ambiguous=` and `nonexistent=` and count the rows. Such days have 25 or 23 hours, so "per hour" and "24 rows a day"
  do not hold.
- Use zone names, not fixed offsets. A small container may lack the zone data; Python then needs the package `tzdata`.
- Weeks: `%G-%V` belong together. `%Y-%V` puts 30 December 2024 into week 1 of 2024.

See it: take one event at 23:30 local time and one on the day of the clock change, and follow both to the result.

## Defaults that change a result

- **Empty keys in a join:** pandas and dplyr match an empty key with every other empty key; SQL and Polars do not. Remove
  them first, or in dplyr `na_matches = "never"`.
- **Empty group:** pandas `groupby` drops it; `dropna=False` keeps it.
- **Sum of nothing but missing:** 0 in pandas, and in R with `na.rm = TRUE`; NULL in SQL. pandas: `min_count=1`.
- **Standard deviation:** pandas and R divide by n - 1, NumPy by n unless `ddof=1`.
- **The first ten of a sorted list:** rows with equal values come in any order, so two runs differ. Sort by a second,
  unique column too.
- **`map` with a dictionary:** unknown values become missing. Count them afterwards.
- **SQL:** `NULL <> 'x'` is not true, so the row drops out; `NOT IN` a list that holds a NULL finds nothing. `count(col)`
  leaves out NULLs, `count(*)` does not.

pandas 3 (January 2026):

- Text columns have the type `str`, so `dtype == object` finds none.
- `df[mask]["b"] = 0` changes nothing. Write `df.loc[mask, "b"] = 0`.
- Times read from text are in microseconds, so `astype("int64")` gives numbers 1000 times smaller. Fix the unit with
  `.dt.as_unit("ns")` first.
- Month end in `resample` and `date_range` is `"ME"`, no longer `"M"`; quarter `"QE"`, year `"YE"`. Periods
  (`to_period`, `period_range`) keep `"M"`, `"Q"`, `"Y"`.

R:

- `sample(x)` with one number in `x` draws from 1 to x. Use `x[sample.int(length(x))]`.
- `as.numeric(f)` of a factor gives the level numbers. Use `as.numeric(as.character(f))`.
- `1:length(x)` runs over 1 and 0 when `x` is empty. Use `seq_along(x)`.
- `df$val` on a plain data frame also finds the column `value`. Use `df[["val"]]`.

## Sources

pandas.pydata.org/docs (read_csv, merge, to_datetime, groupby, timeseries, whatsnew 2.0.0, 2.2.0 and 3.0.0),
duckdb.org/docs (CSV auto detection, faulty CSV files, summarize), docs.cloud.google.com/bigquery (best practices for
costs), readr.tidyverse.org and dplyr.tidyverse.org (reference), stat.ethz.ch/R-manual (read.table, sample, factor),
postgresql.org/docs (functions-datetime), docs.python.org (zoneinfo, datetime), parquet.apache.org (logical types),
support.microsoft.com (Excel specifications and limits).
