---
name: data
description: Analysis, pipelines, dbt, notebooks, charts, statistics, classic prediction models. For work whose result is a number, a table or a chart.
metadata:
  for: "*.ipynb *.parquet **/dbt/** *.R *.Rmd"
---

# Data

A wrong number looks like a right one. Done means: a run that anyone can repeat makes every number, and you counted what
was lost on the way.

## Look before you write code

- For each table: ten raw lines, rows, types; for the columns you use the share of missing, lowest, highest and most
  frequent values. Never print whole tables. If the warehouse charges for reading, take one day; `LIMIT` rarely helps.
- Read a notebook with `jupyter nbconvert --to script --stdout x.ipynb`; the raw file is full of pictures.
- Say what one row is ("one line per order and product") and prove it: rows = distinct keys, no key empty.
- Write each measure as one sentence: which rows, which period and time zone, cancelled and test records in or out. If
  the task leaves this open, choose, and say so.
- Data not there? Say so. Invented rows belong in tests, never under a result.

## What goes wrong most

- **A join multiplies rows.** The side you look up in has one row per key. See it: after a left join the row count and
  the sum of one amount are as before; in pandas `validate="many_to_one"` checks it. Two lists under one parent (order
  lines and payments): sum each per parent first, then join. `DISTINCT` afterwards only hides the fault. Count keys
  without a partner on both sides.
- **Rows vanish.** Filters, inner joins, `dropna`, `errors="coerce"`, `<>` and `NOT IN` on NULL, a WHERE on the right
  table of a LEFT JOIN, `groupby` with an empty key. Print rows in, rows out and the reason for each step.
- **Doubled rows removed blindly.** First find out why: a file loaded twice, or several versions of one record? Of
  versions keep the newest by a named column, and a second one decides ties.
- **Missing becomes zero.** Not measured, does not apply and zero are three things: fill only where you know which. Show
  the share of missing beside an average.
- **Reading changes values.** 00712 becomes 712, the country NA becomes empty, 03/04 becomes March. Read codes as text,
  give the date format, count what could not be read.
- **Days cut in the wrong zone.** Convert to the zone of the business, then take the date. Periods are `>= start` and
  `< next start`. An unfinished last period is left out or marked.
- **Units mixed.** Unit in the name of new columns (`weight_kg`, `share_pct`), converted once at entry. See it: compare the
  median per source; a factor of 100 or 1000 is a unit.
- **Average of averages.** A rate is all orders divided by all visits, not the mean of the group rates, unless each
  group is to count the same.

## You change a number that exists

Run old and new on the same data, join the results by key and explain each difference. A pure rebuild has none. A new
meaning changes past figures too: say which.

## A pipeline runs twice

- A run replaces a whole slice (a day, a file) or upserts by key; it does not append. The date is a parameter, no
  `today()` inside. See it, not in production: one day twice, then a run stopped midway and repeated: same count and sums.
- Write beside, check, then swap in. Checks stop the run: key unique, required fields filled, sum equal to the source.
  Empty or suddenly small input stops it too.
- A single analysis needs only a script and untouched source files.

## Results and charts

- Beside a comparison stand the number of cases and the interval of the difference. Many rows of one person are not many
  cases. Say how many comparisons you tried.
- "Goes along with", not "causes", unless chance decided who got what.
- Open every chart as a picture in its final size. Bars start at zero, units on the axis, no second y axis.

## Notebooks

- One that others wrote: before you run it, look for cells that write to or delete from real systems.
- Hand in only what ran from top to bottom in a fresh kernel:
  `jupyter nbconvert --to notebook --execute --inplace x.ipynb`. Cannot run here? Say so and leave no old outputs that
  look new. If the project stores notebooks without outputs, run a copy. No personal data in the outputs.
- Write the conclusions after the last run, and check each number in the text against a cell.

## Prediction models

- Split before you fill gaps, scale, balance or choose features. Split as it will be used: by time for the future, by
  person if one person has several rows, by chance only for independent rows.
- Ask of each feature: was it known at the moment of prediction? A result near perfect is a leak until shown otherwise.
- Put a simple rule beside it: most frequent class, last value, today's practice. Choose on the training part; use the
  test set once.

## Before you hand in

- Hold the first rows of each output against the task: columns, order, rounding, period.
- Check one total against something outside your code: the source system, a published figure, three cases counted by
  hand. Report the check, the rows left out and what the data cannot say.

## More

- `references/reading.md`: an unknown file, an odd number, days and time zones, silent defaults of tools.
- `references/pipelines-and-dbt.md`: a job that writes the same tables or files again, or dbt.
- `references/compare-and-chart.md`: comparing groups or periods, an A/B test, a chart.
- `references/models.md`: training, judging or handing over a model.
