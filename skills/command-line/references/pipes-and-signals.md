# Pipes, colour, progress, signals

Open this for the behaviour of a tool in a pipe or a log, for progress, for Ctrl-C, or when it starts other programs.

## The reader goes away

`head`, `grep -q` or a closed pager stop reading. The next write fails, and that is no error of the tool.

| Language | What happens by itself | What to do |
|---|---|---|
| Go | the program ends quietly when stdout or stderr is closed | nothing |
| Python | `BrokenPipeError`, and a second message at the end | flush inside the `try` and catch it, as in the sample of `exit-codes.md` |
| Rust | `println!` panics, code 101 | `writeln!(out, ...)?` into `BufWriter::new(io::stdout().lock())`, flush it, and on `ErrorKind::BrokenPipe` end with 141 |
| Node | `process.stdout.write`: an uncaught `EPIPE` with a trace. `console.log`: silence, the tool works on to the end and gives 0 | `process.stdout.on('error', (e) => { if (e.code === 'EPIPE') process.exit(141); throw e; })` |

141 is what a shell reports for other programs in this case. See it: `tool list | head -1; echo "${PIPESTATUS[0]}"` in
bash, with nothing on stderr. A Linux pipe holds 64 KiB, so a shorter output often hides the fault.

## Late and mixed lines

- Python keeps stdout back in blocks when it is not a terminal, stderr not. In a log the error then stands above the lines
  that led to it. Flush stdout before you write an error, and after each line that somebody waits for.
- When you keep the output of a child to print it later, join its two streams at the start (`stderr=subprocess.STDOUT`).
  Printing stdout and then stderr changes the order.
- With several jobs at once, print the text of each job in one piece, with its name.

## Colour

Decide for stdout and stderr each on its own, first match wins: the option (`--color=always|never|auto`), the setting of
the user, `NO_COLOR` not empty, the stream is not a terminal, `TERM=dumb`, else on.

- Colour only repeats what a word already says: "FAIL" in red, not a red file name.
- Libraries decide too. Since Python 3.14 argparse colours the help, and `FORCE_COLOR` does it even in a pipe. A test that
  compares help or error texts sets `NO_COLOR=1`, and a fixed `COLUMNS`, because the lines break by width.
- File names and answers of servers can hold control characters that rewrite the screen. On a terminal print them as
  `\x1b`. In a pipe leave the data as it is.

To see the terminal side from a script (util-linux; it can hang if its own input is a pipe):

```sh
timeout 10 script -qec 'tool list' /dev/null </dev/null | cat -v
```

## Progress

- All of it on stderr. On a terminal: `\r`, the text, `\033[K`, at most ten times a second. Clear the line before you print
  something else and at the end.
- Elsewhere: a whole line per step or every 30 seconds, such as `2100 of 40000 files, 3 min, now: src/a.txt`. Some build
  services stop a step that is silent (CircleCI after 10 minutes by default, 2026).
- No percentage without a known total: show the count and the time. The name of the item at hand tells where it hangs.
- `--quiet` silences progress, never warnings or errors.
- Every wait for a network or a lock has a limit, and the message says what was waited for and how long.

## Ctrl-C and SIGTERM

- Ctrl-C in a terminal reaches the tool and all its children. `kill` and most supervisors reach only the tool: pass the
  signal on and wait for the children, or they go on alone.
- Clean up in under five seconds, without questions or network calls. GitHub Actions sends SIGINT to the first process of
  the step only, SIGTERM after 7.5 seconds, and kills all after 10 (2026). A second Ctrl-C ends at once.
- After `kill -9` or a power cut nothing runs. So temporary names are recognisable, and the next start removes those whose
  run is over. It must not remove those of a run that is still going.

Per language:

- **Python**: Ctrl-C is an exception, so `finally` and `with` run. SIGTERM ends the program without them, until you set
  `signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))`. Leaving a `with ThreadPoolExecutor` waits for all jobs that
  are still queued unless `shutdown(cancel_futures=True)` was called.
- **Go**: `ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)`, and give `ctx` to all
  that waits. After `<-ctx.Done()` call `stop()`, or a second Ctrl-C does nothing. `context.Cause(ctx)` names the signal
  since Go 1.26. `exec.CommandContext` kills the child at once: set `cmd.Cancel` to send SIGTERM and `cmd.WaitDelay` to a
  few seconds.
- **Node**: a listener for SIGINT or SIGTERM takes away the normal end, so it has to end the program. With `once` the
  second Ctrl-C ends it.
- **Rust**: a signal ends the program and `Drop` does not run, neither with `process::exit`. Set a flag from the `ctrlc`
  crate (feature `termination` for SIGTERM) or `tokio::signal`, and return from `main` with an `ExitCode`.

See it, each with a run that takes longer than two seconds:

```sh
timeout --preserve-status -s INT 2 tool build; echo $?     # 130, like Ctrl-C: the children get it too
tool build & sleep 2; kill -TERM $!; wait $!; echo $?      # 143, only the tool gets it
ls -A out/; pgrep -l CHILD                                 # nothing half done, no child left
tool build; echo $?                                        # goes on or starts anew, 0
```

`timeout` signals the whole group, so it does not show that children are left alone. The `&` form is no use for SIGINT: a
script starts such jobs with SIGINT ignored.

## Files the tool writes

- The temporary file lies in the folder of the target, since a rename does not work across disks. Take over the mode of
  the old file. If the target is a link, resolve it first: a rename replaces the link, not the file behind it.
- Two runs at once damage a shared file? Then take a lock, and let the second run say who holds it. A lock that is only a
  file stays after `kill -9`; a lock of the system (`flock`) does not.

Sources: docs.python.org/3/library/signal.html, pkg.go.dev/os/signal, pkg.go.dev/os/exec, go.dev/doc/go1.26,
nodejs.org/api/process.html, doc.rust-lang.org/std, docs.rs/ctrlc, no-color.org, man7.org (pipe.7, script.1),
docs.github.com (workflow cancellation), circleci.com/docs (configuration reference)
