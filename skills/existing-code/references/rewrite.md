# Restructure, rename, delete

For work after which the program must behave as before.

## 1. Record what it does now

- See whether the tests guard it: let the old code return something wrong for a moment and run them. If they stay
  green, they do not reach it. Put the code back.
- For what is not guarded, write tests against the **old** code first, from outside: answer and status, output and exit
  code, stored rows, headers, files written. Inputs: one ordinary, one empty, one that fails (service down, file
  missing, bad value), and the same call twice.
- Record also what looks wrong. Keep it in this change and name it in the report. Somebody may rely on it, and a silent
  repair hidden in a restructuring is hard to find later.
- Clock, random values, new ids and unsorted lists make the record change by itself. Fix them or replace them with a
  placeholder. Run the record twice on the old code: it must be the same.

## 2. Compare old with new

`<base>` is the commit you started from. The lines need bash.

```bash
old=$(mktemp -d); git archive <base> | tar -x -C "$old"
ask() { (cd "$1" && ./tool "$2"; echo "exit $?") 2>&1; }      # ./tool: your program, script or curl
n=0
for c in "$PWD"/cases/*; do n=$((n+1))
  diff -u <(ask "$old" "$c") <(ask "$PWD" "$c") || echo "DIFFERENT: $c"
done; echo "$n compared"
```

- The archive holds only tracked files, without those marked `export-ignore`. Installed packages and local settings are
  missing: link or copy them.
- Check that the old side runs old code. A package installed in development mode can come from your working folder even
  when you start in the old one. Change one message in the new code and see `DIFFERENT` once; if it stays silent, you
  compare the new code with itself, and that is always green. In Python print `pkg.__file__` from inside the run.
- Never compare by running both against real mail, payment or shared data.

## 3. What gets lost most often

Go through this list for each piece you replaced:

- the message when loading fails (now it looks like "nothing there yet"), the empty state, the disabled state
- the current value loaded into a form at the start
- a guard: signed in, allowed, only in production, a size limit
- inputs that were accepted and are now refused, optional fields that became required
- a second method on the same route, a link or button beside the part you rewrote (sign out, back)
- the exact text or order of output that a script reads, the exit code, headers and ids that others use
- clean-up and ending: closed files, a stopped timer, a background thread that no longer lets the program end
- what follows the visitor's system: dark theme, language, reduced motion
- a check that now gives the same answer for every input. Feed it one good and one bad case.

## 4. Rename and move

- One kind of change at a time, with the tests run after each. Do not improve lines while you move them.
- Use the rename function of the language's tools if there is one, then search for what it cannot see, in all spellings:
  `git grep -niE 'old[-_ ]?name'` finds `old_name`, `oldName`, `OLD_NAME` and `old-name`.
- Names that leave the program are not renamed with the code: routes, fields of answers, keys in stored data, columns,
  settings, event and metric names. Others hold the old name. If it must change, see `side-by-side.md`.
- A moved file breaks its own relative paths (`../`) and the paths that point to it: build and package lists, CI,
  start scripts, documents. Show the diff with `git diff -M <base>`: a pure move appears as a rename with few lines.
- If people outside the tree import the old path, leave a file there that passes the names on. If nobody does, do not.

## 5. Is it dead?

"No hits" is a hint, not a proof. Code is also reached without its full name:

| Way in | Where to look |
|---|---|
| by its place or the form of its name | routes from folders, migrations, test and hook files, handlers, commands |
| by a name built while running | `getattr(x, "do_" + kind)`, `import("./" + name)`, tables of strings, reflection: search for parts of the name |
| by registration | decorators, signals, plugin entries in package metadata, dependency injection |
| from other files | templates, SQL, cron, service files, CI, container files, scripts, commands in documents |
| from outside | exports of a published package, routes, options of a command, messages still in a queue |
| in another build | build tags, another system, a feature switch that is off here |

- Tools such as `knip` (JavaScript, TypeScript), `vulture` (Python) and `deadcode` (Go) give candidates. Their own
  documents name the gaps: paths built at run time, code called only implicitly, one build configuration per run. Use
  one if the project has it; do not add one for a single deletion.
- What only its own test uses is dead, unless a published package exports it or it is new and waits for its caller
  (`git log -3 -- <file>`). What is reached only from outside cannot be proved dead in the tree: leave it and say in the
  report which log or person could tell.
- Delete the whole chain: code, test, test data, setting, texts, styles, document, dependency. Then search again, since
  each removal can free the next piece. Do not leave it commented out; the history keeps it.
- Proof: a build from clean, type check, all tests, the program started and the neighbouring function used.
- Columns, tables and stored files cannot be brought back from the history. That is a step of its own: open `databases`.

Sources (read December 2026): https://git-scm.com/docs/git-archive · https://knip.dev/guides/handling-issues ·
https://github.com/jendrikseipp/vulture · https://pkg.go.dev/golang.org/x/tools/cmd/deadcode

## Taking a long file apart

- **Begin with the part that costs most:** a file that is long and in many of the last changes
  (`git log -60 --format= --name-only | sort | uniq -c | sort -rn | head`). A table of data or generated code may stay long.
- **Cut where the parts talk least:** one page, one table, one command in each file, up to about 500 lines. The name says
  the job. `utils`, `helpers` and `part2` are no jobs.
- **Move one part in one commit, its text unchanged.** Proof: `git diff --color-moved` shows moved blocks and little else
  than imports.
- **Keep the old door.** The long file imports the moved names, so callers and tests work as they are.
- **What both sides need** goes into a third file that imports neither. If the new file has to import the long one, the
  cut is in the wrong place.
- **What works by being loaded** (routes, commands, handlers that register themselves) is gone when nobody imports its new
  file. Compare the list of routes or commands before and after.
- **Tests that replace a name** (`mock.patch("long.name")`) reach only the old place: they stay green and test nothing. Point
  them to where the name is used now.
- **Others change this file too.** Take a part that no open branch touches, and hand it in at once.
- **Done:** the long file is shorter by what you moved, as many tests ran as before, and the program starts.
