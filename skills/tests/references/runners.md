# Runners: old code, counting, repeating

## Run a new test on the old code

From the root of the repository, in one shell:

```sh
F=src/price.py                                  # the product file you changed
K=$(mktemp); cp "$F" "$K"
git show HEAD:"$F" > "$F"                       # HEAD, or the commit you began from
<run the one test>                              # must be red, for the reason you wrote it
cp "$K" "$F" && git diff --stat                 # your version is back
```

- "Module not found" or "no such function" is red for the wrong reason when the test is about a value. Then keep your
  file and break the one line instead.
- Put the file back with `cp`, not with `mv` or `cp -p`. Make, and Cargo by default, compare times: an older time on the
  file means they keep the broken build.
- Python takes the old bytecode when a file has the same size and was written in the same second. A script that turns
  `<` into `>`, runs and turns it back can test the wrong version: set `PYTHONDONTWRITEBYTECODE=1`.
- No `git stash` where several working copies hang on one repository: they share one stash, and you may pop another's.
- Break one thing at a time: turn a condition round, return an empty list, skip the write, swap two arguments, rename a
  field that is sent. Each must turn at least one test red. Afterwards run once more and see green.

## What each runner calls success

Checked in 2026. "The loop" is `for i in $(seq 20); do <command> || break; done`. The last column says when a run ends with
0 (success) although nothing was proved.

| Runner | One test, with details | Repeat, other order | Traps |
|---|---|---|---|
| pytest | `pytest -ra path::name` (`-ra` lists skips) | the loop; `pytest-randomly`, if the project has it | All skipped: 0. No tests: 5. `parametrize` over an empty list is a skip; set `empty_parameter_set_mark = fail_at_collect`. A failure in a thread is only a warning; set `filterwarnings = error::pytest.PytestUnhandledThreadExceptionWarning`. `async def` without a plugin: skipped before 8.4, fails since. |
| unittest | `python -m unittest -v mod.Class.test` | the loop | All skipped: 0. No tests: 5 since Python 3.12, 0 before. `async def` in a plain `TestCase` never runs and passes; use `IsolatedAsyncioTestCase`. A failed assert in a thread passes. |
| node --test | `node --test --test-name-pattern=x f.test.mjs` | the loop; `--test-randomize` from Node 24.16 and 26.1 | No file matches: 0, "tests 0". A file without tests, or a name that matches nothing, counts as one passed test. `todo` tests may fail: 0. |
| Vitest | `npx vitest run f.test.ts -t name` | `--repeats 20`, `--sequence.shuffle.tests` | Without `run` it may stay open and watch. A test without any assertion passes; set `expect.requireAssertions: true`. |
| Jest | `npx jest f.test.ts -t name` | the loop; `--randomize` | An `expect(...).resolves` or `.rejects` without `await` is not waited for; `expect.hasAssertions()`. Outside CI a missing snapshot is written and passes; `--ci` refuses it. |
| Go | `go test -v -run '^TestX$' ./pkg` | `go test -count=20 -race -shuffle=on ./pkg` | "(cached)" means it did not run now: `-count=1`. "no tests to run" and "[no test files]": 0. A file with a build tag is left out without a word. `t.Fatal` only from the test's own goroutine. |
| Cargo | `cargo test name -- --nocapture` | the loop | A name that matches nothing: "0 passed; 3 filtered out", 0. A source file that no `mod` line names is never compiled. `#[should_panic]` accepts any panic; add `expected = "..."`. It stops after the first red executable: `--no-fail-fast`. |
| PHPUnit | `phpunit --filter name --display-skipped` | `--order-by random` | Skipped or without assertion ("risky"): 0; add `--fail-on-skipped --fail-on-risky`. |
| Gradle | `./gradlew test --tests 'pkg.Class' --rerun` | the loop with `--rerun` | "UP-TO-DATE" means it did not run. |
| Maven | `mvn test -Dtest='Class#method'` | the loop | Only classes named `Test*`, `*Test`, `*Tests` or `*TestCase` run. `*IT` belongs to the Failsafe plugin and runs in `mvn verify`, if the project has it. No tests: 0. |
| dotnet (VSTest) | `dotnet test --filter FullyQualifiedName~x` | the loop | No match: a warning and 0. xUnit does not know `Name~x`. `--no-build` tests the old build. |

In Java a JUnit 4 test runs on the newer JUnit platform only with the Vintage engine: look whether it was counted.

Settings such as these go into the project's configuration only when the task is about tests or the project has them
already. Otherwise read the output with these traps in mind.

## Python: names and stand-ins

- Two test functions with the same name in one file or class: the second replaces the first, which never runs.
- `assertRaises(Exception)` is also pleased by a typing error in the test. Name the exact exception and check its text.
- `Mock()` has every attribute and takes every argument. `create_autospec(RealClient)` refuses a call that the real one
  would refuse.

## A known fault you may not mend here

Mark the one case, not the file, give the reason, and make the mark turn loud when the fault is gone:
`@pytest.mark.xfail(strict=True, raises=AssertionError, reason="...")`. In unittest `@expectedFailure` turns the run red
when the test passes. Without `strict` pytest ends with success either way. Elsewhere: `test.failing` (Jest),
`test.fails` (Vitest), `test.fail` (Playwright), `{ expectFailure: true }` (node --test from 24.14 and 25.5). Name the
fault in your report as well. This is never the way out for the behaviour your own task asks for.

## Snapshots and recorded output

`-u` (Jest, Vitest) and `--update-snapshots` write down whatever comes out now. Read the difference line by line before
you accept it, and have the values that matter as plain assertions beside it.

Sources: docs.pytest.org (exit codes, changelog 8.4 and 9.0, reference), docs.python.org/3/library/unittest.html and
unittest.mock.html, nodejs.org/api/test.html and cli.html, vitest.dev/config, jestjs.io/docs/cli, pkg.go.dev/cmd/go,
doc.rust-lang.org/cargo/commands/cargo-test.html, docs.phpunit.de/en/13.2, docs.gradle.org (java_testing),
maven.apache.org/surefire, docs.junit.org, learn.microsoft.com (dotnet-test-vstest), git-scm.com/docs/git-worktree.
