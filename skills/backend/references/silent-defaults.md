# What gets through without an error

Tried with Python 3.14 and Node 24, or taken from the makers' documents, December 2026.

## Input that passes a check that looks right

| You write | It also accepts | Write instead |
|---|---|---|
| Python `int(s)` | `" 12 "`, `"1_000"`, `"+5"`, digits of other scripts | `re.fullmatch(r"[0-9]{1,5}", s)`, then `int`, then the range |
| Python `re.match(r"^\d{6}$", s)` | a line break at the end, digits of other scripts | `re.fullmatch(r"[0-9]{6}", s)` |
| Python `float(s)`, `json.loads` | `NaN`, `Infinity`, and `1e999` as infinity | `math.isfinite(x)` |
| `if x < low or x > high: refuse` | NaN, because each comparison with it is false | `if not (low <= x <= high): refuse` |
| Python `isinstance(x, int)` | JSON `true` | `type(x) is int` |
| Python `bool(s)`, JS `Boolean(s)` on a setting | `"false"` and `"0"` count as on | a list of allowed words, anything else is an error |
| Python `date.fromisoformat(s)` | `20261213`, `2026-W50-1` | check the form first |
| JS `Number(s)` | `""`, `" "`, `null`, `[]` become 0; `0x10`, `1e3`, `Infinity` | `/^[0-9]+$/.test(s)`, then `Number.isSafeInteger` |
| JS `parseInt(s, 10)` | `"12abc"` becomes 12 | the same |
| JS `new Date("2026-02-30")` | becomes 2 March in Node and Chrome | refuse if `isNaN(d)`, then compare `d.toISOString().slice(0, 10)` with the input; `toISOString` throws on an invalid date |
| JS `x \|\| 5` | replaces a real 0 or `""` | `x ?? 5` |
| Pydantic 2 model | `"123"` for a number, NaN and infinity; drops unknown fields | `Field(strict=True)` on the number fields of a JSON body, `allow_inf_nan=False`, `extra="forbid"`. Not strict for the whole model in FastAPI: it then refuses dates sent as text. Not for query values: they are always text |
| Go `json.Unmarshal` | a missing field is 0 or `""`; unknown fields are dropped | a pointer field; `Decoder.DisallowUnknownFields` |
| `?id=1&id=2` | first, last or a list, by library | read it once, pass on that one value |
| a day compared as text with a timestamp | `"2026-12-26T12:00" <= "2026-12-26"` is false, so the last day is missing | real times, `< start of the next day` in a named time zone |

Refusing unknown fields or strict types can break callers who send them today. Look at a real request first. A schema or
validation library that the project has comes before checks of your own.

Values to send for each field: missing, `null`, empty, only spaces, wrong type, both limits, one step outside each
limit, a very large number, a very long text, a reversed range, NaN and infinity for floats, a value outside the list,
and an id that belongs to somebody else. One table of cases in one test is enough.

## Calls that fail without saying so

| Call | What it hides | What to do |
|---|---|---|
| JS `fetch` | 404 and 500 are not errors | test `res.ok`; pass `signal: AbortSignal.timeout(ms)` |
| Python `requests` | the same, and it waits for ever | `raise_for_status()`; `timeout=(5, 30)`, which limits each wait, not the whole download |
| Go `http.Client` | the same; `Timeout` 0 is no limit | test `StatusCode`, set `Timeout` |
| Python `subprocess.run` | the exit code | `check=True`, or read `returncode`; add `timeout=` |
| shell `a \| b` | the failure of `a` | bash: `set -o pipefail` |
| bash `local x=$(cmd)` | the failure of `cmd`, also under `set -e` | `local x; x=$(cmd)` |
| JS `list.forEach(async ...)` | nobody waits, errors are lost | `for ... of` with `await`, or `Promise.all` |
| JS `Promise.allSettled` | it never fails | look at each `status` |
| Python `executor.submit(f)` | the exception, until `.result()` | keep the future and call `.result()` |
| Python `asyncio.create_task` | the exception; a task that nobody holds can vanish half done | `asyncio.TaskGroup`, or keep a reference and read the result |
| SQL `UPDATE`, `DELETE` | 0 rows changed is no error | read the row count |
| PostgreSQL `INSERT ... ON CONFLICT DO NOTHING RETURNING` | no row comes back on a conflict | read the existing row (from version 19 `DO SELECT` does it) |
| Next.js `redirect()` in a `try` | it works by throwing, so your `catch` stops it | call it after the `try` block |
| work started after the answer was sent | the caller has heard "ok" already | a job with a state that can be read |
| `row.get("x", "")`, `row?.x ?? ""` | that the query never selected `x` | read it so that a missing key fails |

To find them in your change, search the added lines (`BASE` is the commit you started from):

```
git diff "$BASE" | grep -nE '^\+.*(except( Exception.*)?:|\bcatch\b|\|\| |\?\? |or ""|or \[\]|\.get\([^)]*,|localhost|127\.0\.0\.1)'
```

Not every hit is a fault. For each one say when it happens and who would notice.

## Forcing a failure

Point the address of the other service at one of these and use the part once:

| Case | How |
|---|---|
| nobody listens | a port without a program |
| wrong answer in HTML | `python3 -m http.server 8099 --bind 127.0.0.1` in an empty folder: 404 for GET, 501 for POST |
| accepts and never answers | `python3 -c "import socket,time; s=socket.create_server(('127.0.0.1',8098)); time.sleep(300)"` |
| 200 with rubbish | a stand-in in the test that answers `{}`, an empty body, or a list where an object is expected |
| store fails | stop it, or rename the table in a test database |
| file fails | point the setting at a folder, or at half a file |

Taking away read rights proves nothing when the tests run as root: root reads the file all the same.

Expected each time: an error in the agreed form (502, 504 or 503 when a service behind you is at fault), one log line
with the cause, nothing half stored, and an answer within the time limit you set. Stop what you started.

Sources: docs.python.org/3/library/asyncio-task.html; pydantic.dev/docs (config, strict mode); github.com/fastapi/fastapi
(routing.py); developer.mozilla.org (fetch); requests.readthedocs.io (quickstart); pkg.go.dev/net/http;
pkg.go.dev/encoding/json; nextjs.org/docs (redirect); postgresql.org/docs/19/sql-insert.html.
