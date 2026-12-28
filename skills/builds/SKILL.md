---
name: builds
description: Build scripts, CI workflows, lint, build caches, shell scripts, packing, publishing. For a change to how a project is built, checked or published.
metadata:
  for: "**/.github/workflows/** .gitlab-ci.yml Makefile justfile Justfile ci.sh **/ci/**"
---

# Builds

Two proofs belong in your report: the documented command works in a fresh copy, and each check turns red on the fault
it is there for. Run the main command once before your first edit: what is red then is not yours. Name it, do not hide it.

## A fresh copy

Most of this work comes back because it ran only in the author's folder. Before you hand in:

```bash
d=$(mktemp -d)     # takes what git would keep, new files too
git ls-files -z -co --exclude-standard | tar --null --ignore-failed-read -T - -cf - | tar -xf - -C "$d"
cd "$d" && env -i HOME="$HOME" PATH="$PATH" bash -ec '<the documented commands, nothing else>'
```

Behind a proxy hand on `https_proxy` and `no_proxy` too. If the build or a check asks git (version, changed files), commit
and use `git clone` instead. If you changed one check only, run that check and the main command there, not every build.

- A file is missing in the copy: `git check-ignore -v <path>` names the ignore rule that hides it. Or a build step made
  it: put that step into the documented command.
- Start the built output, not the development server. For a site open a page and list the requests: every script, style
  and font answers 200. Next.js with `output: 'standalone'`, for one, does not copy `public` and `.next/static`.
- Values of your machine: search the diff and all new files with
  `grep -nE '/(home|Users|tmp|work|workspace|root)/|[A-Za-z]:\\'`. Take paths from the place of the script, give each
  variable a default or stop with its name (`${PORT:?set PORT}`), and write one pattern for folders with changing numbers.
- `git status` shows only your own edits after build and tests. Tools like to write into settings and lock files.
- A setting or variable you add is read by somebody: set it to nonsense and see the difference.

## A check that can fail

- It lies when it warns and ends with 0, when `|| true`, `continue-on-error` or `allow_failure` hides the result, when
  it reads 0 files, or when its tool is missing and it says "skipped". Declare the tool where the project declares its
  tools; without it the check fails. A skip is right only for a reason outside the project, such as another operating
  system, and the last line of the run counts it.
- For a new check plant, in the fresh copy, one fault for each form it promises to find, and one harmless look-alike. The
  main command, not only the script itself, must turn red and name file, line and reason. A check that nobody calls is
  the usual gap.
- For lint work run the project's own pinned tool with the project's settings over the whole scope. A home-made copy of
  a few rules proves nothing. No findings: change nothing and quote the command, the version and its last line.
- Old faults that must stay are listed one by one, with file, rule and reason. Hundreds go into the tool's own list
  (`eslint --suppress-all`, `phpstan --generate-baseline`), so that a new one still fails. Never excuse a whole file or
  rule.
- Keep the steps in a script of the project that the workflow only calls. Then you can run here what the service runs.
  What only the service can run is "not run" in your report.

## Shell

- `#!/usr/bin/env bash` and `set -euo pipefail`. `sh x.sh` ignores that first line, and Ubuntu 24.04's `sh` stops at
  `pipefail`.
- Strict mode is off inside a function called as `if f`, `f || …` or `f && …`, and `local x=$(cmd)` hides the failure of
  `cmd`: write `local x; x=$(cmd)`.
- See it stop: put a stand-in that ends with 3 first in `PATH` for a command in the middle. The script must not end
  with 0 or print "done".

## Pins and caches

- Install in the mode that refuses to change the lock file (`npm ci`, `cargo build --locked`, `uv sync --locked`). Name
  exact versions for runtimes, images, runners and actions: `latest` breaks you without a commit.
- A cache may only save time. Its key holds all that changes the content: lock file, tool version, system, processor.
  Try it: an empty and a full cache give the same result, and a changed lock file is a miss.

## Faster

Measure each step and take the longest first. The list of checks, the number of tests, the result lines and the exit code
stay as they were: others read them. Parts that run at once need their own output folders.

## Releases

- One file holds the version. If it must stand in more places, a check compares them, and the tag.
- Empty the output folder first: files from before a rename stay in it and get shipped.
- Build once. Unpack that very file in an empty folder, start it on the target system, then publish that file.
- A published number is used up, also after deleting. A repair gets the next number.
- Tag, publish or sign with real keys only if the task says so. Otherwise stop at the dry run and hand over the commands.

## More

- `references/shell.md`: when you write or repair a shell script, Makefile or justfile: where errors pass unseen.
- `references/ci-services.md`: when you edit a GitHub Actions or GitLab CI file.
- `references/pins-and-caches.md`: when you install packages, download a tool, set a cache key or order Docker layers.
- `references/releases.md`: when you set a version, pack, cross-compile, sign or publish.
