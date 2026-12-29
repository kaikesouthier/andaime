# Contributing

Thank you for looking. A clear description of something that went wrong helps as much as code:
[write an issue](https://github.com/kaikesouthier/andaime/issues/new/choose). For a large change, open an issue before
you begin, so that no work is wasted.

## Build and try

It builds on Linux and on Windows. To run a worker with agents you need Linux.

- [Rust](https://rustup.rs) 1.89 or newer, a C compiler and CMake
- git and Python 3, which some tests use
- [Node](https://nodejs.org) 24.15 or newer, only if you change the panel

```sh
cargo build                              # the program, in target/debug/andaime
cargo nextest run -p andaime-store       # the tests of one crate
bash examples/tryout/run.sh              # a whole run with a pretend model (after cargo build --release)
```

The panel is TypeScript in `panel/`. Its built files are in the repository, so that Rust alone is enough to build
Andaime. After a change, build them again and commit them with it:

```sh
cd panel
npm ci
npm run build
npm run preview                          # then open http://127.0.0.1:4791/?demo
```

Its styles are the files in `panel/styles/`. The build joins them into `panel/app.css` in the order of the list `STYLES`
in `panel/scripts/panel-build.ts`, so change them there and never in `app.css`.

## Before you send it

```sh
cargo install --locked cargo-nextest cargo-deny     # once
scripts/check.sh
```

It runs what CI runs: formatting, lints, all tests, licences, and the panel's own checks. A change is ready when it
passes.

Tests that need Docker or a browser are left out by default. If you change the containers or the web tools, run them on
Linux: `cargo nextest run -p andaime-worker --run-ignored all`.

The robot customer (`crates/andaime-controller/src/run/prove/robot/`) is one file where tests use it. To run its own tests
by hand, join its parts with `testdata/join_robot.py` beside that folder: it says how.

## Where things are

| Folder | What is in it |
|---|---|
| `crates/andaime` | The program: its commands and arguments |
| `crates/andaime-controller` | The controller: panel, runs, merge gate, goals, overseer |
| `crates/andaime-worker` | The worker: containers, git, tools, updates |
| `crates/andaime-agent` | One agent's turns, and what happens when a model answers badly |
| `crates/andaime-provider` | Talking to models, and the limits on it |
| `crates/andaime-tools`, `andaime-web` | The tools agents have: files, shell, web, looking at pages |
| `crates/andaime-store` | The database |
| `crates/andaime-fake` | The pretend provider for tests |
| `crates/andaime-core`, `-proto`, `-pki`, `-release` | Shared words, messages, certificates, signed updates |
| `panel/` | The web panel |
| `skills/` | What agents read about good work of one kind |
| `deploy/` | Services, install script, the image for containers |
| `examples/` | Settings and scripts to try things with |

[HOW_IT_WORKS.md](docs/HOW_IT_WORKS.md) has the ideas. [ARCHITECTURE.md](docs/ARCHITECTURE.md) has everything else, with
a guide on how to read it.

## Rules of the code

- **No `unwrap`, `expect` or `panic!` outside tests, and no `unsafe`.** The lints refuse them.
- **Every behavior has a test.** Tests never sleep: they wait for an event, or pause the clock. A test that fails now and
  then is a bug to mend, not to run again.
- **Everything that grows has a limit:** queues, maps, output, retries.
- **Write it down before you do it.** Whatever happens must survive a restart in the middle.
- **An error says what to do next.** It is read by a person, or by a model that has to go on.
- **Plain words** in the panel, the messages and the docs. Short sentences.
- **A file has one job and at most about 500 lines**, tests in a file of their own beside it. Some older files are longer: when
  you change one of them, take out what your change touches. A split moves code and changes nothing else, in a commit of
  its own.
- A change of how Andaime works changes `docs/ARCHITECTURE.md` in the same commit, and what users notice gets a line in
  [CHANGELOG.md](CHANGELOG.md).

**A commit does one thing** and says it in English, as an order: `fix: compare open tasks by the start of their paths`. In front
stands what kind it is: `feat`, `fix`, `docs`, `test`, `refactor`, `perf` or `chore`. Why it was needed goes below, if the first line
does not say it. Every commit builds and passes its tests.

A **new dependency** needs a reason, and a licence that `deny.toml` allows.

A **skill** is a good first contribution. [skills/README.md](skills/README.md) says how to write one.

## Versions

The number says what an update means for you, by [Semantic Versioning](https://semver.org). While the first number is 0:

| Change | Next number after 0.3.0 |
|---|---|
| Only faults mended | 0.3.1 |
| Something new, or a setting, a command or the database works in another way | 0.4.0 |

From 1.0.0 on, what breaks an existing setup raises the first number, and something new the second.

Every version that goes out has all of this, made in this order:

1. Its own section in [CHANGELOG.md](CHANGELOG.md), with the day. What was under "Not released yet" moves there. If settings change
   or something must be done by hand, the section says so first.
2. The number in `Cargo.toml` (`[workspace.package]`) and `Cargo.lock`, in one commit with the section: `chore: release 0.4.0`.
3. All checks green on that commit.
4. The tag `v0.4.0` on it, and a release page with the section as its text. The tag starts the build of the finished program, which
   refuses a tag that does not fit the number or has no section.

A tag is never moved and a released file never replaced by another build: a mistake gets the next number.

## Licence

Andaime is [MIT](LICENSE). What you send is under the same licence. Send only what you wrote or may pass on. If you used a
model, say so, and read every line before you send it: it is your change.

Security problems go to [SECURITY.md](SECURITY.md), not into an issue. How we treat each other is in
[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
