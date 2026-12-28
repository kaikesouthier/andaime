# GitHub Actions and GitLab CI

State of December 2026. Versions of actions then: checkout v7, cache v6, setup-node v7, upload-artifact v7, attest v4.
Look at the action's own page before you write a number from memory.

## Try it here first

You cannot run the service in the sandbox, so:

1. Every `run:` block longer than two lines becomes a script of the project. Run it in a fresh copy with only the
   variables that the workflow sets.
2. Load the file with a YAML parser. Run `actionlint` if the project has it: it checks expressions, `needs`, inputs and
   the shell text.
3. Go through the list below for the parts you touched.
4. Write "workflow not run" into the report, and name the first thing to look at in the first real run.

## GitHub: green although something failed

- A step without `shell:` runs `bash -e`, without `pipefail`: `npm test | tee log` is green on failure. Set
  `defaults: { run: { shell: bash } }` at the top. Naming `bash` turns on `-eo pipefail`. It helps on Windows too: there
  the default is PowerShell, which goes on after a program that failed in the middle of the step.
- A job skipped by its `if:` counts as success. A job whose `needs` failed is skipped too, and may not block the merge.
  Make one last job, and tell the owner to require only that one:

```yaml
  all-checks:
    if: always()
    needs: [lint, test, build]
    runs-on: ubuntu-24.04
    steps:
      - if: contains(needs.*.result, 'failure') || contains(needs.*.result, 'cancelled') || contains(needs.*.result, 'skipped')
        run: exit 1
```

  A job that may be skipped on purpose stays out of `needs`, or you compare its result by name.
- `upload-artifact` only warns when it finds no file: set `if-no-files-found: error`.
- `continue-on-error: true` on a step makes the job green. Use it only for a step whose result a later step reads.
- Jobs chosen by changed files: a change of a lock file, of shared code or of the workflow itself runs all of them, and
  the main branch always does.

## GitHub: it does not start, or waits for ever

- A required workflow that `paths:` or `branches:` skips stays "Pending" and blocks the merge. Start it always and decide
  inside with a job condition.
- A tag or commit pushed with the workflow's own `GITHUB_TOKEN` starts no other workflow. So a release workflow with
  `on: push: tags` stays silent when another workflow made the tag. Do both in one workflow, or start the second with
  `workflow_dispatch`.
- More than three tags pushed at once start nothing.
- `schedule` and `workflow_dispatch` need the file on the default branch. In a public repository schedules are switched
  off after 60 days without activity.
- A pull request from a fork gets no secrets and a token that can only read. Steps that need them are skipped with a
  visible reason, not failed.
- A job runs up to 360 minutes by default. Set `timeout-minutes` to about three times the normal time.

## GitHub: files that are not there

- `checkout` takes one commit and no tags. For `git describe`, a changelog or a comparison with the main branch set
  `fetch-depth: 0`.
- `upload-artifact` leaves out names that begin with a dot, so a folder such as `.next` arrives empty: set
  `include-hidden-files: true` and look that no `.env` comes along.
- It also drops the execute bit (files become 644). Pack with `tar` first when programs are in it.
- Two jobs cannot upload under the same name. In a matrix put the matrix values into the name.
- `hashFiles('…')` without a match gives an empty text, and the cache keeps one key for ever. Check the printed key.

## GitHub: rights and foreign text

- At the top `permissions: { contents: read }`. Naming one right sets all others to none, so a job that needs more lists
  all it needs.
- Text from outside (title, branch name, comment, commit message) written as `${{ … }}` inside `run:` is executed. Hand
  it over in `env:` and use `"$TITLE"`.
- `pull_request_target` and `workflow_run` run with secrets. Never check out or build the code of the pull request
  there. Use `pull_request`. Since December 2026 GitHub blocks `pull_request_target` in public repositories unless the
  owner allows it, and since July 2026 `checkout` refuses the code of a fork there. Do not set `allow-unsafe-pr-checkout`
  to get past it.
- Pin foreign actions to the full commit, with the version as a comment: `uses: owner/name@<40 characters> # v7.0.1`.
  Never write a commit from memory. `git ls-remote https://github.com/owner/name 'refs/tags/v7.0.1*'` shows it; if there is
  a second line ending in `^{}`, that one is the commit.
- If `.github/workflows/actions.lock` exists (since October 2026), do not edit it by hand and keep the notation of the
  existing `uses:` lines: the tool may have turned commits into tags, and the lock file holds the commit. After each
  change of a `uses:` line run `gh actions-lock`, then `gh actions-lock --verify`. Both need the network; if you cannot run
  them, say so. Reusable workflows of other repositories are not covered: pin those to a commit.

## GitHub: faster and calmer

- Stop outdated runs of a pull request, but let every commit of the main branch finish:
  `concurrency: { group: "${{ github.workflow }}-${{ github.event.pull_request.number || github.run_id }}", cancel-in-progress: true }`.
  With `github.ref` as the group, commits on the main branch would push each other out of the queue, also without
  `cancel-in-progress`, because only one run may wait.
- A deployment has one fixed group and `cancel-in-progress: false`. A second waiting run still replaces the first one,
  unless you set `queue: max`.
- `fail-fast` is on in a matrix: the first failure stops the others. Turn it off when you need to know which systems
  fail.
- Name the runner (`ubuntu-24.04`, `macos-15`): the `-latest` names move to new systems. `macos-latest` is ARM; Intel is
  `macos-15-intel` or `macos-26-intel`. ARM Linux is `ubuntu-24.04-arm`.
- Several short jobs cost more than one: each starts a machine and installs again. Split only what takes minutes.

## GitLab

- Several commands in one entry of `script:` (a `|` block): the documentation says that only the last one decides. One
  entry for each command, or call a script with strict mode.
- `allow_failure: true` makes a job yellow and lets the pipeline pass. A `when: manual` job outside `rules` has it by
  default.
- A cache may be missing at any time and is not for handing results on. Use `artifacts` for what the next stage needs.
  Caches are restored first, so an artifact with the same path overwrites them.
- Protected branches have caches of their own. That is why the first run on the main branch finds none.
- `cache:key:files` without any of its files gives the key `default`. Add `prefix` with the system and tool version.
- New projects fetch 20 commits. For tags and history set `GIT_DEPTH: 0`.

Sources: docs.github.com/en/actions (workflow syntax, secure use, dependency caching, events, runners, concurrency),
docs.github.com "Troubleshooting required status checks", github.com/actions/upload-artifact,
github.com/github/gh-actions-lock, docs.gitlab.com/ci (yaml, caching, script, runners).
