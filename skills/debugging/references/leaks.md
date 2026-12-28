# It grows, it hangs, it is killed

## It grows

First find out what grows. Count after a warm-up, then after each further block of the same work, for example every 500
requests:

| What | How to count |
|---|---|
| Memory | `ps -o rss= -p <pid>` (in KiB) |
| Open files and sockets | `ls /proc/<pid>/fd`, count the entries |
| Threads | `grep Threads /proc/<pid>/status` |
| Child processes | `ps -o pid,stat,args --ppid <pid>` (`Z`: ended, but the parent never collected it) |
| Connections to PostgreSQL | `SELECT state, count(*) FROM pg_stat_activity GROUP BY state;` |
| Temporary files | `ls` in the folder the program writes to |

Four numbers decide. The same step each time, such as 80, 95, 110, 125, is a leak. 80, 95, 99, 100 is a cache or a pool
that fills up: no fault, if it has a limit. Memory that stays high after the work but does not rise with the next block
is no leak either. Many run-times keep it for later.

Then find who holds it:

- Files and sockets, grouped by kind:
  `ls -l /proc/<pid>/fd | awk '{print $NF}' | sed 's/[0-9][0-9]*/N/g' | sort | uniq -c | sort -rn | head`
- Sockets in `CLOSE-WAIT` (`ss -tanp`): the other side has closed and your program has not. Look for the path on which
  `close` is not reached, mostly the one with the error or the early `return`.
- PostgreSQL sessions that stay `idle in transaction`: a transaction without its commit or rollback. The column `query`
  then shows the last statement, which leads to the code.
- Memory in Python: `python -X tracemalloc=10 …`, take `tracemalloc.take_snapshot()` before and after a block, and print
  the first ten of `after.compare_to(before, 'lineno')`. It does not see what C code takes for itself.
- Memory in Node.js: start with `node --heapsnapshot-signal=SIGUSR2 …`, send the signal before and after a block, and
  compare the two files in the browser tools (Memory, Comparison). While it writes, the program stands still and may
  need twice the memory. Never do it on a server that people are using.
- Java: `jcmd <pid> GC.class_histogram` twice, and compare the counts.
- C, C++ with Clang on Linux: `-fsanitize=address` lists what was not freed when the program ends.

Usual causes: a listener or timer added for each request or each drawing of a page and never taken away, a map used as
a cache without a limit, a client or pool created per request instead of once, an answer whose body is never read or
closed.

A restart each night, more memory or a higher limit is no repair. The proof is the same four numbers, now level.

## It hangs

Look at the processor time first: `top -b -n2 -d1 -p <pid>`, the second block. The column `%CPU` of `ps` is the average
since the start and misleads here.

- Near 100: a loop. Take the stack three times. The part that is the same each time is the loop.
- Near 0: it waits. The stack says for what: a lock, an answer, a free connection, input.

How to get the stack:

| Program | Command |
|---|---|
| Python | Start with `-X faulthandler`, then `kill -ABRT <pid>`: prints the stacks and ends the program. Or in the code: `faulthandler.dump_traceback_later(20)` |
| Python with asyncio | The stack shows only the event loop. From 3.14: `python -m asyncio pstree <pid>` names the waiting tasks and their lines. The program goes on |
| pytest | the option `faulthandler_timeout=20` |
| Go | `kill -QUIT <pid>`: prints the stacks of all goroutines and ends the program |
| Java | `jcmd <pid> Thread.print`: the program goes on |
| Node.js in a loop | the command below: stops the program for some seconds, then it goes on |
| Node.js does not end | print `process.getActiveResourcesInfo()` at the end. In Jest: `--detectOpenHandles` |
| PostgreSQL | `SELECT pid, pg_blocking_pids(pid), state, query FROM pg_stat_activity WHERE wait_event_type = 'Lock';` |

```sh
(sleep 5; echo pause; sleep 2; echo bt; sleep 2; echo .exit) | node inspect -p <pid>
```

Often seen:

- A command waits for an answer on the keyboard. Run it with `</dev/null`: it then ends or says what it wants.
- The pool is empty: a request holds one connection and asks for a second one. It hangs as soon as as many requests as
  connections come at once.
- Two take the same two locks in different order. Take them in the same order everywhere.
- The parent waits for the child to end, and the child waits because nobody reads its full output pipe.

A limit in time is needed around each call to something outside, but it does not explain why the call hung. Find the
reason first.

## It is killed, or ends without a word

| Exit code | Meaning | Next |
|---|---|---|
| 137, or -9 from Python's `subprocess` | Killed from outside (signal 9), often because memory ran out | In a container `cat /sys/fs/cgroup/memory.events`: has `oom_kill` gone up? On the host: `journalctl -k -g 'Killed process'`. It can also be a stop that did not end in time |
| 139 or -11 | Reached into memory that is not its own | Python: `-X faulthandler`. C, C++: `-fsanitize=address` |
| 134 or -6 | Ended itself (signal 6). Node.js does this when its heap is full | The last lines on stderr |
| 143 or -15 | Somebody asked it to end | Who: the service manager, a script, a time limit? |
| 124 | The command `timeout` ended it | "It hangs" |
| 0, but nothing was done | An early `exit`, or an error that was swallowed | Node.js: `node --trace-exit` |

The last lines may be missing: many programs hold back normal output when it goes to a file or a pipe, and it is lost
when they are killed. In Python use `python -u` or `PYTHONUNBUFFERED=1`. So the last line you see is not always the last
thing that happened.

## Sources (read in December 2026)

- https://docs.python.org/3/library/tracemalloc.html, https://docs.python.org/3/library/faulthandler.html,
  https://docs.python.org/3/whatsnew/3.14.html, https://nodejs.org/api/debugger.html
- https://nodejs.org/en/learn/diagnostics/memory/using-heap-snapshot, https://nodejs.org/api/cli.html
- https://www.postgresql.org/docs/current/monitoring-stats.html,
  https://www.postgresql.org/docs/current/functions-info.html, https://www.rfc-editor.org/rfc/rfc9293.html
- https://docs.kernel.org/admin-guide/cgroup-v2.html, https://pkg.go.dev/os/signal, https://man7.org/linux/man-pages/man1/ps.1.html
