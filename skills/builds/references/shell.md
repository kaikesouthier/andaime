# Shell scripts, Makefile, justfile

## The head

```bash
#!/usr/bin/env bash
set -euo pipefail
shopt -s inherit_errexit 2>/dev/null || true   # bash 4.4 and later: $( ) stops at its first error too
cd "$(dirname "${BASH_SOURCE[0]}")/.."         # the project root, wherever it was called from
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
```

- A script that must run in plain `sh` (Alpine, small images) has no arrays and no `[[ ]]`, and `pipefail` only in newer
  shells: Debian 13 has it, Ubuntu 24.04 does not. Write the pipe to a file there and check each command.
- macOS brings bash 3.2: no `mapfile`, no `declare -A`, and `"${list[@]}"` of an empty list stops under `set -u`.
- Look at how the script is called. `sh script.sh` in another file or in the documentation ignores your first line.

## Where an error passes unseen, in spite of strict mode

Each row was tried with bash 5.3.

| Written | What happens | Write |
| --- | --- | --- |
| `local x=$(cmd)`, `export X=$(cmd)` | goes on | `local x; x=$(cmd)` |
| `if step; then`, `step \|\| …`, `step && …` where `step` is a function | every error inside the function is passed over | make the step a script of its own: `if ! bash step.sh` |
| `for f in $(cmd)`, `echo "$(cmd)"`, `done < <(cmd)`, `mapfile -t a < <(cmd)` | goes on with an empty list | `list=$(cmd)` on its own line, then use it |
| `find … -exec cmd {} \;` | `find` ends with 0 | `-exec cmd {} +` (`cmd` then gets many files at once) |
| `a & b & wait` | `wait` without a number gives 0 | keep `$!` of each and call `wait "$pid"` for each |
| `bash -c "a; b"`, `ssh host "a; b"`, `bash <<EOF` | only the last command counts | begin the inner text with `set -e;` |
| `for f in dir/*.x` without a match | runs once with the pattern as the name | `shopt -s nullglob`, and stop when the list is empty |
| `trap '…; exit 0' EXIT` | turns every failure into success | no `exit` in the trap |

## Where it stops although nothing is wrong

| Written | Why | Write |
| --- | --- | --- |
| `n=$(grep -c x file)` | no hit is exit code 1 | `n=$(grep -c x file \|\| [ $? -eq 1 ])`; a missing file (code 2) still stops it. Not `\|\| true` |
| `((i++))` with `i=0` | the value 0 counts as failure | `i=$((i+1))` |
| `[ -n "$x" ] && echo "$x"` as the last line of a function | the function returns 1 | `if [ -n "$x" ]; then …; fi` |
| `long_list \| head -1`, `long_list \| grep -q x` | the writer dies from the closed pipe (code 141) | write to a file first, or let the program limit its own output |

## Run all checks, end red if one failed

```bash
shopt -s nullglob
checks=(ci/*.sh); failed=()
[ "${#checks[@]}" -gt 0 ] || { echo "no checks found" >&2; exit 1; }
for check in "${checks[@]}"; do
  if bash "$check" >"$tmp/log" 2>&1; then echo "ok   $check"
  else echo "FAIL $check (exit $?)"; cat "$tmp/log"; failed+=("$check"); fi
done
echo "${#checks[@]} checks, ${#failed[@]} failed: ${failed[*]:-none}"
[ "${#failed[@]}" -eq 0 ]
```

The last lines name what failed, because that is all most people and agents read. When you run them side by side, give
each its own log and its own output folder and print the logs in a fixed order.

### Only the tests that failed

A long check that fails is run again, on the change and on the main branch, to see whose fault it is. If it runs some
minutes, let it understand `CHECK_ONLY`: a list of test files with spaces between them, as the check prints them where
they fail. The merge gate sets it for those runs when your script, or the command that is the check, mentions it.

- `CHECK_ONLY='tests/test_a.py tests/test_b.py'` runs these two exactly as the whole run does, with what they need made
  first, and leaves out every other test. Steps that are no tests (types, lint) run as always.
- Only for a check that goes on after a failure and names all of them, as the one above. What comes after the first
  failure in one that stops there has not run, and then it never would.
- A name that it does not know ends red. Leaving it out would say "passed" of a test that never ran.
- Empty or not set: everything runs. `set -- ${CHECK_ONLY:-tests/test_*.py}` is often all it takes.
- A failure is told with the path of its file from the root of the project. Without it the whole check runs again.

## Prove the script

- `bash -n` sees only broken syntax. Run `shellcheck -x` if the project has it. A `# shellcheck disable=` needs the
  number and a reason.
- Let a command in the middle fail:

```bash
tmp=$(mktemp -d); mkdir "$tmp/stub"; printf '#!/bin/sh\nexit 3\n' >"$tmp/stub/npm"; chmod +x "$tmp/stub/npm"
PATH="$tmp/stub:$PATH" bash build.sh; echo "exit $?"     # not 0, and no "done" above it
```

- Call it from another folder, from a path with a space in it, and twice in a row.
- Error text goes to stderr and says what to do. `set -x` in a script that handles a key prints the key into the log.

## Files

- The execute bit: `git ls-files -s script.sh` begins with `100755`. Set it with `git update-index --chmod=+x script.sh`;
  on Windows `chmod` alone does not reach git.
- `env: 'bash\r': No such file or directory` means Windows line ends. Put `*.sh text eol=lf` into `.gitattributes`.

## Makefile

```make
SHELL := bash
.SHELLFLAGS := -eu -o pipefail -c
.DELETE_ON_ERROR:
.PHONY: build test lint
```

- Each line of a recipe is a shell of its own. A `cd` or a variable is gone in the next line: join them with `&& \`. A
  dollar sign for the shell is written `$$`.
- Without `.DELETE_ON_ERROR` a half-written output stays, looks newer than its sources, and the next run skips it.
- A target named like an existing file or folder (`build`, `test`, `docs`) without `.PHONY` says "up to date" and runs
  nothing.
- `.ONESHELL` without `-e` in `.SHELLFLAGS` sees only the last line fail.
- macOS brings make 3.81, which knows neither `.ONESHELL` nor `.SHELLFLAGS` (both came with 3.82). Put pipes into a
  script if people build there.
- A target that depends on a program or a setting, not only on files, does not notice when that changes. Write the
  value into a small file and depend on it, or build from empty for a release.

## justfile

Each line of a recipe is a new shell here too, and a pipe hides failures. Use
`set shell := ["bash", "-euo", "pipefail", "-c"]`. A recipe with its own `#!` line does not take that setting: begin it
with `set -euo pipefail`.

Sources: shellcheck.net/wiki/SC2155, gnu.org/software/make/manual (Errors, One Shell), just.systems/man/en,
manpages.debian.org and manpages.ubuntu.com for `dash`.
