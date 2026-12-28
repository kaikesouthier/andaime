---
name: performance
description: Making things fast enough, with numbers. For a task that says slow, timeout, too much memory, heavy page, caching, many users, benchmark or load test.
---
# Performance

Done means: a number, measured the same way before and after, has reached its target, and the results are still the same.

## Before you change anything

1. **Write the target as one line:** what, with how much data, how many at once, which number. "Order list, 50,000 orders, 20 requests a second, 95 of 100 answers under 300 ms." No number in the task? For pages take LCP 2.5 s, INP 200 ms, CLS 0.1. For the rest choose one and name it as your assumption.
2. **Fill in real amounts.** With ten rows everything is fast. No amount known? Take 100,000 rows in the table that grows, long texts, and one customer who owns a tenth of them. Measure also with a new, empty account: empty answers take other paths.
3. **Measure the finished form:** production build, debug off. A development server compiles on the first request and proves nothing.
4. **Run it five times** and keep the middle value, the lowest and the highest. If one run takes many minutes, two runs or a part of the data will do.
5. **Split the time** until you can name the line, the query or the file that takes it. A part that is 5% of the time can win 5% at most.

Then one change at a time. A change that wins less than the runs differ among themselves goes out again. A longer time limit or a bigger machine is no repair.

If the task names the change ("add this index"), make it and only measure before and after. If nobody asked for speed, report what you noticed and leave the code. A nightly job over 50 rows stays simple.

## Usual causes

- **One query, request or started process per item.** Count them with 2 items and with 50: the count must be equal. (If only one at a time is possible, run them side by side.) Look also in templates, serializers and lazy relations. After the repair compare the results: an inner join drops parents without children, a join over two lists multiplies sums, and `LIMIT 20` then counts joined rows, not parents.
- **Waiting inside the request.** No sleep, no polling, no retry with pauses while a page or an answer is built. An empty or zero answer is a result, not a reason to ask again. Send at once and let the page fetch what comes later. See it: `curl -s -o /dev/null -w '%{time_starttransfer}\n' <url>` with the empty account, and search the request code for `sleep`, `setTimeout` and `retry`.
- **One after the other.** Calls that do not need each other's result start together, with a limit (about 5 to 10). Each query beside another takes its own connection: that number times the requests at once must fit the pool. Queries of one transaction stay in order.
- **Too much fetched.** Leave long texts and files out of lists. The limit stands in the query, not in the code after it. A list that had none gets pages, not a silent cut: every row can still be reached. See it: bytes and rows per answer.
- **No index** for the filter or the order. Fill the tables, then read the plan. A full scan of a small table is right.
- **Everything in memory.** Pass files and large results on in pieces, by one mechanism: the platform's `pipeline` or copy function. In Node a `data` handler that calls `write` ignores a slow receiver and memory grows; beside a `pipe` it sends every byte twice. See it: 300 MB to `curl --limit-rate 5M`: memory stays flat, the checksum is equal on both sides.
- **A loop inside a loop,** often as "is it in this list". Time n and 10n: about 10 times is fine, 100 times is the fault.
- **Heavy work that blocks the others** in a program with one event loop. See it: call a trivial route while the slow one runs.
- **A page:** main picture loaded lazily or by script, no sizes for pictures and late parts, too much script.

## What speed must not cost

- Same input, same output: save the answers before, compare after, with order, errors and a user who may see less.
- Not faster by doing less: a lower limit, a dropped check, a skipped flush to disk or a weaker lock is a change of behaviour. Only when the task asks for it.
- A cache comes last, after the cause is repaired. It needs a complete key, an end, a size limit and a rule for changes. Rights, balances and stock are read fresh at the moment of the decision.

## Keep it that way

Guard with a test that counts: queries per request, bytes sent, calls made. One that fails above some milliseconds fails on a busy machine.

## In the report

Before and after (middle, lowest, highest), the exact command, data, machine, number of runs, and what you tried in vain. Target not reached, or not measurable here (real users, live data): say so, with what takes the rest. Numbers without the command and its raw output come back.

## More

- `references/find-the-time.md`: when you do not know where the time or memory goes: profilers without a screen, query counts, reading plans.
- `references/page-loading.md`: when a page loads slowly, jumps or reacts late: a measuring script, causes, repairs.
- `references/benchmarks-and-load.md`: when you compare two versions or must say how many users it carries.
- `references/caches.md`: before you add a cache or a cache header, or when old or foreign data shows up.
