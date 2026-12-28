# It fails only sometimes

## 1. Count it

A single good run says nothing. Measure how often it fails before you change anything:

```sh
D=$(mktemp -d); f=0
for i in $(seq 50); do <command> >"$D/$i.log" 2>&1 || { f=$((f+1)); echo "run $i failed"; }; done; echo "$f of 50, logs in $D"
```

Compare the logs of the failures: is it always the same fault, or are there two?

How many good runs you need afterwards: about three times the "one in N". One failure in 10 needs 30 good runs in a
row, one in 50 needs 150. With fewer, luck explains the result as well as your change does (at 95 percent).

If it fails too rarely to count, make it more frequent first:

- Load: one `yes >/dev/null &` for each processor, and end them afterwards by their process ids.
- One processor only: `taskset -c 0 <command>`.
- Many at once: the same request 20 times in parallel, two copies of the job, the tests with more workers.
- Another order: most test runners can repeat and shuffle by themselves. The options are in the skill `tests`,
  `references/runners.md`. Write down the seed they print; with it the same order comes again: `-shuffle=<n>` (Go),
  `--randomize --seed=<n>` (Jest), `--sequence.shuffle --sequence.seed=<n>` (Vitest), `--shuffle=<n>` (Playwright from
  1.64).
- To compare, one after the other: `--runInBand` (Jest), `--workers=1` (Playwright), `-p 1 -parallel 1` (Go). If it never
  fails that way, two of them share something.

## 2. Which kind is it?

| It fails | Likely cause |
|---|---|
| only with others at the same time | They share a port, a file, a folder, a row or an account |
| in the full run, not alone | A test before it left something behind. Halve the list of tests before it until one is left |
| alone, not in the full run | It needs something that another test sets up |
| only under load | A fixed wait, or a wait for less than what the next step needs |
| the first time after a start | Nobody waited until the service was ready |
| near midnight, at the end of a month, on another machine | The clock or the time zone. Set the time in the test |
| with the same input, in another order | Nothing sets the order: rows without `ORDER BY`, a map in Go, a set of texts in Python (fix `PYTHONHASHSEED` to repeat a run) |
| twice the effect, or a duplicate key | Two at once looked, both found nothing, both wrote |
| in the page, after quick clicks | The answer to an older request arrives last and replaces the newer one |
| in a test that has nothing to do with it | An `await` is missing somewhere before, and its error arrives late |
| never while you print or debug | Timing. Collect the messages in memory and print them at the end |

## 3. Force the order

Write the bad order down as steps: "A reads 5. B reads 5. A writes 4. B writes 4." Then make it happen: put a pause of
one second as a probe between the two steps of A (after the reading, before the writing) and start B in that time.

- It now fails every time: you have the cause, and a way to test the repair.
- It does not fail: your idea of the order is wrong. Take the pause out and think again.

The pause is a tool for finding, never part of the repair. For the test that stays, let both sides wait for each other
(a barrier, an event, a lock held by the test) instead of sleeping.

Programs that find races for you see only the code that really runs, so give them the failing case:

- Go: `go test -race`, or `go build -race` for the program (it then ends with exit code 66). Needs cgo and a C compiler.
  2 to 20 times slower, 5 to 10 times the memory.
- C, C++ with Clang: `-fsanitize=thread`, about 5 to 15 times slower. Broken memory often looks like a race: try
  `-fsanitize=address` in a separate build.
- Python: `python -X dev` shows where a coroutine was made that nobody awaited, and `loop.call_soon` from a wrong thread
  becomes an error. It does not find races between threads.

A report of such a tool is a real fault even if the test passes.

## 4. The repair

Mend the order, not the time:

- Look and write become one step: a unique key, one `UPDATE … WHERE`, a lock, an atomic operation (open `databases`).
- Wait for the state you need (the port answers, the row is there, the element is visible), with an end after which it
  fails and says what was missing.
- Each test gets its own port, folder, account and database.
- In the page: cancel the older request, or drop its answer when a newer one has started.

These are no repairs: a longer sleep, a retry of the test, running everything one after the other, a wider tolerance.
They make the fault rarer and harder to find. One after the other is right only when the thing exists once by nature,
such as one device. Then say so beside the setting.

## 5. The proof

Two results belong in the report: the forced order fails without the change and passes with it, and the loop from 1 with
the number of runs before and after, for example "9 of 50 before, 0 of 50 after".

## Sources (read in December 2026)

- https://go.dev/doc/articles/race_detector and https://pkg.go.dev/cmd/go
- https://clang.llvm.org/docs/ThreadSanitizer.html
- https://playwright.dev/docs/test-cli, https://jestjs.io/docs/cli, https://vitest.dev/config/sequence
- https://docs.pytest.org/en/stable/explanation/flaky.html, https://docs.python.org/3/using/cmdline.html,
  https://docs.python.org/3/library/asyncio-dev.html
