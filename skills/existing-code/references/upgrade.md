# A new version of a library, framework or language

## 1. What is there and who wants it

- Read the version from the lock file, not from the range in the manifest, and find out who brings the package in (table
  below). If only another package needs it, do not enter it as your own: move it in the lock file (see under the
  table) or raise that package.
- Is the reason a security notice? Take the lowest version that has the repair, not the newest, and see that no old copy
  is left deeper in the tree.
- The version often stands in a second place: container file, CI, `.nvmrc`, `engines`, tool lists, a script address in a
  page, a type package, documents. Search for the old number.
- Some packages only work as a family with matching versions (`react` with `react-dom` and its types, a framework with
  its plugins). Raise them together.

## 2. Read what changed, for this project

Open the maker's change list or upgrade guide for **every** version between old and new, not only for the last one. Make
a list: item that breaks, search used, hits here, what you do. "0 hits" is a valid answer. Look for two kinds:

- removed or renamed: the build or the type check mostly finds these;
- **changed defaults:** nothing fails, but caching, time limits, time zones, escaping, strictness, order or cookies work
  differently. Search the change list for "default", "now" and "no longer", and look at each place that uses it.

In a version `0.y.z` everything may change (semver, rule 4). npm's `^0.2.3` therefore stops before `0.3.0`.

## 3. Order

1. On the **old** version: make its warnings visible and repair what they name.
   - pytest shows them; as errors: `pytest -W error::DeprecationWarning`. Plain Python hides them outside `__main__`:
     `python -Wa …`, for Django `python -Wa manage.py test`.
   - Node: `NODE_OPTIONS=--throw-deprecation`, or `--trace-deprecation` to see from where.
2. Raise the version, nothing else. Repair what breaks.
3. New features of the new version are not part of the task.

Go in the steps the maker advises: Django one feature release after the other, each with its latest patch; Rails one
minor version at a time; React 18.3 before 19, because it warns of what 19 removes. Tests green after each step.

## 4. Change only this one

npm, pnpm, yarn, go and .NET write the new version into the manifest themselves. With the others change the range there
first, if the new version lies outside it.

| | Who brings it in | Move only this one | Lock and manifest agree |
|---|---|---|---|
| npm | `npm explain x` | `npm install x@V` | `npm ci` |
| pnpm | `pnpm why x` | `pnpm update x@V` | `pnpm install --frozen-lockfile` |
| yarn 1 | `yarn why x` | `yarn upgrade x@V` | `yarn install --frozen-lockfile` |
| yarn 2 and later | `yarn why -R x` | `yarn up x@V` | `yarn install --immutable` |
| uv | `uv tree --invert --package x` | `uv lock --upgrade-package x==V` | `uv sync --locked` |
| poetry | `poetry show --tree --why x` | `poetry update x` | `poetry check --lock` |
| pip | `pip show x`: Required-by | edit the pin; with a `requirements.in`: `pip-compile --upgrade-package x==V` | `pip check` |
| cargo | `cargo tree -i x` | `cargo update x --precise V` | `cargo build --locked` |
| go | `go mod why -m x` | `go get x@V`, `go mod tidy` | `go mod tidy -diff` |
| composer | `composer why x` | `composer update x --with-dependencies` | `composer validate` |
| bundler | search `Gemfile.lock` | `bundle update x --conservative` | `BUNDLE_FROZEN=true bundle install` |
| .NET (SDK 8.0.4xx and later) | `dotnet nuget why <project> X` | `dotnet add <project> package X --version V` | `dotnet restore --locked-mode`, if there is a `packages.lock.json` |
| Maven | `mvn dependency:tree -Dincludes=:x` | edit `pom.xml` | no lock file: compare the whole tree before and after |
| Gradle | `./gradlew dependencyInsight --dependency x` | edit the build file or version catalog | the same with `./gradlew dependencies` |

- Only another package brings it in, and that one's range allows the new version? `npm update x`, `pnpm update x` and
  `yarn up -R x` move it in the lock file alone.
- Read the diff of the lock file. Packages that this one does not need must not move. If hundreds of lines changed, look
  at the format first: npm 7 and 8 write `lockfileVersion` 2, npm 9 and later 3. Use the version of the package manager
  that the project names.
- Never edit a lock file by hand, and never delete it to get past an error: that raises everything at once.
- Go from version 2 on: the major version is part of the import path (`example.com/mod/v2`), so all imports change.
- A conflict of peer versions (npm: `ERESOLVE`) says that another package does not support the new version yet. Raise
  that one too, or take the newest version both accept. `--force` and `--legacy-peer-deps` only hide it.
- Forcing the version of an indirect package (`overrides`, `resolutions`) is for the case that its parent has no
  release that fits. Write beside it, or in the report, when it can go.
- Two copies of one library break what keeps state or types (`npm ls react`, `cargo tree -d`): "invalid hook", an
  `instanceof` that is false, a type that does not equal itself.

## 5. Programs that rewrite code

- Start from a clean working tree, do a dry run first, then read the diff.
- Compare the number of changed files with your own search. A wrong path can end with "0 ok" and no error.
- Search for the notes they leave where they could not decide, for example `@next-codemod-error` (Next.js). Each is
  open work.
- They do not see texts, templates, settings and often tests. Search for the old names afterwards.

## 6. Proof

- Remove the installed packages, install from the lock file, then build, type check, all tests.
- Ask the running program which version it has loaded: `npm ls x`,
  `python -c "from importlib.metadata import version; print(version('x'))"`.
- Tests that replace the library with a fake say nothing about an upgrade. At least one path goes through the real one:
  a request, a rendered page, a stored row.
- Look at the output of build and start: new warnings are part of the result.
- For what users see or read, compare old and new (`rewrite.md`, part 2).
- A major version that does not fit into the task: stop at the last step that works, and report what blocks, with the
  name of the package and the number of places.

Sources (read December 2026): https://semver.org · https://github.com/npm/node-semver ·
https://docs.npmjs.com/cli/v11/using-npm/config · https://docs.djangoproject.com/en/5.2/howto/upgrade-version/ ·
https://guides.rubyonrails.org/upgrading_ruby_on_rails.html ·
https://react.dev/blog/2024/04/25/react-19-upgrade-guide · https://nextjs.org/docs/app/guides/upgrading/codemods ·
https://docs.astral.sh/uv/concepts/projects/sync/ · https://doc.rust-lang.org/cargo/commands/cargo-update.html ·
https://go.dev/ref/mod · https://getcomposer.org/doc/03-cli.md · https://pnpm.io/cli/update ·
https://pip-tools.pypa.io · https://learn.microsoft.com/dotnet/core/tools/dotnet-nuget-why ·
https://maven.apache.org/plugins/maven-dependency-plugin/tree-mojo.html ·
https://docs.gradle.org/current/userguide/viewing_debugging_dependencies.html
