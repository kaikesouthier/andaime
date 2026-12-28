# Exit codes

Open this when you lay down codes for a tool, or when wrong use must end with a certain code.

## Choosing the numbers

- Only the lowest 8 bits arrive on Unix: `exit(256)` is 0, so 256 failures would look like success. Never use a count
  as the code. Stay between 0 and 125: a shell itself uses 126 (cannot run), 127 (not found) and 128 + n (ended by
  signal n, so 130 for Ctrl-C and 143 for SIGTERM).
- 0, 1, 2 as in the main text is the form of `grep` and `diff`. Some fields have another one that scripts expect:
  `terraform plan -detailed-exitcode` gives 1 for an error and 2 for changes. If the new tool stands in for a known
  one, take the codes of that one.
- 64 to 78 from `sysexits.h` only if the project uses them already. The FreeBSD manual calls that list deprecated.
- Decide these cases too, they are the ones forgotten: nothing matched; done in part; nothing to do because an earlier
  run did it (normally 0); stopped by the user; time limit reached; another run holds the lock.
- A tool that is asked for a state ("is it up?") may answer with the code, but it also prints the state.

## What your library does on wrong use

Checked in the sources or by running them, 2026.

| Library | Wrong option | Traps |
|---|---|---|
| Python argparse | 2, stderr | Accepts the start of a long option (`--forc` for `--force`), so a new `--format` breaks scripts that wrote `--fo`. New tools: `allow_abbrev=False`. |
| Python click | 2, stderr | The value that a command function returns is thrown away: `return 1` ends with 0. Use `ctx.exit(1)` or `sys.exit(1)`. A question without an answer ends with 1. |
| Go flag | 2, stderr | Reading stops at the first word without a dash: in `tool file --json` the option is taken as a file, silently. Check the rest for words with a dash. Help goes to stderr. |
| Go cobra | an error value, `main` decides, often 1 | A command that only groups others answers a wrong word (`tool remote ad`) with the help and 0: give it `Args: cobra.NoArgs` and a `RunE` that returns `cmd.Help()`. A subcommand without `Args` accepts any extra words. Every error from `RunE` prints the whole usage unless `SilenceUsage` is set. `cmd.Println` writes to stderr, results need `cmd.OutOrStdout()`. |
| Rust clap | 2, stderr | A panic ends with 101. |
| Node commander | 1, stderr | `exitOverride` reaches only commands made afterwards with `.command()`, not those added with `addCommand`. Async actions need `parseAsync`. |
| Node parseArgs | throws, so a trace and 1 | A value is text: numbers and lists of allowed words are yours to check. Words that are not options need `allowPositionals`. |

To get 2 where the library gives something else:

- cobra: the checks of options and words come before your `RunE`. Let a variable `started` become true in the first line
  of each `RunE`. In `main`, an error while `started` is false is wrong use and ends with 2. Set `cmd.SilenceUsage` in
  the same place, so that a failed run does not print the usage.
- commander: `program.exitOverride((e) => process.exit(e.exitCode === 0 ? 0 : 2))` before the commands are added. Help
  and version arrive there with 0. A finding then sets `process.exitCode = 1` and does not go through `program.error`.
- parseArgs: put it inside the same `try` as the work, and turn an error whose `code` begins with `ERR_PARSE_ARGS` into
  one line and 2.

## One place where every run ends

```python
def main():
    try:
        code = run(parser().parse_args())    # returns 0 or 1, raises Wrong for bad input
        sys.stdout.flush()
        return code
    except Wrong as e:                       # expected: the message is for the user
        print(f"tool: {e}", file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        return 130
    except BrokenPipeError:                  # the reader, such as head, has enough
        os.dup2(os.open(os.devnull, os.O_WRONLY), sys.stdout.fileno())
        return 141
    except Exception as e:                   # a fault in the tool, not in the input
        if os.environ.get("TOOL_DEBUG") == "1":
            raise
        print(f"tool: internal error: {e!r}. For details set TOOL_DEBUG=1", file=sys.stderr)
        return 3

sys.exit(main())
```

- `Wrong` is raised where the file is read, with its name in the text: "cannot read rules.json: No such file".
- A socket or the input of a child can break too. Turn that `BrokenPipeError` into `Wrong` where it happens, or a failed
  upload ends with 141 and without a word.
- Go: `func main() { os.Exit(run()) }`. `os.Exit` and `log.Fatal` skip every `defer`, so they stand nowhere else.
- Node: set `process.exitCode = 2` and let the program end. `process.exit()` can cut off output that is still on its way
  into a pipe.

## The help text

```
Usage: tool check [options] <file>

Compare the running state with <file>.

Options:
  --json      print one JSON object on stdout
  --strict    end with 1 also for pending items

Exit codes:
  0  all items agree (pending items are listed)
  1  at least one item differs
  2  wrong option, or <file> cannot be read
  3  a fault in the tool itself
```

The codes in the help, in the plan or manual, and in the code are three places. Change them together and search for the
old number.

## A check over all outcomes

Keep it as a test in the language of the project, or run it like this and put the output into the report:

```sh
while IFS='|' read -r name want args; do
  ./tool $args </dev/null >out 2>err; got=$?
  trace=$(grep -cE 'Traceback|panicked|goroutine [0-9]|^    at ' err)
  [ "$got" = "$want" ] && [ "$trace" = 0 ] && ok=ok || ok=WRONG
  echo "$ok  $name: code $got, $(wc -l <out) lines out, err: $(head -1 err)"
done <<'T'
fine|0|check good.json
one item differs|1|check drift.json
unknown option|2|check --nope good.json
missing file|2|check none.json
broken file|2|check broken.json
folder for a file|2|check .
T
```

For `drift.json` take many items of which one is bad, and look whether only that one is named.

Sources: pubs.opengroup.org/onlinepubs/9799919799 (Shell Command Language, grep),
man.freebsd.org/cgi/man.cgi?query=sysexits, docs.python.org/3/library/argparse.html, click.palletsprojects.com,
pkg.go.dev/flag, pkg.go.dev/os, pkg.go.dev/runtime, github.com/spf13/cobra, github.com/tj/commander.js,
docs.rs/clap, nodejs.org/api/process.html, developer.hashicorp.com/terraform/cli/commands/plan
