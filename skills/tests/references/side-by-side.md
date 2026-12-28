# Side by side: servers, databases, clocks, chance

## Start the product for a test

The program binds port 0, writes the port it got, and the test reads it. Works with Go, Node, Python, Java and Rust
sockets and with `uvicorn --port 0`. This helper is for Python's `unittest`; the points below it hold in any language.

```python
def start(test, args, ready=r"port (\d+)", limit=30):
    folder = tempfile.TemporaryDirectory()
    test.addCleanup(folder.cleanup)
    log = Path(folder.name, "log")
    with log.open("wb") as out:                      # a file, not a pipe
        p = subprocess.Popen(args, stdout=out, stderr=subprocess.STDOUT)
    test.addCleanup(stop, p)
    end = time.monotonic() + limit
    while time.monotonic() < end:
        said = log.read_text(errors="replace")
        if p.poll() is not None:
            test.fail(f"server ended with {p.returncode}:\n{said}")
        if m := re.search(ready, said):
            return int(m[1])
        time.sleep(0.05)
    test.fail(f"no port within {limit} s:\n{said}")

def stop(p):
    p.terminate()
    try:
        p.wait(10)
    except subprocess.TimeoutExpired:
        p.kill(); p.wait()
```

- A short sleep inside a loop that looks at a condition is right. A sleep in place of the condition is the fault.
- Into a file or a pipe Python and C programs hold their output back, and the line with the port never comes. Flush after
  it: `print(..., flush=True)`, or start with `PYTHONUNBUFFERED=1`.
- A pipe nobody reads is full after 64 KiB on Linux; then the server stands still in the middle of the test.
- Ask first whether your process still lives. If it died because its port was taken, the answers come from another
  test's server.
- A shell or `npm run` in front of the server may take the signal and leave the server running. Start the server itself, or
  give it its own process group (`start_new_session=True`) and end the group (`os.killpg`).
- Some tools take the next free port without failing when theirs is taken (Vite does; `--strictPort` stops it). Read the
  port from the output, never assume it.
- The program knows only a fixed number? Teach it to accept 0, if the task allows. Else give each worker its own number
  from the runner (`TEST_PARALLEL_INDEX`, `PYTEST_XDIST_WORKER`) and fail when it is taken.
- A Unix socket in the test's folder needs no port. Its path has room for 107 characters on Linux, so keep the folder
  short.

## Databases

- Use the product that runs in production. SQLite in its place takes text in a number column, ignores the length of
  `VARCHAR(20)` and checks no foreign key unless it is told to, so refusals go untested.
- Each test, or each worker, has its own database. On PostgreSQL build one with all migrations, close every connection to
  it, then `CREATE DATABASE t_17 TEMPLATE t_base`. It fails while anybody is connected to `t_base`.
- "Roll back after each test" is fast, but nothing is ever committed: work that starts after the commit does not start,
  deferred constraints are not checked at a commit, a second connection sees nothing. Tests about those, and about two
  at once, commit for real in a database of their own.
- MySQL and MariaDB commit by themselves before and after `CREATE TABLE`, `ALTER TABLE` and the like. A rollback later
  does not take back what was written before.
- Sequences do not go back with a rollback. Never assert that the id is 1.
- SQLite `:memory:` is a new empty database for each connection. With a pool or a second process use a file in the test's
  folder.
- No server there, but PostgreSQL's programs are? On Debian and Ubuntu they lie in `/usr/lib/postgresql/<version>/bin`,
  not in the `PATH`. They refuse to run as root: put the lines into a script and use `runuser -u postgres -- sh <script>`.

```sh
D=$(mktemp -d); initdb -D "$D/db" -A trust -N >/dev/null
pg_ctl -D "$D/db" -l "$D/log" -w -o "-k $D -c listen_addresses=''" start
psql -h "$D" -d postgres -c 'select 1'            # and at the end:
pg_ctl -D "$D/db" -m immediate stop; rm -r "${D:?}"
```

- Two at once is tested with two connections that start together (a barrier), at least 20 rounds, and a look at the rows
  afterwards: exactly one won, nothing is there twice.

## Clocks

- Hand the time in (a clock argument, a fake timer) and move it. For a limit test just before it, at it and just after.
- One frozen clock does not freeze the others: the database's `now()`, the browser, a child process. In PostgreSQL `now()`
  is the start of the transaction, so all rows of one transaction have the same time; do not order by it alone.
- No date in the test that will pass one day ("valid until 2027-01-01"). Count from the test's own clock.
- Code that turns times into days: run its tests again with `TZ=Pacific/Kiritimati` (UTC+14) and `TZ=America/St_Johns`
  (half an hour, with summer time). The results must stay the same, or differ as the task says. Where the time zone
  files are missing (small containers) both quietly mean UTC: `TZ=Pacific/Kiritimati date +%z` must print `+1400`.
- Go from 1.25: `testing/synctest` runs a function with its own clock. Waiting on the network does not count as waiting
  there.

## A test that is red now and then

Reproduce it first. A fault that shows in 1 run of 20 is missed by 10 green runs six times out of ten, and by 60 green
runs one time in twenty. So count the runs, several at once, which also loads the machine:

```sh
D=$(mktemp -d); seq 60 | xargs -P 8 -I{} sh -c "<command> >$D/{}.log 2>&1 || echo 'run {} red'"
```

What the pattern tells you (only in the whole set, only alone, only near midnight), and how to force the bad order: open
the skill `debugging`, `references/races.md`. When compared lists differ only in their order and the task promises none,
sort them in the test.

Mend the cause, also when it is in the product: a test that fails by chance often shows a real race there. If you cannot
find it, report the log and how often it fails. Do not raise the retries, lengthen the wait or skip the test.

Sources: man7.org (pipe.7, unix.7, tzset.3), dev.mysql.com (implicit-commit), sqlite.org/quirks.html and
inmemorydb.html, postgresql.org/docs/current (initdb, manage-ag-templatedbs, functions-datetime, functions-sequence),
uvicorn.dev/settings, vite.dev/config/server-options, pkg.go.dev/testing/synctest.
