//! Proving outcomes: the machine builds the finished product, starts it and uses it as a
//! customer would.
//!
//! A project's outcomes ([`andaime_store::OutcomeRow`]) say in a customer's words what must be
//! true. For each there is a **proof**: a program that carries the steps out from outside and
//! prints one line for every step. The project's **recipe** says how to build and start the whole
//! product. Both are kept in the store, outside the repository, so no change of the project can
//! weaken them.
//!
//! - [`run_prover`] runs the proofs on main, in a clean checkout, when something landed. It never
//!   holds a merge back.
//! - A batch that is about to land is tried with the proofs of what works on main, beside its checks, and one
//!   that breaks some of it does not land ([`kept`]).
//! - Each outcome that does not work and has what it needs gets one piece of work at a time, straight
//!   from the machine ([`next`]), again and again, until it works or is stuck. Work that got further
//!   and is in the merge gate has the next piece built on it meanwhile ([`ahead`]).
//! - The builder of that piece runs the same proof on its own branch ([`tool`]).
//! - An outcome without a proof gets one written ([`write`]): by an agent that builds none of it,
//!   tried on a small pretend product and on that product with each of its faults ([`exam`]), and
//!   approved by the auditor. With a plan all of them are written at the same time ([`beside`]).
//! - Before the first work with a test, and when work brought an outcome no further, the auditor
//!   compares the test with the product before anybody builds ([`doubt`]): a test that is wrong is
//!   mended. Work that only moved the place where the test stops got further too ([`stop`]).
//! - What worked once and broke is repaired first, and whoever repairs it reads what landed since
//!   ([`broke`]).
//! - What was given up is tried again after a pause ([`again`]).
//! - Before all that, many agents find things out and plan at once, and one makes one plan of it
//!   ([`wave`]): until that is there no test is written and nothing is built. Then many build its first
//!   slice at once, and as many outcomes as the team can carry are worked on.
//! - The outcomes themselves come from the owner's brief ([`look`]): an agent reads it and writes
//!   the list, code and the auditor check it, and what the owner says later changes it.
//! - Whether something looks and feels right no test says: the owner is shown it and asked ([`yours`]).
//!
//! # What a proof can count on
//!
//! It runs in the checkout with `PROOF` (the folder with its files and the recipe's), `RUN` (a
//! new, empty folder for the product's data), `SEED` (a text that is new in every run) and
//! `RESTART` (`sh "$RESTART"` stops the product, starts it with the same data and waits until it
//! is ready). For step 1, 2, … it prints `STEP 1 ok`, or `STEP 2 wrong <what it found>` (carried
//! out, but not true) or `STEP 2 stuck <what it looked for>` (it could not be carried out), and
//! ends there. `NOTE <text>` is for the owner alone, and `WENT <text>` before a step that did not
//! work says what was asked last and what came back. Beside its files lies `robot.py`, which reads
//! pages and fills in forms as a person does, for proofs written in Python.

mod again;
pub(crate) mod ahead;
mod apart;
mod beside;
mod brief;
mod broke;
pub(crate) mod claim;
pub(crate) mod critic;
mod doubt;
mod draft;
mod exam;
pub(crate) mod kept;
mod left;
pub mod look;
pub(crate) mod next;
mod round;
mod script;
mod shaky;
pub mod shown;
mod stop;
mod took;
pub(crate) mod tool;
mod travel;
mod walk;
pub mod wave;
pub(crate) mod words;
pub(crate) mod write;
pub(crate) mod yours;

pub use apart::run_apart;
pub(crate) use critic::is_through;
pub use critic::run_critic;
pub(crate) use round::ask_now;
pub use round::run_prover;
pub(crate) use script::lay_over;
pub use walk::run_walker;
pub(crate) use write::words;
pub use yours::run_yours;

use super::{RunCtx, RunEvent};
use andaime_store::{NewTask, OutcomeData, OutcomeRow, OutcomeState, ProofResult, ProofRunRow, Store, StoreError};
use futures::try_join;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::Path;

/// The most a recipe's files and a proof's files may hold together, in bytes: as they are, and
/// packed, for they travel inside one command.
const MAX_FILES_BYTES: usize = 400 * 1024;
const MAX_PACKED_BYTES: usize = 84 * 1024;
/// The longest build, start and proof, in seconds.
const MAX_BUILD_SECS: u32 = 1200;
const MAX_START_SECS: u32 = 300;
/// How long a program may take until it is ready where a recipe does not say it.
const START_SECS: u32 = 60;
const MAX_PROOF_SECS: u32 = 900;
/// The most programs a product and its stand-ins are started from.
const MAX_SERVICES: usize = 12;
/// The most Debian packages the tests may need besides the product's.
const MAX_PACKAGES: usize = 20;
/// The most steps of one outcome.
const MAX_STEPS: usize = 12;
/// The file every proof finds beside its own, and what is in it.
const ROBOT: &str = "robot.py";
const ROBOT_TEXT: &str = include_str!("prove/robot.py");
/// What the product is called where a pretend one stands in its place.
const PRETEND: &str = "product";
/// The most outcomes a project may have at once.
pub(crate) const MAX_OUTCOMES: usize = 40;

/// One program of the product, or one that plays an outside service.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub name: String,
    /// The command that runs it. It goes on until it is stopped.
    pub start: String,
    /// A command that ends well once it is ready.
    pub ready: String,
}

