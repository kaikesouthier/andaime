---
name: libraries
description: Packages, SDKs and modules that other programs import. For changes to public names, options, errors, version number, package files or licence.
---

# Libraries

Good means: a stranger installs the package in an empty folder, copies the first example, and it runs. Whoever updates
changes nothing, unless the version number says so.

For code shared inside one repository, whose callers change in the same commit, only the first three sections hold.

## Loading does nothing

- **An import only defines things.** No hook, route, timer, signal handler, request, file access or logging setup at the
  top level. Export the function that starts it and let the caller call it. Check: `node -e "import('NAME')"` or
  `python -c "import NAME"` prints nothing and ends at once. Fixed tables and compiled patterns are fine. If the effect is
  the purpose (a polyfill), give it its own entry such as `NAME/register`.
- **Starting twice is harmless:** one registration, or a clear error. Return a way to undo it.
- **State lives in the object the caller creates,** not in a module variable: counters for ids, caches, settings. One
  program may load two copies of a package. Check: create two instances and use both. Ids and state do not mix.

## The surface

- **Names in the task are a contract:** import path, function, order of parameters, result, error. Write them down and
  call each one from outside, through the installed package, not by a relative path.
- **Export only what the task or an example uses.** Taking a name back later breaks someone. List what is really public:
  `Object.keys(await import('NAME'))`, `dir(NAME)`, `go doc -all`, `target/doc/<crate>/all.html`. Hide a new name that no
  document mentions. One that was in a release stays, hiding it is a break: say so in the report. A test that wants a
  helper is no reason to export it.
- **Leave room to grow.** Optional things and every true/false go into named options (options object, keyword-only,
  config struct). If more results may come, return an object, not a pair.
- **Types of a dependency in your signatures** make its next major version yours. Take and return your own or standard
  types, unless working with that dependency is the purpose.
- **What is the caller's stays the caller's.** Do not change arguments, print, end the process, or read environment
  variables that no document names. If the code sends requests, client and time limit are options with a default.

## Errors

- The caller tells cases apart without reading the message: a class or a fixed `code` for each case that is handled
  differently, with the original error attached as cause. In JavaScript always a `code` too: `instanceof` is false for an
  error from a second copy of the package.
- Check: one test for each documented error, which provokes it and catches it the way a caller would.

## Versions

- **Green tests do not show that nothing broke.** A stricter input, a new required parameter, another default, order or
  error, a new possible result: each breaks callers. Before you touch a public name, open `references/breaking.md`.
- **Keep the old name** as a thin call to the new one, with a warning that names the replacement. It goes in the next
  major version, not in this change. Not needed if nothing was released yet.
- Below 1.0 the middle number is the breaking one for npm and Cargo: `^0.2.3` never takes 0.3.0. So a break in 0.2.3
  becomes 0.3.0, not 0.2.4.
- **Do not publish, tag or pick the final number** unless the task says so. A published version can never be replaced.
  Add the line to the changelog, in words for the caller, and say in the report: break, addition or fix, and why.

## Dependencies and licence

- Every user installs your dependencies too. A few lines of plain code need none. Cryptography, time zones and complicated
  formats do.
- State ranges, not exact versions: from the lowest version you tested to the next major one, in Python without an upper
  end. Users do not get your lock file. What the shipped code or its types import is a normal dependency, not a
  development one.
- Copied code: its licence allows it, and its copyright line and text come along in the package. No licence, no permission.
- The package has no licence, a dependency has none, or one is under GPL or AGPL and yours is not: the owner decides.
  Say it in the report.

## Documents

- The first example is complete: install, import, one real call, its output. No "...", no variable from nowhere.
- Tests run the examples, and the number that ran is not zero. `python -m doctest README.md` passes with zero examples too.

## Before you hand in

- **Try what is shipped, not the source tree.** Build the archive, read its list of files, install it in an empty folder
  outside the repository, run the first example there. The archive, not the folder: `npm install ../pkg` only makes a link.
- In the list: types, licence, README, data files. Not in it: `.env`, keys, private notes.
- Run the tests on the oldest runtime you promise. If it is not there, say so.

## More

- `references/breaking.md`: before you change, rename or remove something public, or choose a version.
- `references/npm.md`: a package for npm: `exports`, types, ES modules and CommonJS, files, trying the archive.
- `references/python.md`: a package for PyPI: `pyproject.toml`, types, data files, trying the wheel.
- `references/rust-go.md`: a crate or a Go module: features, module paths, tags, examples.
