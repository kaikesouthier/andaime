# Find where the time goes

Start outside and go in. Stop as soon as one part explains most of the time.

## 1. Server, line or size?

```
curl -s -o /dev/null -H 'Accept-Encoding: br, gzip' \
  -w '%{http_code} first byte %{time_starttransfer} total %{time_total} bytes %{size_download}\n' <url>
```

- First byte late: the server works or waits. Go on with 2.
- First byte early, total late: too many bytes, or the server sends slowly.
- `size_download` counts what went over the line. The same number without the header means that nothing is compressed.

## 2. Working or waiting?

Compare processor time with wall time (`time <command>`, or `top` while requests run). Little processor time in a slow request means that it waits: database, another service, a lock, a free connection. A processor profile shows nothing useful then. Put a timer around each outside call, or count the queries.

PostgreSQL says who waits for what, asked while it is slow: `SELECT pid, state, wait_event_type, wait_event, left(query, 80) FROM pg_stat_activity WHERE state <> 'idle';`. `Lock` means that another transaction holds it, often one that is `idle in transaction`: look there for a network call or a missing commit.

## 3. Count the queries

| Where | How |
|---|---|
| Django | `with self.assertNumQueries(3):` around the request in a test |
| SQLAlchemy | listen to the engine event `before_cursor_execute` |
| Python sqlite3 | `conn.set_trace_callback(seen.append)` |
| PostgreSQL, any language | in a test database `log_min_duration_statement = 0`, or `calls` in `pg_stat_statements` |

`pg_stat_statements` must be in `shared_preload_libraries` (restart). Sort by `total_exec_time`, not by `mean_exec_time`: a query of 2 ms that runs 40,000 times costs more than one of 3 s that runs once.

## 4. Read the plan

PostgreSQL: `EXPLAIN (ANALYZE, BUFFERS) <query>`. MySQL 8: `EXPLAIN ANALYZE <query>` (not for a change of one table). MariaDB: `ANALYZE <query>`. SQLite: `EXPLAIN QUERY PLAN <query>`.
All but SQLite's really run the statement. Use a copy, and around a change put `BEGIN; ... ROLLBACK;`.

| You see | It means |
|---|---|
| `Seq Scan` with a high `Rows Removed by Filter`; SQLite `SCAN` | no index fits the filter |
| `loops=5000` | time and rows are averages per loop: multiply by 5000 |
| estimated rows far from actual rows (10 times and more) | old statistics: run `ANALYZE <table>`, look again |
| `Sort Method: external merge Disk` | the sort does not fit in memory: index in the order asked for, or fewer rows |
| SQLite `USE TEMP B-TREE FOR ORDER BY` | it sorts by hand; an index can give the order |
| `Seq Scan` on a small table | right as it is |

Plans of a small table say nothing about a large one. Fill the table first, then run `ANALYZE`.

An index is there and not used: a function or a cast stands around the column (`lower(email)` needs an index on `lower(email)`), the pattern begins with `%`, or the filter leaves out the first column of the index (PostgreSQL 18 can step over one with few different values). Order of columns: those compared with `=` first, then the range or the sort.

PostgreSQL does not make an index for the referencing column of a foreign key. A slow delete in the parent table is often that.

`OFFSET 100000` reads and throws away 100,000 rows. For deep pages continue after the last key seen: `WHERE (created_at, id) < (?, ?) ORDER BY created_at DESC, id DESC LIMIT 50`.

`CREATE INDEX` in PostgreSQL stops writes until it is done. How to add one to a table in use: open `databases`.

## 5. Profile without a screen

- Python: `python -m cProfile -s tottime script.py | head -30`. For code that waits sort by `cumtime`.
- A Python tool that is slow before it does anything: `python -X importtime tool.py 2>&1 | sort -t'|' -k2 -n | tail`. Load the heavy modules where they are used.
- Python 3.15 and later: `python -m profiling.sampling run --mode=wall script.py` sees waiting too, `--mode=cpu` only work. A running process: `attach <pid>` instead of `run`, same Python version; the system may refuse it.
- Go: `go test -run='^$' -bench=<name> -cpuprofile cpu.out && go tool pprof -top cpu.out`.
- Java 21 and later: start with `-XX:StartFlightRecording=filename=run.jfr`, then `jfr view hot-methods run.jfr`.
- Node: `node --cpu-prof --cpu-prof-name=run.cpuprofile app.js`, then the script below. Node writes the file only when the process ends in order. For a server add `--import 'data:text/javascript,process.on("SIGTERM",()=>process.exit())'` and stop it with `kill <pid>`; the code stays as it is.

```js
// node top.mjs run.cpuprofile : own time per function
import fs from 'node:fs';
const { nodes, samples, timeDeltas } = JSON.parse(fs.readFileSync(process.argv[2]));
const own = {}, sum = {};
samples.forEach((id, i) => { own[id] = (own[id] ?? 0) + timeDeltas[i]; });
for (const { id, callFrame: f } of nodes) {
  const key = `${f.functionName || '(anonymous)'} ${f.url}:${f.lineNumber + 1}`;
  sum[key] = (sum[key] ?? 0) + (own[id] ?? 0);
}
for (const [key, us] of Object.entries(sum).sort((a, b) => b[1] - a[1]).slice(0, 15))
  console.log(Math.round(us / 1000), 'ms', key);
```

A tracing profiler such as cProfile makes small functions look dearer than they are. Use it to find the place, then time the change without it.

## 6. Memory

- Peak and present use on Linux: `grep -E 'VmHWM|VmRSS' /proc/<pid>/status`.
- Leak or only a full heap? Send the same 5,000 requests four times and note the memory after each round. It rises in the first round and then stays: no leak. It rises by the same amount every round: a leak.
- Usual holders: a map or list in module scope that only grows, a listener added per request, a timer never stopped, a cache without a limit.
- Which line holds it, in Python: `tracemalloc.start()`, `a = tracemalloc.take_snapshot()` before a round and `b` after it, then `print(*b.compare_to(a, 'lineno')[:5], sep='\n')`.
- More memory for the process only moves the crash. Do it when the data is really that large, and say why.

Sources (read 2026): postgresql.org/docs/current/using-explain.html, /pgstatstatements.html, /ddl-constraints.html; /monitoring-stats.html, /indexes-multicolumn.html; dev.mysql.com/doc/refman/8.4/en/explain.html; mariadb.com/kb/en/analyze-statement; sqlite.org/eqp.html; docs.python.org/3/library/profiling.sampling.html; nodejs.org/api/cli.html; docs.oracle.com, `jfr` command, JDK 21, and its `view.ini` in github.com/openjdk/jdk.