/// How the whole product is built and started.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Recipe {
    /// Files the commands use, by their path below `$PROOF`, such as a stand-in's program.
    pub files: BTreeMap<String, String>,
    /// The command that builds it, in the checkout.
    pub build: String,
    pub build_secs: u32,
    /// Settings of every program. `$RUN`, `$PROOF`, `$SEED` and `$PWD` (the checkout) are filled in.
    pub env: BTreeMap<String, String>,
    /// Programs that play outside services. They are not restarted with the product.
    pub stand_ins: Vec<Service>,
    /// The product's own programs, in the order they are started.
    pub start: Vec<Service>,
    /// How long one program may take until it is ready. 0: as long as usual ([`Recipe::ready_secs`]).
    pub start_secs: u32,
    /// Debian packages that only the tests need. The product declares its own in its `Aptfile`, where no
    /// test may write.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
    /// The programs that a pretend product stands in place of. A test switches one of them off as it
    /// does with the real product, and does not learn which it runs on.
    #[serde(skip)]
    pub(crate) played: Vec<String>,
    /// Whether a pretend product is what this starts.
    #[serde(skip)]
    pub(crate) pretends: bool,
    /// The step that has to notice what is wrong with the pretend product: the test goes on up to it
    /// where an earlier one notices it too. 0: it ends at the first that does not work, as always.
    #[serde(skip)]
    pub(crate) go_on_to: u32,
}

/// How one outcome is proven.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Proof {
    /// The command that carries the steps out.
    pub run: String,
    /// Its files, by their path below `$PROOF`.
    pub files: BTreeMap<String, String>,
    pub secs: u32,
    /// Settings of the recipe that are different for this proof, such as a real service in place of
    /// its stand-in: `$REAL_<name>` is what the setting `<name>` hides.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The programs and stand-ins without which the outcome cannot work: with one of them
    /// switched off the proof must fail, or something only pretends.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub through: Vec<String>,
    /// What the proof itself was tried on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pretend: Option<Pretend>,
}

impl Proof {
    /// Whether it makes machines of its own with one of `services`, the variables of those that give
    /// places. That takes minutes, so it is tried beside the rounds, and no change waits for it.
    ///
    /// The name alone does not say so: most tests ask the stand-in that the recipe puts there.
    pub(crate) fn makes_machines(&self, services: &[String]) -> bool {
        let texts = || std::iter::once(&self.run).chain(self.files.values());
        let named = |text: &String| services.iter().any(|name| text.contains(name));
        let asks = |text: &String| text.contains("/.place") || calls(text, "place(");
        self.gives_real(services) || (texts().any(named) && texts().any(asks))
    }

    /// Whether the product itself gets one of `services`, in place of its stand-in.
    fn gives_real(&self, services: &[String]) -> bool {
        let real = |value: &String| services.iter().any(|name| value.contains(&format!("$REAL_{name}")));
        self.env.values().any(real)
    }

    /// Whether it makes a machine and the product does not: then the product is on that machine.
    pub(crate) fn installs(&self, services: &[String]) -> bool {
        self.makes_machines(services) && !self.gives_real(services)
    }

    /// Takes the product's own programs in the checkout off what it goes through. They have no part in a product
    /// that is installed on a machine: seen live, an installer that did all its steps was called a pretender
    /// three times, for they were done as well with the panel in the checkout switched off.
    fn goes_past(&mut self, recipe: &Recipe) {
        self.through.retain(|name| !recipe.start.iter().any(|own| own.name == *name));
    }
}

/// Whether `text` has `call` where no longer name ends with it, as `replace(` does with `place(`.
fn calls(text: &str, call: &str) -> bool {
    text.match_indices(call).any(|(at, _)| {
        let before = text.get(..at).and_then(|before| before.chars().next_back());
        !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

/// The variables that give the tests of this project whole machines of their own.
pub(crate) fn machines(ctx: &RunCtx) -> Vec<String> {
    ctx.hub.services().map(|all| all.with_places(&ctx.settings.project)).unwrap_or_default()
}

/// The worker for a try of all `proofs` that an agent on the worker `own` asked for: another one where `own` does
/// not reach the machines that one of them makes.
pub(crate) fn where_to_try<'a>(
    ctx: &RunCtx,
    exec: &dyn super::gate::GateExec,
    proofs: impl IntoIterator<Item = &'a Proof>,
    own: &str,
) -> String {
    let from = ctx.hub.services().and_then(|all| all.place_workers(&ctx.settings.project));
    let Some(from) = from.filter(|from| !from.contains(own)) else {
        return own.to_owned();
    };
    let machines = machines(ctx);
    if !proofs.into_iter().any(|proof| proof.makes_machines(&machines)) {
        return own.to_owned();
    }
    round::idle_first(ctx, exec).into_iter().find(|w| from.contains(w)).unwrap_or_else(|| own.to_owned())
}

/// A small product that can do one outcome and nothing else, and the ways it can be wrong: the
/// proof must pass on it and notice each of those.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Pretend {
    /// Its files, by their path below `$PROOF`.
    pub files: BTreeMap<String, String>,
    /// Settings that are different with it, such as where the proof finds the program it runs.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The command that runs it, in place of all the product's own programs, or that puts it
    /// where the settings say. `FAULT` holds the name of the fault it has, or nothing.
    pub start: String,
    pub ready: String,
    pub faults: Vec<Fault>,
}

/// One way a product can be wrong.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Fault {
    pub name: String,
    /// The step that must notice it, from 1.
    pub step: u32,
    /// What is wrong, in plain words.
    pub says: String,
}

