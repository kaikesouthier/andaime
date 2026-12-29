//! The rules for a test, which are the same for every outcome: what its writer makes, what a good one is like, and
//! how it is judged.

use crate::run::prove::draft::MAX_FAULTS;
use crate::run::prove::write::TRY_TEST;

/// How a test uses a service that gives whole machines, by the variable `{name}`.
const MACHINE: &str = r#"
### A whole machine

A step that is about a whole machine is true only on one: installed with one command on a fresh server, there again
after a reboot or a power cut, reached from a second machine. A folder that plays the server shows none of that. Your
task's instructions say what `${name}` gives and how it is used; it is there in every run of your test. A step that
needs no machine stays in the checkout.

- `robot.place("{name}")` gives the run a place of its own and waits for a free one. When there is none, the run says
  nothing about the product and is made again later. Never go on without a place, and never call it the product's fault.
- Have one way, not two. The machine is there in every run, also when `try_test` runs the pretend product: a step that
  plays it in a folder where it seems to be missing, or gives up, was never tried.
- Where a program that does the usual with the service is offered, copy it into `test/` and use it.
- If the recipe puts a stand-in at `${name}`, the real address is in `$REAL_{name}`, and `robot.place` takes that one. Where
  the product itself has to use the real service, `test.json` says so for your test alone:
  `"env": {"{name}": "$REAL_{name}"}`, with every other setting that holds only for the stand-in.
- Copy to the machine what a new user would have (the files of the checkout, without `.git` and `$PROOF`), run there
  the one command they would run, and look from outside: pages over the network, and by SSH only what the steps name.
  What runs in the checkout has no part in that: leave it out of `through`, which may then be empty.
- One machine carries all the steps, for each run makes a new one, which takes a minute. Leave room for that and for
  the longest time the steps allow: `secs` may be up to 900. Say in `names` which system it is and what is on it.
- The pretend product of such a test is a small installer of your own that is run in the same way: a setting in `env`
  names the command, and `pretend.env` names yours. It installs only what the steps need to be seen.
"#;

/// All the rules for whoever writes the test of the outcome `id`. `machine`: the variable of the service that gives
/// whole machines, if there is one.
pub(super) fn told(id: &str, machine: Option<&str>) -> String {
    let mut s = files(&id.to_ascii_lowercase());
    s.push_str(GOOD_TEST);
    s.push_str(NAMES);
    s.push_str(STAND_INS);
    s.push_str(&pretend());
    s.push_str(&judged());
    if let Some(name) = machine {
        s.push_str(&MACHINE.replace("{name}", name));
    }
    s
}

/// The files a test is made of. `id`: the outcome in small letters, for their names.
fn files(id: &str) -> String {
    format!(
        r#"
You write:

- `test.json`:

```json
{{
  "run": "python3 \"$PROOF/{id}.py\"",
  "secs": 300,
  "names": [["Page /credit: a form with the field 'Amount' and the button 'Add credit'", "…"], ["…"]],
  "not_here": ["That a real payment arrives"],
  "through": ["backend", "payments"],
  "pretend": {{
    "start": "exec python3 \"$PROOF/pretend.py\"",
    "ready": "python3 -c \"import urllib.request as u; u.urlopen('$SITE_URL/')\"",
    "faults": [{{"name": "counts-twice", "step": 4, "says": "a payment that is reported twice is added twice"}}]
  }}
}}
```

- `test/`: the test's files, such as `test/{id}.py`.
- `recipe.json`, only if the recipe lacks something: the fields of `given/recipe.json` that you add or change. The whole
  product is built and started for every test: leave `build` out.
  A stand-in goes into `stand_ins` with `name`, `start` (it stays in the foreground) and `ready` (ends well once it
  answers), its program into `stand-ins/`, and what tells the product about it (an address, a key made for the test)
  into `env`, which every program gets. A Debian package that only the test needs goes into `packages`:
  `["python3-paramiko"]`. A setting for your test alone goes into `env` of `test.json`; builders see only the recipe's,
  so say yours in `names`.
- `pretend/`: the pretend product, see below.

At run time all these files lie together in `$PROOF`, without their folders: `test/{id}.py` is `$PROOF/{id}.py`. Give
each a name of its own. The test runs in a checkout of the project, with `$PROOF`, `$RUN` (the product's data folder,
empty at the start), `$SEED`, `$RESTART` and all of `env`. `robot.run` prints a line for each step and ends at the first
that is not ok.
"#
    )
}

/// What makes a test one that can be trusted.
const GOOD_TEST: &str = r#"
### A good test

- **From outside.** Use the product as the one it is made for does: from the front page along links and buttons,
  through the interface as another program would, or as the finished command with real arguments and files. Never call
  the project's own scripts, import its code or read its source. Of a library, use what it offers to others.
