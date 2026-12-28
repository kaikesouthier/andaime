---
name: command-line
description: Options, exit codes, output, errors, settings, signals and releases of a command-line tool. Open it when a change adds or alters one of these.
metadata:
  for: "**/cmd/** **/cli/**"
---
# Command-line tools

A script sees only the exit code and stdout. Most work fails there.

An existing tool keeps its own codes, option style and output, whatever this text says, unless the task changes them.
Build `--json`, `--dry-run`, a settings file or completion only if the task asks for it. For code that only starts a server
or a worker, just the parts on errors, settings and stopping apply.

## What comes back most

- **One code for different outcomes.** List the outcomes first, give each its code, and print the codes in `--help`.
  Those the task names win. Else: 0 done, nothing to report; 1 the check ran and found something; 2 could not do it
  (wrong option, bad input, unreadable file). One more only where a caller acts differently. A normal state such as
  "pending" is not an error unless a strict option says so.
  See it: cause every outcome once, `tool ...; echo $?`, and compare with help and task.
- **A crash that looks like a finding.** An uncaught error ends with 1 in Python and Node, with 2 in Go. Put one catch
  around everything, also parsing and printing: expected errors give one message and 2, a fault in the tool itself
  another code. See it: a missing file, an empty one, broken syntax, a folder instead of a file. No traceback.
- **A failure called "skipped".** A wrong checksum, a refused login or a half-written file is a failure: non-zero,
  its leftovers removed, nothing installed. "Skipped" is for what was not tried, with the reason. A batch goes on with
  what does not depend on the failed item, and still ends non-zero.
- **A program it calls fails unseen.** Check the code of each one; one that is missing gives 2 and its name.
  See it: a link `git -> /bin/false` in a folder that stands first in `PATH`, then without `git`.
- **A message that lists all or guesses.** Name only the items that need work, with the value found and wanted, and the
  count ("1 of 40"). State a cause only if the code has checked it. See it: follow the advice to the letter; the
  failure must be gone.
- **An option that does nothing.** End with 2 for an unknown option, one without effect here, a value out of range, and
  an empty one where one is needed: `tool rm "$DIR"` with `DIR` unset must not mean the current folder.
- **Codes changed by accident.** Before you change an existing command, build it and keep that copy. Then compare code,
  stdout and stderr of old and new over all cases (loop in `references/release.md`).

## Output

- stdout carries the result, stderr all else: progress, warnings, questions, "nothing found".
  See it: `tool list --json 2>/dev/null | python3 -m json.tool`, also with no items, a failed one and a warning.
- When stdout is not a terminal: no colour, no redrawn lines, no columns cut to a width. A `NO_COLOR` that is not empty
  turns colour off too. See it: `tool list | grep -c "$(printf '\033')"` prints 0.
- `tool list | head -1` ends without an error text. Try it with over 100 kB.
- `--help` goes to stdout with 0. Wrong use: stderr says what is wrong and how to get help, not the whole help.

## Input and settings

- Ask questions only if stdin is a terminal. Else end with 2 and name the option that answers (`--yes`). Before deleting,
  name the target and the count: "Delete 3 servers in production?" See it: `tool delete x </dev/null` ends at once.
- Read stdin only when the caller asks for it (`-`, or a command made for pipes). Else the tool, or a program it
  starts, eats the input of a loop. See it: `printf 'a\nb\n' | while read -r x; do tool show "$x"; done` runs twice.
- An option beats the environment, that beats the project's file, then the user's file, then the default. In your own
  on/off variables `0`, `false` and empty mean off. A broken file ends with 2, an unknown key gives a warning, both name
  the file. A path in a file counts from that file's folder, an argument from the current one.
- Secrets come from a file, stdin or the environment: the process list shows option values.

## Long work and changes

- Over two seconds: show progress, on a terminal one redrawn line, in a log a line per step or half minute.
- Write to a temporary name in the same folder, check, rename. On Ctrl-C and SIGTERM stop, remove what is half done, say
  how to go on, end with 130 or 143. See it: `timeout --preserve-status -s INT 2 tool ...; echo $?`, look at the folder,
  run it anew.
- `--dry-run` decides with the code of the real run and writes nothing. See it: checksums before and after; the real run
  does exactly that list.

## Scripts of users

Somebody uses every name, short form, order, default, code, line on stdout, JSON field and setting. Add, do not rename;
an old name keeps working and warns on stderr. What was never released may change.

## Before handing in

Run the built program from another folder, once per outcome. Report command and code. Keep the cases as a
test (open `tests`).

## More

- `references/exit-codes.md`: you choose codes, or need to know what your argument library does.
- `references/pipes-and-signals.md`: colour, progress, broken pipes, Ctrl-C, child processes.
- `references/windows.md`: the tool also runs on Windows.
- `references/release.md`: one file to download, version, checksums, completion, retiring an option.