/// Whether so many files fit into one command.
fn check_size(files: &[&BTreeMap<String, String>]) -> Result<(), String> {
    let texts = || files.iter().flat_map(|f| f.values());
    let all: usize = texts().map(String::len).sum();
    if all > MAX_FILES_BYTES {
        return Err(format!("its files and the recipe's hold {all} bytes; at most {MAX_FILES_BYTES} fit"));
    }
    let packed: usize = texts().map(|t| script::pack(t).len()).sum();
    if packed > MAX_PACKED_BYTES {
        return Err(format!(
            "its files and the recipe's hold {packed} bytes once they are packed; at most {MAX_PACKED_BYTES} fit"
        ));
    }
    Ok(())
}

fn check_files(files: &BTreeMap<String, String>) -> Result<(), String> {
    for name in files.keys() {
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        if name.split('/').any(|part| part.is_empty() || part.starts_with('.') || !part.chars().all(plain)) {
            return Err(format!("`{name}` is not a plain relative path"));
        }
    }
    Ok(())
}

/// Debian's rule for package names, and no `-` at the end: `apt-get install x-` removes `x`. The worker
/// has the same one for an `Aptfile`.
fn is_package(name: &str) -> bool {
    (2..=64).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && !name.ends_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.'))
}

fn check_secs(what: &str, secs: u32, max: u32) -> Result<(), String> {
    if (1..=max).contains(&secs) { Ok(()) } else { Err(format!("`{what}` must be 1 to {max} seconds, not {secs}")) }
}

impl Recipe {
    /// Whether it can be used.
    ///
    /// # Errors
    /// What is wrong with it.
    pub fn check(&self) -> Result<(), String> {
        check_files(&self.files)?;
        if self.build.trim().is_empty() {
            return Err("`build` is empty: a product without a build says `true`".into());
        }
        self.check_build()?;
        self.check_named()?;
        check_secs("build_secs", self.build_secs, MAX_BUILD_SECS)?;
        check_secs("start_secs", self.ready_secs(), MAX_START_SECS)?;
        if let Some(odd) = self.packages.iter().find(|name| !is_package(name)) {
            return Err(format!(
                "`packages` names `{odd}`, which is no Debian package: one plain name each, no version"
            ));
        }
        if self.packages.len() > MAX_PACKAGES {
            return Err(format!("{} packages; at most {MAX_PACKAGES} can be added for the tests", self.packages.len()));
        }
        let mut names: Vec<&str> = Vec::new();
        for s in self.stand_ins.iter().chain(&self.start) {
            let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-');
            if s.name.is_empty() || s.name.len() > 32 || !s.name.chars().all(plain) || s.name.starts_with('-') {
                return Err(format!("`{}` is no program's name: use small letters, digits, `-` and `_`", s.name));
            }
            if names.contains(&s.name.as_str()) || s.name == "proof" {
                return Err(format!("the name `{}` is used twice", s.name));
            }
            if s.start.trim().is_empty() || s.ready.trim().is_empty() {
                return Err(format!("`{}` needs `start` and `ready`", s.name));
            }
            names.push(&s.name);
        }
        if names.len() > MAX_SERVICES {
            return Err(format!("{} programs; at most {MAX_SERVICES} can be started", names.len()));
        }
        let own = ["PROOF", "RUN", "SEED", "RESTART", "FAULT", "GO_ON_TO", "W", "SECS", "PATH", "HOME"];
        for name in self.env.keys() {
            let plain = name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            if !plain
                || name.starts_with(|c: char| c.is_ascii_digit())
                || name.is_empty()
                || own.contains(&name.as_str())
            {
                return Err(format!("`{name}` cannot be the name of a setting"));
            }
        }
        Ok(())
    }

    /// How long one program may take until it is ready.
    fn ready_secs(&self) -> u32 {
        if self.start_secs == 0 { START_SECS } else { self.start_secs }
    }

    /// Whether `build` uses only what there is when it runs: once, in the checkout, before any test
    /// has a folder of its own.
    fn check_build(&self) -> Result<(), String> {
        let used = |name: &str| {
            self.build.split('$').skip(1).any(|rest| {
                let rest = rest.strip_prefix('{').unwrap_or(rest);
                let end = |c: char| !(c.is_ascii_alphanumeric() || c == '_');
                rest.split(end).next() == Some(name)
            })
        };
        match ["RUN", "PROOF", "SEED", "RESTART"].into_iter().find(|name| used(name)) {
            Some(name) => Err(format!(
                "`build` uses `${name}`, which is only there while a test runs: the build runs once before that, in the \
                 checkout. Build into a folder below `$PWD` and let the settings and `start` take the program from there"
            )),
            None => Ok(()),
        }
    }

    /// Whether every file of the tests that a program is started from comes with the recipe. What lies in
    /// the folder of one test is not there for the others, so all of them would stop.
    fn check_named(&self) -> Result<(), String> {
        let there = |name: &str| name == ROBOT || self.files.keys().any(|file| Path::new(file).starts_with(name));
        for (own, s) in self.stand_ins.iter().map(|s| (false, s)).chain(self.start.iter().map(|s| (true, s))) {
            let named = script::proof_files(&s.start).chain(script::proof_files(&s.ready));
            let Some(lost) = named.into_iter().find(|name| !there(name)) else { continue };
            let how = if own {
                "It is one of the product's own programs: name the command that starts it from the checkout, a script \
                 of the repository if there is none yet, and never a pretend product"
            } else {
                "Lay that file into `stand-ins/`"
            };
            return Err(format!(
                "`{}` runs `$PROOF/{lost}`, which is no file of the recipe, so it does not start for the other tests: \
                 `test/` and `pretend/` are there for one test only. {how}",
                s.name
            ));
        }
        Ok(())
    }

