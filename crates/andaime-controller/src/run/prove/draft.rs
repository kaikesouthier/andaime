//! A proof while it is written: files in a folder of the writer's checkout.
//!
//! The folder never gets to main. The machine reads it from the commit of the writer's branch,
//! so what is tried, what is approved and what is kept are the same.

use super::beside::second_way;
use super::exam::{GOOD, MAIN};
use super::{Fault, Pretend, Proof, ROBOT, ROBOT_TEXT, Recipe};
use crate::run::repo;
use andaime_store::OutcomeRow;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

/// The folder the drafts are in, one below it for each outcome.
const FOLDER: &str = "outcome-test";
/// The most a draft may hold, in bytes.
pub(super) const MAX_BYTES: usize = 2 * 1024 * 1024;
/// The most faults one proof is tried on: each is a run of its own.
pub(super) const MAX_FAULTS: usize = 16;
/// The files of each part, by the folder they are in.
pub(super) const TEST: &str = "test/";
pub(super) const STAND_INS: &str = "stand-ins/";
const PRETEND: &str = "pretend/";
/// What the machine lays there to read.
pub(super) const GIVEN: &str = "given/";
/// The stand-ins as they were laid there, by name with a fingerprint.
const LAID: &str = "given/laid.json";

/// The folder of the draft for `outcome`.
pub(super) fn folder(outcome: &str) -> String {
    format!("{FOLDER}/{outcome}")
}

/// `test.json`: everything about the proof but its files.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct About {
    run: String,
    secs: u32,
    /// For each step what its builders must know: pages, words, addresses.
    names: Vec<Vec<String>>,
    not_here: Vec<String>,
    through: Vec<String>,
    env: BTreeMap<String, String>,
    pretend: PretendAbout,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PretendAbout {
    env: BTreeMap<String, String>,
    start: String,
    ready: String,
    faults: Vec<Fault>,
}

/// A proof as its writer has it now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Draft {
    pub proof: Proof,
    /// What it adds to the recipe or changes in it.
    pub more: Recipe,
    pub names: Vec<Vec<String>>,
    pub not_here: Vec<String>,
    /// Whether it installs the product on a machine it makes, which needs nothing in the checkout.
    pub installs: bool,
}

/// `command` as it runs. A writer calls a file by the folder it wrote it in, `$PROOF/test/a.py`, but
/// they all lie together: it is `$PROOF/a.py`. `names`: those of all files.
fn as_it_runs(command: &mut String, names: &HashSet<String>) {
    for name in names {
        for folder in [TEST, STAND_INS, PRETEND].iter().filter(|folder| !names.contains(&format!("{folder}{name}"))) {
            for proof in ["$PROOF/", "${PROOF}/", "$PROOF\"/", "${PROOF}\"/"] {
                let written = format!("{proof}{folder}{name}");
                if command.contains(&written) {
                    *command = command.replace(&written, &format!("{proof}{name}"));
                }
            }
        }
    }
}

/// Whether the file at `path` may lie in a draft's folder without being a part of it.
fn beside(path: &str) -> bool {
    path.starts_with(GIVEN)
        || matches!(path, "test.json" | "recipe.json" | ".gitignore")
        || path.contains("__pycache__/")
        || [".pyc", ".md", ".log"].iter().any(|end| path.ends_with(end))
}

fn read_json<T: for<'a> Deserialize<'a>>(name: &str, bytes: &[u8]) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("`{name}` cannot be read: {e}"))
}

