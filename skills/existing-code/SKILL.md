---
name: existing-code
description: Changing code that is already there. For fixes with a known cause, refactors, renames, replacements, dead code, upgrades of a dependency, merges.
---

# Existing code

Good means: the task is done on the path that really runs, and everything the task does not name still works as before.

## Before the first edit

- **Search for what the project already has.** A second version of something existing is what comes back most: a login
  check, a validator, a table of labels, a fake for tests. Search for the noun of the task and its cousins (`session`,
  `validate`, `empty`), then open two neighbour files that do the same kind of job and use what they import. If the
  shared piece lacks something, extend it there. If it is private to its file, open it to the project, not to users of a
  published package. Going around it also loses what it does on the side: common headers, permission, logging. Two
  things that only look alike but mean something different may stay apart.
- **Is it done already, or is the thing not there?** Then show that with a command and its output. Do not build a
  stand-in to have something to hand in.
- **Find the path that runs.** Follow the calls from the entry (route, command, job, page) down to the place you want to
  change. Unsure which of two versions is live? Put a word you can see into one and run the program: if it does not
  show, it is the wrong one. Take it out again.
- **Edit the source, not its product.** "Do not edit" in the head, `dist/`, compiled styles: the next build throws your
  edit away. Change what it is made from and run the project's own command.
- **Look names up.** Routes, import paths, settings, fields and folders come from the line that defines them. See it:
  each name you use and did not create has a hit outside your diff.
- **Run the tests of the area now** and keep the result, so that you know which failures are yours. When an old test
  turns red later, either the task ends what it checks or you broke it. Say which, and do not loosen it.
- **Strange code often repairs an old fault.** Before you simplify it, ask when it came:
  `git log -S'<part of the line>' -- <file>`.

## While you change

- **List all users first** when an answer, a type, a field, a default or a rule changes. Search the whole tree as text:
  code, templates, scripts, settings, tests, documents, and calls that go around the shared helper. Each hit is changed
  now or has a reason. If some users are outside the tree or cannot change at the same time, see
  `references/side-by-side.md`.
- **One fault, all its ways in.** Search for the faulty pattern, not only for the function. If what the task describes
  can still happen by another way (the second sign-in step, the other program that writes the same table), it is not
  fixed. The same pattern in an unrelated part goes into the report, not into the diff.
- **Change only the case that is broken.** For each condition, default or route pattern you touch: what matched before,
  what matches now? In the running program, use one neighbour that must not change.
- **Connect it.** Search for each new function, parameter, prop and setting. If only its definition and its test show
  up, the product has not changed.
- **When you replace code, write down first what the old code does:** the message when loading fails, the empty case, the
  first value shown, guards, headers, exact output lines, what it accepts. Afterwards read only what was removed:
  `git diff -U0 <commit you started from> | grep '^-'`. For each line, point to where it lives now or to the sentence
  of the task that ends it.
- **Form and behaviour in separate steps.** Restructure only if the task asks for it or cannot be done without. While
  you only move, rename or split, the tests stay as they are apart from names and paths. If an expected value has to
  change, the behaviour changed.
- **Follow the habits of the place**, also those you would choose differently: error style, names, layout of tests,
  the library already used for this. The exception is a habit that is itself a fault, such as input put into SQL text:
  do not copy it, and name it in the report.
- **Remove what your change makes useless,** down to its test, setting and style. Other dead code stays, unless cleaning
  up is the task.

## Before you hand in

- `git status` and `git diff --stat`: every file has a sentence of the task that needs it. Probe scripts, `.orig` files,
  test output and comments in which you think aloud go.
- Tools add noise. If `git diff -w --stat` is much smaller than `git diff --stat`, a formatter or an editor touched lines
  you did not mean. Other signs: changed line endings, sorted keys, a rewritten lock file, `é` turned into `\u00e9`.
  Undo it and make the edit by hand. Old files are often not UTF-8 (`file -i <path>`): keep their encoding.
- Search for the old number, name or path in comments, messages and documents. What they say must still be true.

## More

- `references/rewrite.md`: before you restructure, split a long file, rename widely or delete: record the old behaviour,
  compare old with new, prove that code is dead.
- `references/side-by-side.md`: when old and new must both work for a time: an interface others use, stored data, a
  design replaced in parts.
- `references/upgrade.md`: a new version of a library, framework or language.
- `references/merge.md`: conflicts, or a branch that is behind the work of others.