    /// This recipe with what `more` says added or changed: its settings, files and programs by
    /// name, and what else it does not leave empty.
    fn with(&self, more: &Self) -> Self {
        let mut new = self.clone();
        new.files.extend(more.files.clone());
        new.env.extend(more.env.clone());
        for (have, given) in [(&mut new.stand_ins, &more.stand_ins), (&mut new.start, &more.start)] {
            for service in given {
                match have.iter_mut().find(|s| s.name == service.name) {
                    Some(old) => old.clone_from(service),
                    None => have.push(service.clone()),
                }
            }
        }
        if !more.build.is_empty() {
            new.build.clone_from(&more.build);
        }
        for (have, given) in [(&mut new.build_secs, more.build_secs), (&mut new.start_secs, more.start_secs)] {
            if given > 0 {
                *have = given;
            }
        }
        new.packages.extend(more.packages.iter().cloned());
        new.packages.sort();
        new.packages.dedup();
        new
    }

    /// Those of `files`, a test's or a pretend product's, that count beside this recipe. All tests share the
    /// recipe's, and it says how each is started. So a test that brings its own copy of one gets the shared one
    /// all the same: when a stand-in changed, every test with an older copy stood before a program that did not
    /// answer as the recipe says.
    fn beside<'a>(
        &self,
        files: &'a BTreeMap<String, String>,
    ) -> impl Iterator<Item = (&'a String, &'a String)> + use<'a, '_> {
        files.iter().filter(|(name, _)| !self.files.contains_key(*name))
    }

    /// This recipe with the program or stand-in `name` switched off.
    fn without(&self, name: &str) -> Self {
        let mut new = self.clone();
        new.stand_ins.retain(|s| s.name != name);
        new.start.retain(|s| s.name != name);
        new
    }

    /// This recipe with `pretend` in place of the whole product, with the fault `fault` or none.
    fn pretending(&self, pretend: &Pretend, fault: Option<&Fault>) -> Self {
        let mut new = self.clone();
        new.files.extend(self.beside(&pretend.files).map(|(name, text)| (name.clone(), text.clone())));
        new.env.extend(pretend.env.clone());
        // Only that product is told: a proof that could read it would notice every fault.
        let name = fault.map_or("", |f| f.name.as_str());
        let start = format!("export FAULT={}\n{}", script::word(name), pretend.start);
        new.played = self.start.iter().map(|s| s.name.clone()).collect();
        new.pretends = true;
        new.go_on_to = fault.map_or(0, |f| f.step);
        new.start = vec![Service { name: PRETEND.into(), start, ready: pretend.ready.clone() }];
        new
    }
}

impl Proof {
    /// Whether it can be used with `recipe`.
    ///
    /// # Errors
    /// What is wrong with it.
    pub fn check(&self, recipe: Option<&Recipe>) -> Result<(), String> {
        check_files(&self.files)?;
        if self.run.trim().is_empty() {
            return Err("`run` is empty: name the command that carries the steps out".into());
        }
        check_secs("secs", self.secs, MAX_PROOF_SECS)?;
        if let Some(name) = self.env.keys().find(|name| recipe.is_some_and(|r| !r.env.contains_key(*name))) {
            return Err(format!("`env` changes the setting `{name}`, which the recipe does not have"));
        }
        if self.files.contains_key(ROBOT) {
            return Err(format!("`{ROBOT}` is the machine's own file: name yours differently"));
        }
        if let Some(recipe) = recipe {
            let known = |name: &String| recipe.stand_ins.iter().chain(&recipe.start).any(|s| s.name == *name);
            if let Some(unknown) = self.through.iter().find(|name| !known(name)) {
                return Err(format!("`through` names `{unknown}`, which is no program or stand-in of the recipe"));
            }
        }
        let mut files = vec![&self.files];
        files.extend(recipe.map(|r| &r.files));
        files.extend(self.pretend.as_ref().map(|p| &p.files));
        check_size(&files)
    }
}

/// Whether `id` can name an outcome: it is part of exec ids and addresses.
#[must_use]
pub fn valid_id(id: &str) -> bool {
    (1..=24).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Whether an outcome's words can be used.
///
/// # Errors
/// What is wrong with them.
pub fn check_words(data: &OutcomeData) -> Result<(), String> {
    let line = |what: &str, text: &str, max: usize| {
        let n = text.trim().chars().count();
        if n == 0 || n > max || text.chars().any(char::is_control) {
            return Err(format!("{what} must be one line of 1 to {max} characters"));
        }
        Ok(())
    };
    line("`says`", &data.says, 160)?;
    if !["journey", "list", "guard", "measure", "approval"].contains(&data.kind.as_str()) {
        return Err(format!("`kind` must be journey, list, guard, measure or approval, not {:?}", data.kind));
    }
    if data.steps.is_empty() || data.steps.len() > MAX_STEPS {
        return Err(format!("an outcome has 1 to {MAX_STEPS} steps, not {}", data.steps.len()));
    }
    for (i, step) in data.steps.iter().enumerate() {
        line(&format!("step {}", i + 1), &step.says, 200)?;
        if step.names.len() > 40 || step.names.iter().any(|n| n.chars().count() > 300) {
            return Err(format!("step {} names too much", i + 1));
        }
    }
    Ok(())
}

/// What an outcome needs of another: that one's id, and how many of its first steps where not all of
/// it has to work. Written `A2`, or `A2:3` for the first three steps.
pub(crate) fn needed(need: &str) -> (&str, Option<u32>) {
    match need.split_once(':').map(|(id, steps)| (id, steps.parse())) {
        Some((id, Ok(steps))) if steps > 0 => (id, Some(steps)),
        _ => (need, None),
    }
}

/// What is wrong with the outcome `id` beside the others of its project. `all`: every outcome by its
/// id, this one too. Whoever makes or changes an outcome asks this.
pub(crate) fn unfit(id: &str, data: &OutcomeData, all: &BTreeMap<&str, &OutcomeData>) -> Vec<String> {
    let mut wrong = Vec::new();
    if !valid_id(id) {
        wrong.push("an outcome's id is 1 to 24 letters, digits, `-` or `_`".to_owned());
    }
    wrong.extend(check_words(data).err());
    let known = |n: &String| needed(n).0 != id && all.contains_key(needed(n).0);
    if let Some(unknown) = data.all_needs().find(|n| !known(n)) {
        wrong.push(format!("it needs `{unknown}`, which is no other outcome of the project"));
    }
    if let Some(circle) = circle(id, data, all) {
        wrong.push(format!("it needs itself in the end: {}", circle.join(" needs ")));
    }
    wrong
}

/// A step of an outcome, the first being 1.
type Step<'a> = (&'a str, usize);