impl Draft {
    /// The draft in `files`, by their path below its folder.
    ///
    /// # Errors
    /// Everything that keeps it from being read.
    pub(super) fn read(files: &BTreeMap<String, Vec<u8>>) -> Result<Self, Vec<String>> {
        let mut wrong = Vec::new();
        let mut about = match files.get("test.json") {
            Some(bytes) => read_json::<About>("test.json", bytes).unwrap_or_else(|why| {
                wrong.push(why);
                About::default()
            }),
            None => return Err(vec!["there is no `test.json` yet".to_owned()]),
        };
        let mut more = match files.get("recipe.json").map(|bytes| read_json::<Recipe>("recipe.json", bytes)) {
            None => Recipe::default(),
            Some(Ok(recipe)) => recipe,
            Some(Err(why)) => {
                wrong.push(why);
                Recipe::default()
            }
        };
        let mut parts: [(&str, BTreeMap<String, String>); 3] =
            [(TEST, BTreeMap::new()), (STAND_INS, BTreeMap::new()), (PRETEND, BTreeMap::new())];
        let mut taken = HashSet::new();
        for (path, bytes) in files {
            let of = |(folder, _): &&mut (&str, _)| path.starts_with(*folder);
            let Some((folder, part)) = parts.iter_mut().find(of) else {
                if !beside(path) {
                    wrong.push(format!(
                        "`{path}` would not be there when the test runs: put it into `{TEST}`, `{STAND_INS}` or \
                         `{PRETEND}`, or delete it"
                    ));
                }
                continue;
            };
            let name = path.strip_prefix(*folder).unwrap_or(path);
            if name.contains("__pycache__/") || name.ends_with(".pyc") {
                continue;
            }
            // All of them end up in one folder.
            if !taken.insert(name.to_owned()) {
                wrong.push(format!("two files are called `{name}`: every file needs a name of its own"));
            }
            match String::from_utf8(bytes.clone()) {
                Ok(text) => drop(part.insert(name.to_owned(), text)),
                Err(_) => wrong.push(format!("`{path}` is no text")),
            }
        }
        if !wrong.is_empty() {
            return Err(wrong);
        }
        let pretend = &mut about.pretend;
        let own = [&mut about.run, &mut pretend.start, &mut pretend.ready, &mut more.build];
        let services = more.stand_ins.iter_mut().chain(&mut more.start).flat_map(|s| [&mut s.start, &mut s.ready]);
        for command in own.into_iter().chain(services).chain(pretend.env.values_mut()).chain(more.env.values_mut()) {
            as_it_runs(command, &taken);
        }
        for value in about.env.values_mut() {
            as_it_runs(value, &taken);
        }
        let [(_, test), (_, stand_ins), (_, pretend)] = parts;
        more.files.extend(stand_ins);
        let PretendAbout { env, start, ready, faults } = about.pretend;
        Ok(Self {
            proof: Proof {
                run: about.run,
                files: test,
                secs: about.secs,
                env: about.env,
                through: about.through,
                pretend: Some(Pretend { files: pretend, env, start, ready, faults }),
            },
            more,
            names: about.names,
            not_here: about.not_here,
            installs: false,
        })
    }

    /// The recipe this draft makes of `now`, if it can be tried for `row`. `fixed`: what the plan
    /// decided and nobody built yet, so the draft may only add to that. `starts`: how the product is built and
    /// started was found wrong, so the draft may say all of it anew.
    ///
    /// # Errors
    /// Everything that is missing or wrong about it.
    pub(super) fn check(
        &self,
        row: &OutcomeRow,
        now: Option<&Recipe>,
        (fixed, starts): (Option<&Recipe>, bool),
    ) -> Result<Recipe, Vec<String>> {
        let mut wrong = fixed.map(|fixed| second_way(fixed, &self.more)).unwrap_or_default();
        let recipe = now.cloned().unwrap_or_default().with(&self.more);
        // Every program of the product is started for every test, so the build of only some of them
        // looks as if the product itself were broken.
        // One that cannot work is no reason to keep it.
        let built = now.filter(|now| now.check_build().is_ok()).map_or("", |now| now.build.trim());
        let wanted = self.more.build.trim();
        if !starts && !built.is_empty() && !wanted.is_empty() && !wanted.contains(built) {
            wrong.push(format!(
                "`build` in your `recipe.json` takes the place of the whole product's build, and all of its programs are \
                 started: leave `build` out, or keep `{built}` in it and add to that"
            ));
        }
        if let Some(idle) = self.more.start.iter().find(|s| only_waits(&s.start)) {
            wrong.push(format!(
                "`start` of `{}` starts nothing: a command, a library or a file that is made has a `build` and no program \
                 that stays. Leave `start` and `through` empty, and let `env` say where the finished thing is",
                idle.name
            ));
        }
        if let Err(why) = recipe.check() {
            wrong.push(format!("the recipe with your changes cannot be used: {why}"));
        }
        if let Err(why) = self.proof.check(Some(&recipe)) {
            wrong.push(format!("the test cannot be used: {why}"));
        }
        let pretends = self.proof.pretend.as_ref().map(|p| (PRETEND, &p.files));
        for (folder, files) in [(TEST, &self.proof.files)].into_iter().chain(pretends) {
            for name in files.keys().filter(|name| recipe.files.contains_key(*name)) {
                wrong.push(format!(
                    "`{folder}{name}` has the name of a file that all tests share, and yours gets the shared one: delete \
                     it. What a stand-in has to do otherwise goes into `{STAND_INS}{name}`, and a file of your own needs \
                     a name of its own"
                ));
            }
        }
        let steps = row.data.steps.len();
        if self.names.len() != steps {
            wrong.push(format!(
                "`names` holds {} lists; the outcome has {steps} steps, and each needs one",
                self.names.len()
            ));
        }
        if self.names.iter().any(|n| n.len() > 40 || n.iter().any(|t| t.chars().count() > 300)) {
            wrong.push("`names`: at most 40 for a step, each of at most 300 characters".into());
        }
        // A product that is only run, such as a command-line tool, has nothing to switch off.
        let nothing = self.installs || (recipe.start.is_empty() && recipe.stand_ins.is_empty());
        if self.proof.through.is_empty() && !nothing {
            wrong.push(
                "`through` is empty: name the programs and stand-ins without which this outcome cannot work".into(),
            );
        }
        let Some(pretend) = &self.proof.pretend else { return Err(wrong) };
        if pretend.start.trim().is_empty() || pretend.ready.trim().is_empty() {
            wrong.push("`pretend` needs `start` and `ready`".into());
        }
        if let Some(unknown) = pretend.env.keys().find(|name| !recipe.env.contains_key(*name)) {
            wrong.push(format!("`pretend` changes the setting `{unknown}`, which the recipe does not have"));
        }
        if recipe.stand_ins.iter().any(|s| s.name == super::PRETEND) {
            wrong.push(format!("no stand-in may be called `{}`", super::PRETEND));
        }
        let faults = &pretend.faults;
        if faults.len() > MAX_FAULTS {
            wrong.push(format!(
                "{} faults; at most {MAX_FAULTS}: keep those that matter most to a customer",
                faults.len()
            ));
        }
        let mut names = HashSet::from([GOOD, MAIN]);
        for f in faults {
            let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
            if f.name.is_empty() || f.name.len() > 40 || !f.name.chars().all(plain) || !names.insert(&f.name) {
                wrong.push(format!(
                    "the fault `{}`: every name is used once and made of small letters, digits and `-`",
                    f.name
                ));
            }
            if f.says.trim().is_empty() {
                wrong.push(format!("the fault `{}`: `says` is empty", f.name));
            }
        }
        for step in 1..=row.steps() {
            if !faults.iter().any(|f| f.step == step) {
                wrong
                    .push(format!("step {step} has no fault: nothing shows that the test notices when it is not true"));
            }
        }
        if let Some(f) = faults.iter().find(|f| !(1..=row.steps()).contains(&f.step)) {
            wrong.push(format!("the fault `{}` is about step {}, which the outcome does not have", f.name, f.step));
        }
        if wrong.is_empty() { Ok(recipe) } else { Err(wrong) }
    }
}