- **Behind its back.** Where a step says that something is so, ask a second witness that no page can fool: the
  stand-in, the stored data in `$RUN`, or a tool that is known to be right.
- **New values in every run**, from `robot.fresh` and `robot.number`: also amounts, names and counts. A fixed answer
  must fail.
- **What must not happen** matters as much, where the steps say so: twice, for somebody else, without paying, with a
  forged message.
- **A restart** wherever the product keeps something: call `robot.restart()`, then look again.
- **A part that is down** is one program or stand-in of the recipe, by its name there: `robot.switch_off("backend")`,
  and `robot.switch_on("backend")` starts it again. Never send a process signals.
- **It does not ask what it runs on**: the same calls and checks for the pretend product and the real one.
- **Only what the steps say.** Any answer from 200 to 299 is a yes, unless a step names the number. Do not look for a
  heading or a sentence that no name gives.
- **No luck.** Where the product may take a moment, use `robot.wait_until`; do not sleep.
- **When it fails, tell a builder** which page or address it was, what was done, what was expected and what was there.
  Never the values of the run, and never how you checked behind the product's back.
- Pages are read over HTTP, without a browser, so a form must work as its HTML says. Say so in the names.

For a command, a library or a file that is made, the recipe has a `build` and no `start`, and a setting in `env` says
where the finished program is: `"env": {"TOOL": "$PWD/target/release/tool"}`. The build runs once, before any test
has its `$RUN`, so it writes below `$PWD`. What must be faster or smaller is measured beside what it is compared
with, several times in turn; ask for a clear difference. What must stay true, such as tests that passed
before, is compared with a list in `test/`.
"#;

/// What the names are for, by which builders learn what the test looks for.
const NAMES: &str = r#"
### Names: all that builders know

They read the steps and `names`, one list for each step (at most 40 names of 300 characters), and nothing else of
yours. Whatever your test looks for must be in there: pages, the words on links, fields and buttons, addresses,
settings from `env` and what is behind them, the form of stored data you read. Take the names that the repository, its
documents and the goal have already. Choose only what is still open, the simplest to build, and do not prescribe how
the inside works. Never ask for a button or an address that only a test would use, such as one that runs commands on a
customer's server: do that from behind, or as a customer can, with their own code or by SSH.
"#;

/// How a service outside the product is played.
const STAND_INS: &str = r#"
### Stand-ins

A stand-in plays an outside service. Make it from **the service's own public description** on the web, never from this
project's client, which may be wrong, and give the page you used at the top of its file. It checks what it is sent as
the real one does (address, method, sign-in, fields), refuses what that would refuse, and keeps its state while the
product restarts. What a person does at the real service, such as paying, and what only your test asks it, gets
addresses under `/_test/`: do not put those into `names`.

**What the product starts itself**, such as a game, is no service: no honest product asks one that runs already. Put a
small program under the real one's name into `stand-ins/bin/`, first in `PATH`. It notes in `$RUN` how it was started
and shows outside what the real one does. It is not in `through`. Never play a part of the product.
"#;

/// The small product that the test is tried on, and what is wrong with it on purpose.
fn pretend() -> String {
    format!(
        r#"
### The pretend product and its faults

`pretend/` holds one small program that does honestly what the steps and your names say, and keeps its data in `$RUN`
over a restart. It stands in place of all the product's own programs, listens where they would, and uses the stand-ins
as they must. While your test has one of those programs switched off, there is a file `$RUN/off/<its name>`: act as the
product should without it. For a product that is only run, `start` makes the program where `pretend.env` points the setting
(`"env": {{"TOOL": "$RUN/tool"}}`), writes the value of `FAULT` into it, and ends; `ready` sees that it is there.

The setting `FAULT` holds a fault's name (small letters, digits, `-`) or nothing: with it the product is wrong in just
that way. Every step needs at least one fault that breaks what it says; at most {MAX_FAULTS} in all. Take what hurts:
a page made up without the backend, data lost in the restart, counted twice, shown to the wrong person, a forged
message believed.
"#
    )
}

/// What the machine tries before it takes the test.
fn judged() -> String {
    format!(
        r#"
### How it is judged

Call `{TRY_TEST}` as often as you need. It runs your test on

- the pretend product, twice and with other values: every step must work;
- each fault: its step must say so. An earlier one may say "wrong" too, so never make that weaker;
- the pretend product without each stand-in in `through`: it must fail. `through` names the programs and stand-ins
  without which the outcome cannot work;
- the outcomes that work today, whole or in part, if you change the recipe: each must come as far as it does now;
- the real product as it is on main: it may fail at any step but must give an answer. If every step works there, it
  must fail without each program in `through`.

`{{"only": "good"}}`, `{{"only": "main"}}` or a fault's name tries just that one. When all of it is
right, call `finish`: another agent approves the test or says what is wrong. If the outcome cannot be tested as it is
written, call `finish` with `blocked` and say why.
"#
    )
}