/// The way from `id` over what it needs back to `id`, if there is one. It is looked for step by step: an
/// outcome may stand on the first steps of one whose last step needs it.
fn circle(id: &str, data: &OutcomeData, all: &BTreeMap<&str, &OutcomeData>) -> Option<Vec<String>> {
    /// Whether `at` stands on itself: then `way` is how.
    fn walk<'a>(
        at: Step<'a>,
        of: &impl Fn(&str) -> Option<&'a OutcomeData>,
        way: &mut Vec<Step<'a>>,
        seen: &mut HashSet<Step<'a>>,
    ) -> bool {
        if let Some(from) = way.iter().position(|step| *step == at) {
            way.drain(..from);
            way.push(at);
            return true;
        }
        let Some(data) = of(at.0).filter(|_| seen.insert(at)) else { return false };
        way.push(at);
        let own = data.steps.get(at.1.saturating_sub(1)).map_or(&[][..], |step| &step.needs);
        let whole = if at.1 <= 1 { &data.needs[..] } else { &[] };
        let others = whole.iter().chain(own).map(|need| {
            let (id, steps) = needed(need);
            let last = of(id).map_or(1, |o| o.steps.len().max(1));
            (id, steps.map_or(last, |n| last.min(n as usize)))
        });
        let before = (at.1 > 1).then(|| (at.0, at.1 - 1));
        if before.into_iter().chain(others).any(|next| walk(next, of, way, seen)) {
            return true;
        }
        way.pop();
        false
    }
    let of = |other: &str| if other == id { Some(data) } else { all.get(other).copied() };
    let mut way = Vec::new();
    if !walk((id, data.steps.len().max(1)), &of, &mut way, &mut HashSet::new()) {
        return None;
    }
    let mut ids: Vec<String> = way.into_iter().map(|(id, _)| id.to_owned()).collect();
    ids.dedup();
    // One that needs itself is said already, and a circle of others is said of them.
    let at = ids.iter().position(|other| other == id).filter(|_| ids.len() > 2)?;
    if at > 0 {
        ids.pop();
        ids.rotate_left(at);
        ids.push(id.to_owned());
    }
    Some(ids)
}

/// How an outcome stands now, from its last run on main.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    Works,
    /// It worked before and does not now.
    Broke,
    ToDo,
    Stuck,
    Waits,
    /// It was not tried yet.
    Untested,
}

/// How `row` stands after `last`, its last run on main. One that only the owner can judge works once
/// they said yes, and waits for them until then.
#[must_use]
pub fn standing(row: &OutcomeRow, last: Option<&ProofRunRow>) -> Standing {
    if row.data.is_approval() {
        return if row.data.look.yes.is_some() { Standing::Works } else { Standing::Waits };
    }
    match (row.state, last.map(|l| l.run.result)) {
        (_, Some(ProofResult::Green)) => Standing::Works,
        (OutcomeState::Stuck, _) => Standing::Stuck,
        (OutcomeState::Waits, _) => Standing::Waits,
        (_, None) => Standing::Untested,
        _ if row.best >= row.steps() => Standing::Broke,
        _ => Standing::ToDo,
    }
}

/// Whether an outcome that stands so waits for something the owner can say now. One the owner is to
/// look at has a card of its own, and one that waits for their yes to the list is asked about with the
/// list.
#[must_use]
pub(crate) fn asks(row: &OutcomeRow, state: Standing) -> bool {
    state == Standing::Waits && !row.data.is_approval() && row.why != look::WAITS_FOR_YES
}

/// How far the outcomes are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Tally {
    pub works: usize,
    /// Those that are there and only wait for the owner's look.
    pub looks: usize,
    pub total: usize,
}

impl Tally {
    pub(crate) fn of(all: &[(OutcomeRow, Option<ProofRunRow>)]) -> Self {
        let works = all.iter().filter(|(row, last)| standing(row, last.as_ref()) == Standing::Works).count();
        Self { works, looks: all.iter().filter(|(row, _)| row.data.look.is_open()).count(), total: all.len() }
    }
}

impl fmt::Display for Tally {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { works, looks, total } = self;
        if works == total {
            return write!(f, "all {total} outcomes work");
        }
        write!(f, "{works} of {total} outcomes work")?;
        match looks {
            0 => Ok(()),
            1 => f.write_str(", 1 waits for your look"),
            _ => write!(f, ", {looks} wait for your look"),
        }
    }
}