/// `recipe` as JSON without the text of its files, which lie beside it.
fn without_files(recipe: &Recipe) -> Value {
    let mut body = serde_json::to_value(recipe).unwrap_or_default();
    if let Some(fields) = body.as_object_mut() {
        fields.remove("files");
    }
    body
}

fn pretty(value: &Value) -> String {
    format!("{value:#}\n")
}

/// The files of a proof as a draft holds them, below `at`, without those that `recipe` has.
fn as_files(files: &mut BTreeMap<String, String>, at: &str, recipe: &Recipe, (row, proof): (&OutcomeRow, &Proof)) {
    let pretend = proof.pretend.clone().unwrap_or_default();
    let about = json!({
        "run": proof.run,
        "secs": proof.secs,
        "names": row.data.steps.iter().map(|s| &s.names).collect::<Vec<_>>(),
        "not_here": row.data.not_here,
        "through": proof.through,
        "env": proof.env,
        "pretend": {"env": pretend.env, "start": pretend.start, "ready": pretend.ready, "faults": pretend.faults},
    });
    files.insert(format!("{at}test.json"), pretty(&about));
    for (part, texts) in [(TEST, &proof.files), (PRETEND, &pretend.files)] {
        files.extend(recipe.beside(texts).map(|(name, text)| (format!("{at}{part}{name}"), text.clone())));
    }
}

/// The test of a small library, whole, for whoever writes one for a product that nobody starts.
const EXAMPLE: [(&str, &str); 5] = [
    ("recipe.json", include_str!("example/recipe.json")),
    ("test.json", include_str!("example/test.json")),
    ("test/roman_test.py", include_str!("example/test/roman_test.py")),
    ("pretend/library.sh", include_str!("example/pretend/library.sh")),
    ("pretend/pretend_roman.py", include_str!("example/pretend/pretend_roman.py")),
];

/// Whether the product may be one that nobody starts: a library, a command or a file that is made.
pub(super) fn only_run(recipe: Option<&Recipe>) -> bool {
    recipe.is_none_or(|recipe| recipe.start.is_empty())
}