/// Whether what `need` names works: an outcome, or as many of its steps as it says. One that is not
/// wanted any more holds nothing up.
pub(crate) fn is_there(need: &str, all: &[(OutcomeRow, Option<ProofRunRow>)]) -> bool {
    let (id, steps) = needed(need);
    all.iter().find(|(row, _)| row.id == id).is_none_or(|(row, last)| {
        let green = last.as_ref().map_or(0, |last| last.run.green);
        standing(row, last.as_ref()) == Standing::Works || steps.is_some_and(|steps| green >= steps)
    })
}

/// The project's outcomes that count, in order, with their last runs on main.
///
/// # Errors
/// The store failed.
pub(crate) async fn list(ctx: &RunCtx) -> Result<Vec<(OutcomeRow, Option<ProofRunRow>)>, StoreError> {
    list_of(&ctx.store, &ctx.settings.project).await
}

/// [`list`], for a project that may not run.
///
/// # Errors
/// The store failed.
pub(crate) async fn list_of(
    store: &Store,
    project: &str,
) -> Result<Vec<(OutcomeRow, Option<ProofRunRow>)>, StoreError> {
    let (mut rows, mut last) = try_join!(store.outcomes(project), store.last_proof_runs(project))?;
    rows.retain(|o| o.state != OutcomeState::Retired);
    Ok(rows
        .into_iter()
        .map(|o| {
            let run = last.remove(&o.id);
            (o, run)
        })
        .collect())
}

/// Whether the project is steered by outcomes, or will be once its brief is read. A store that
/// cannot be read says no: the caller's own reads fail next.
pub(crate) async fn steers(ctx: &RunCtx) -> bool {
    has_outcomes(&ctx.store, &ctx.settings.project).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "could not read the project's outcomes");
        false
    })
}

/// Whether `project` has an outcome that is not retired, or a brief they are made from.
///
/// # Errors
/// The store failed.
pub(crate) async fn has_outcomes(store: &Store, project: &str) -> Result<bool, StoreError> {
    let some = store.outcomes(project).await?.iter().any(|o| o.state != OutcomeState::Retired);
    Ok(some || crate::brief::of(store, project).await?.is_some())
}

/// Whether every outcome works on `main`, one and the same commit, and they are what the owner's
/// brief asks for: that is what the project is done by. One that only waits for the owner's look holds
/// nothing up. `None`: it has no outcomes.
///
/// # Errors
/// The store failed.
pub(crate) async fn all_work(ctx: &RunCtx, main: &str) -> Result<Option<Result<Tally, String>>, StoreError> {
    let all = list(ctx).await?;
    if all.is_empty() {
        return Ok(None);
    }
    if look::pending(&ctx.store, &ctx.settings.project).await? {
        return Ok(Some(Err("the list of outcomes, which does not follow the owner's brief yet".into())));
    }
    let open: Vec<&str> = all
        .iter()
        .filter(|(row, last)| {
            let here = last.as_ref().filter(|l| l.run.commit == main);
            standing(row, here) != Standing::Works && !row.data.look.is_open()
        })
        .map(|(row, _)| row.id.as_str())
        .collect();
    Ok(Some(if open.is_empty() { Ok(Tally::of(&all)) } else { Err(open.join(", ")) }))
}

/// Adds a task that the machine thought of itself. Returns whether it is there now.
pub(super) async fn add_task(ctx: &RunCtx, task: NewTask) -> Result<bool, StoreError> {
    Ok(added(ctx, task).await?.is_some())
}

/// Adds a task that the machine thought of itself. Returns its id, if it is there now.
async fn added(ctx: &RunCtx, task: NewTask) -> Result<Option<String>, StoreError> {
    let title = task.title.clone();
    match ctx.store.add_tasks(ctx.run_id, vec![task]).await? {
        Ok(ids) => {
            tracing::info!(task = ?ids, %title, "the machine added a task");
            let id = ids.first().cloned();
            for id in ids {
                ctx.emit(RunEvent::Task { id });
            }
            ctx.emit(RunEvent::Plan);
            Ok(id)
        }
        Err(problem) => {
            tracing::warn!(%title, %problem, "a task of the machine's own could not be added");
            Ok(None)
        }
    }
}

/// The project's recipe and its version.
pub(crate) async fn recipe(ctx: &RunCtx) -> Result<Option<(u32, Recipe)>, StoreError> {
    let Some((version, body)) = ctx.store.proof(&ctx.settings.project, None).await? else { return Ok(None) };
    serde_json::from_value(body).map(|r| Some((version, r))).map_err(|_| StoreError::Encode("the recipe"))
}

/// The recipe as it was in `version`.
pub(super) async fn recipe_at(ctx: &RunCtx, version: u32) -> Result<Option<Recipe>, StoreError> {
    let Some(body) = ctx.store.recipe_at(&ctx.settings.project, version).await? else { return Ok(None) };
    serde_json::from_value(body).map(Some).map_err(|_| StoreError::Encode("an earlier recipe"))
}

/// An outcome's proof and its version.
pub(crate) async fn proof(ctx: &RunCtx, outcome: &str) -> Result<Option<(u32, Proof)>, StoreError> {
    let Some((version, body)) = ctx.store.proof(&ctx.settings.project, Some(outcome)).await? else { return Ok(None) };
    let mut proof: Proof = serde_json::from_value(body).map_err(|_| StoreError::Encode("a proof"))?;
    if !proof.through.is_empty()
        && proof.installs(&machines(ctx))
        && let Some((_, recipe)) = recipe(ctx).await?
    {
        proof.goes_past(&recipe);
    }
    Ok(Some((version, proof)))
}