/// What a writer finds in its folder: the robot, the recipe as it is, the proofs of `others` to
/// learn from, and the proof it is to mend if there is one.
pub(super) fn given(
    recipe: Option<&Recipe>,
    others: &[(OutcomeRow, Proof)],
    mend: Option<(&OutcomeRow, &Proof)>,
) -> BTreeMap<String, String> {
    let mut files = BTreeMap::from([(format!("{GIVEN}{ROBOT}"), ROBOT_TEXT.to_owned())]);
    if only_run(recipe) {
        files.extend(EXAMPLE.map(|(name, text)| (format!("{GIVEN}example/{name}"), text.to_owned())));
    }
    if let Some(recipe) = recipe {
        files.insert(format!("{GIVEN}recipe.json"), pretty(&without_files(recipe)));
        files.extend(recipe.files.iter().map(|(name, text)| (format!("{GIVEN}{STAND_INS}{name}"), text.clone())));
        let laid: BTreeMap<&String, String> =
            recipe.files.iter().map(|(name, text)| (name, repo::fingerprint(text))).collect();
        files.insert(LAID.to_owned(), pretty(&json!(laid)));
    }
    let none = Recipe::default();
    let recipe = recipe.unwrap_or(&none);
    for (row, proof) in others {
        as_files(&mut files, &format!("{GIVEN}{}/", row.id), recipe, (row, proof));
    }
    if let Some(mend) = mend {
        as_files(&mut files, "", recipe, mend);
    }
    files
}

/// The test that `row` has, as its writer's own files hold it beside the `recipe` that is there.
pub(super) fn of_proof(recipe: Option<&Recipe>, test: (&OutcomeRow, &Proof)) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    as_files(&mut files, "", recipe.unwrap_or(&Recipe::default()), test);
    files
}

/// What lies around a test for its reviewer: the robot and the recipe as it is with that test, without the stand-ins
/// that are the test's `own`, for those lie in their place.
///
/// Seen live: the recipe and the stand-ins of before lay there beside the writer's. Reviewers read those and asked up to
/// five times for what the writer had mended long ago, in more than fifteen tests in a week.
pub(super) fn around(recipe: &Recipe, own: &Recipe) -> BTreeMap<String, String> {
    let mut files = given(Some(recipe), &[], None);
    files.remove(LAID);
    for name in own.files.keys() {
        files.remove(&format!("{GIVEN}{STAND_INS}{name}"));
    }
    files
}

/// What a writer changed in the stand-ins of the recipe where they lie for it to read.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct TakenOver {
    /// Those that are its own now.
    pub names: Vec<String>,
    /// Those it has its own of anyway: what it changed counts for nothing.
    pub idle: Vec<String>,
    /// What is laid into its folder for it.
    pub files: BTreeMap<String, String>,
}

/// Makes the writer's own what it changed in the stand-ins that lie in its folder to be read. `files`: that
/// folder, of which only what lies outside `given/` counts.
///
/// Seen live: three writers in a row mended a stand-in right there, the auditor told each that it was as broken as
/// ever, and the outcome was given up.
pub(super) fn takes_over(files: &mut BTreeMap<String, Vec<u8>>, recipe: Option<&Recipe>) -> TakenOver {
    let mut over = TakenOver::default();
    let laid = files.get(LAID).and_then(|bytes| serde_json::from_slice::<BTreeMap<String, String>>(bytes).ok());
    let Some(mut laid) = laid else { return over };
    let mut taken = Vec::new();
    for (name, print) in &laid {
        let Some(bytes) = files.get(&format!("{GIVEN}{STAND_INS}{name}")) else { continue };
        let Ok(text) = std::str::from_utf8(bytes) else { continue };
        if repo::fingerprint(text) == *print {
            continue;
        }
        if files.contains_key(&format!("{STAND_INS}{name}")) {
            over.idle.push(name.clone());
        } else {
            taken.push((name.clone(), text.to_owned()));
        }
    }
    for (name, text) in taken {
        // What it was goes back to where it lay, or it would count as changed for ever.
        if let Some(was) = recipe.and_then(|recipe| recipe.files.get(&name)) {
            laid.insert(name.clone(), repo::fingerprint(was));
            over.files.insert(format!("{GIVEN}{STAND_INS}{name}"), was.clone());
            over.files.insert(LAID.to_owned(), pretty(&json!(laid)));
        }
        files.insert(format!("{STAND_INS}{name}"), text.clone().into_bytes());
        over.files.insert(format!("{STAND_INS}{name}"), text);
        over.names.push(name);
    }
    over
}

/// Whether the command `start` does nothing but stay.
fn only_waits(start: &str) -> bool {
    const FRAME: [&str; 12] =
        ["exec", "sh", "bash", "c", "while", "true", "do", "done", "f", "dev", "null", "infinity"];
    let mut words = start.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty());
    let waits = ["sleep", "tail", "cat"].iter().any(|w| start.split_whitespace().any(|word| word.ends_with(w)));
    let counts = |w: &str| w.chars().all(|c| c.is_ascii_digit());
    waits && words.all(|w| FRAME.contains(&w) || ["sleep", "tail", "cat"].contains(&w) || counts(w))
}

#[cfg(test)]
#[path = "draft_tests.rs"]
mod tests;