#[cfg(test)]
#[path = "prove/tests.rs"]
pub(crate) mod loop_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_store::{NewProofRun, OutcomeStep};

    fn service(name: &str) -> Service {
        Service { name: name.into(), start: "run".into(), ready: "true".into() }
    }

    fn good() -> Recipe {
        Recipe {
            build: "true".into(),
            build_secs: 10,
            start: vec![service("backend"), service("panel")],
            start_secs: 10,
            ..Recipe::default()
        }
    }

    #[test]
    fn a_recipe_that_could_not_run_is_refused_with_the_reason() {
        assert_eq!(good().check(), Ok(()));
        let twice = Recipe { stand_ins: vec![service("panel")], ..good() };
        let odd = Recipe { start: vec![service("a b; rm")], ..good() };
        let path = Recipe { files: [("../x".to_owned(), String::new())].into(), ..good() };
        let hidden = Recipe { env: [("PATH".to_owned(), String::new())].into(), ..good() };
        let endless = Recipe { build_secs: 0, ..good() };
        let from = |name: &str, start: &str| Service { start: start.into(), ..service(name) };
        let played = Recipe { start: vec![from("panel", "exec python3 \"$PROOF/pretend.py\"")], ..good() };
        let alone = Recipe { stand_ins: vec![from("pay", "exec python3 \"$PROOF\"/pay.py")], ..good() };
        let early = Recipe { build: "go build -o ${RUN}/tool ./cmd".into(), ..good() };
        let slow = Recipe { start_secs: MAX_START_SECS + 1, ..good() };
        let needs = |name: &str| Recipe { packages: vec!["jq".into(), name.into()], ..good() };
        for (bad, why) in [
            (early, "`build` uses `$RUN`"),
            (played, "`panel` runs `$PROOF/pretend.py`, which is no file of the recipe"),
            (alone, "`pay` runs `$PROOF/pay.py`, which is no file of the recipe"),
            (twice, "twice"),
            (odd, "small letters"),
            (path, "plain relative"),
            (hidden, "PATH"),
            (endless, "build_secs"),
            (slow, "start_secs"),
            (needs("jq=1.6"), "`jq=1.6`"),
            (needs("-o=x"), "`-o=x`"),
            (needs("a; rm"), "`a; rm`"),
        ] {
            let said = bad.check().unwrap_err();
            assert!(said.contains(why), "{said}");
        }
        let whole = Recipe {
            stand_ins: vec![from("pay", "exec python3 \"$PROOF/pay.py\" \"$PROOF/site\" ${PROOF}/robot.py")],
            files: ["pay.py", "site/index.html"].map(|name| (name.to_owned(), String::new())).into(),
            ..good()
        };
        assert_eq!(whole.check(), Ok(()));
        let own = Recipe { build: "make DIR=\"$PWD/out\" $RUNNER".into(), ..good() };
        assert_eq!(own.check(), Ok(()), "other names are the project's own");
    }

    #[test]
    fn a_proof_and_the_recipe_fit_into_one_command_together() {
        let files = |name: &str, n: usize| -> BTreeMap<String, String> { [(name.to_owned(), "x".repeat(n))].into() };
        let run = "python3 \"$PROOF/a.py\"".to_owned();
        let proof = Proof { run, files: files("a.py", 250 * 1024), secs: 60, ..Proof::default() };
        assert_eq!(proof.check(Some(&good())), Ok(()), "text packs well");
        let big = Recipe { files: files("b.py", 250 * 1024), ..good() };
        assert!(proof.check(Some(&big)).unwrap_err().contains("hold 512000 bytes"));
        // What cannot be packed is measured as it travels.
        let noise: String = (0..3000).map(|n| crate::run::repo::fingerprint(&n.to_string())).collect();
        let dense: BTreeMap<_, _> = (0..6).map(|n| (format!("{n}.txt"), format!("{n}{noise}"))).collect();
        assert!(Proof { files: dense, ..proof.clone() }.check(None).unwrap_err().contains("once they are packed"));
        assert!(Proof { run: " ".into(), ..proof.clone() }.check(None).unwrap_err().contains("`run` is empty"));
        let odd = Proof { through: vec!["mail".into()], ..proof.clone() };
        assert!(odd.check(Some(&good())).unwrap_err().contains("`mail`"));
        assert!(Proof { files: files(ROBOT, 1), ..proof }.check(None).unwrap_err().contains("the machine's own"));
    }

    #[test]
    fn a_recipe_without_programs_needs_no_time_to_start_them() {
        let tool = Recipe { start: Vec::new(), start_secs: 0, ..good() };
        assert_eq!((tool.check(), tool.ready_secs()), (Ok(()), START_SECS));
    }

    #[test]
    fn a_recipe_is_added_to_by_name_and_loses_a_program_or_all_of_them() {
        let pay = |start: &str| Service { start: start.into(), ..service("pay") };
        let more = Recipe {
            stand_ins: vec![pay("python3 \"$PROOF/pay.py\"")],
            files: [("pay.py".to_owned(), String::new())].into(),
            env: [("PAY_URL".to_owned(), "http://127.0.0.1:8910".to_owned())].into(),
            start_secs: 20,
            packages: vec!["python3-paramiko".into(), "jq".into()],
            ..Recipe::default()
        };
        let new = Recipe { packages: vec!["jq".into()], ..good() }.with(&more);
        assert_eq!(new.packages, ["jq", "python3-paramiko"]);
        assert_eq!(new.check(), Ok(()));
        assert_eq!((new.build.as_str(), new.build_secs, new.start_secs, new.start.len()), ("true", 10, 20, 2));
        let again = new.with(&Recipe { stand_ins: vec![pay("other")], ..Recipe::default() });
        assert_eq!((again.stand_ins.len(), again.stand_ins[0].start.as_str()), (1, "other"));
        assert_eq!(again.with(&Recipe::default()), again, "nothing said, nothing changed");

        assert!(new.without("pay").stand_ins.is_empty());
        assert_eq!(new.without("backend").start, [service("panel")]);
        let pretend = Pretend { start: "python3 p.py".into(), ready: "true".into(), ..Pretend::default() };
        let forgets = Fault { name: "forgets".into(), step: 2, says: "it forgets".into() };
        let small = new.pretending(&pretend, Some(&forgets));
        assert_eq!((small.go_on_to, new.pretending(&pretend, None).go_on_to), (2, 0));
        assert_eq!((small.start.len(), small.start[0].name.as_str()), (1, PRETEND));
        assert_eq!((small.start[0].start.as_str(), small.stand_ins.len()), ("export FAULT='forgets'\npython3 p.py", 1));
        assert_eq!(small.env, new.env, "the proof is not told");
        assert_eq!(small.played, ["backend", "panel"], "what it plays can be switched off");
    }

    #[test]
    fn how_an_outcome_stands_is_read_from_its_last_run() {
        let step = OutcomeStep { says: "it opens".into(), ..OutcomeStep::default() };
        let data = OutcomeData {
            says: "it works".into(),
            kind: "journey".into(),
            steps: vec![step.clone(), step],
            ..OutcomeData::default()
        };
        assert_eq!(check_words(&data), Ok(()));
        let mut row = OutcomeRow {
            project: "p".into(),
            id: "A".into(),
            rank: 1,
            state: OutcomeState::Active,
            why: String::new(),
            data,
            best: 0,
            approach: 1,
            mark_at: 0,
            updated_at: 0,
        };
        let ran = |result, green| ProofRunRow {
            id: 1,
            at: 1,
            run: NewProofRun {
                project: "p".into(),
                outcome: "A".into(),
                proof: 1,
                recipe: 1,
                commit: "c".into(),
                worker: "w".into(),
                task: None,
                result,
                green,
                detail: String::new(),
                log: String::new(),
                began: 1,
                ms: 1,
            },
        };
        assert_eq!(standing(&row, None), Standing::Untested);
        assert_eq!(standing(&row, Some(&ran(ProofResult::NotStarted, 0))), Standing::ToDo);
        assert_eq!(standing(&row, Some(&ran(ProofResult::Green, 2))), Standing::Works);
        row.best = 2;
        assert_eq!(standing(&row, Some(&ran(ProofResult::Wrong, 1))), Standing::Broke);
        row.state = OutcomeState::Stuck;
        assert_eq!(standing(&row, Some(&ran(ProofResult::Wrong, 1))), Standing::Stuck);
        assert_eq!(standing(&row, Some(&ran(ProofResult::Green, 2))), Standing::Works, "it works after all");
    }

    #[test]
    fn an_outcome_may_need_only_the_first_steps_of_another() {
        assert_eq!([needed("A2"), needed("A2:3")], [("A2", None), ("A2", Some(3))]);
        for odd in ["A2:0", "A2:x", "A2:"] {
            assert_eq!(needed(odd), (odd, None), "that is no outcome's id either");
        }
    }

    /// An outcome that needs `needs`, with a step for each of `steps`, which is what that one needs.
    fn needing(needs: &[&str], steps: &[&[&str]]) -> OutcomeData {
        let list = |needs: &[&str]| -> Vec<String> { needs.iter().map(|n| (*n).to_owned()).collect() };
        let step = |needs: &&[&str]| OutcomeStep { says: "it opens".into(), needs: list(needs), ..Default::default() };
        OutcomeData {
            says: "it works".into(),
            kind: "journey".into(),
            needs: list(needs),
            steps: steps.iter().map(step).collect(),
            ..OutcomeData::default()
        }
    }

    #[test]
    fn no_outcome_stands_on_itself() {
        let (a, b) = (needing(&[], &[&[], &["B:1"]]), needing(&["A:1"], &[&[], &[]]));
        let c = needing(&["A:1", "B:3"], &[&[]]);
        let mut all = BTreeMap::from([("A", &a), ("B", &b), ("C", &c)]);
        for (id, data) in &all {
            assert_eq!(unfit(id, data, &all), Vec::<String>::new(), "A's second step stands on B, and B on A's first");
        }
        let back = needing(&["C:1"], &[&[], &[]]);
        all.insert("A", &back);
        assert_eq!(unfit("C", &c, &all), ["it needs itself in the end: C needs A needs C"]);
        let late = needing(&[], &[&[], &["B"]]);
        all.insert("A", &late);
        let whole = needing(&["A"], &[&[]]);
        assert_eq!(unfit("B", &whole, &all), ["it needs itself in the end: B needs A needs B"]);
        for odd in [needing(&["A:x"], &[&[]]), needing(&[], &[&["A:x"]])] {
            assert_eq!(unfit("C", &odd, &all), ["it needs `A:x`, which is no other outcome of the project"]);
        }
        let own = needing(&[], &[&[], &["C:1"]]);
        assert_eq!(unfit("C", &own, &all), ["it needs `C:1`, which is no other outcome of the project"]);
    }

    #[test]
    fn ids_are_short_and_plain() {
        assert!(valid_id("A1") && valid_id("sign-up_2"));
        assert!(!valid_id("") && !valid_id("a b") && !valid_id("a/b") && !valid_id(&"x".repeat(25)));
    }
}
