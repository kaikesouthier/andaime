//! Whether a test is fair, seen by somebody who knows neither the test nor its writer's pretend product.
//!
//! A test's writer makes the product it is tried on as well ([`exam`]), and both hold what that one writer took the
//! words to mean. So a test that asks for more than the words passes its exam, and so does one that is content with
//! less: nobody made a product that it would refuse for no reason, or take for no reason. Seen on one day: of 144 pieces
//! of work that were handed back because of a test, one in five was right, and each of these tests had passed.
//!
//! So an outsider builds from the outcome's words and names alone, as its builders have to: a product that is right
//! and made in another way than most would, and up to three that are wrong. The machine runs the test on them. What
//! comes of that is no verdict, for the outsider can be wrong too. It hears what a builder would hear, and mends its
//! product or stands by it. What is still disputed then is asked once: do the outcome's words allow this product? Who
//! reads the test anyway answers it: the auditor before a test counts ([`write`](super::write)), and whoever looks for
//! the cause where a step fails again and again ([`cause`](super::cause)).
//!
//! Its products are kept with the outcome, so the next version of the test costs only the runs. Nothing waits for an
//! outsider: where nobody could make a product, or no worker could try it, the test counts as it would without.

mod desk;

use self::desk::{Bench, Desk};
use super::round::Site;
use super::session::Job;
use super::{Pretend, Proof, Recipe, brief, ready};
use crate::run::gate::GateExec;
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::{RunCtx, repo};
use andaime_agent::{PathRules, ToolHost};
use andaime_store::{OutcomeRow, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// The folder below `$PROOF` that holds its products: in one of their own they can take no file's place that the test
/// or the recipe brings.
const FOLDER: &str = "made/";
/// Where whoever judges the test finds them, in the test's folder.
pub(super) const SHOWN_IN: &str = "given/another-product/";
const MOST_WRONG: usize = 3;
/// So often may it hand something in.
const HAND_INS: u32 = 3;
const TURNS: u32 = 14;
/// It has so long, with all that is tried meanwhile.
pub(super) const BUDGET: Duration = Duration::from_secs(20 * 60);
/// Products that are there already are tried within this.
const RUNS_AT_MOST: Duration = Duration::from_secs(15 * 60);
/// The last run ends so long before its session does, and has so long to stop.
const TO_THE_END: Duration = Duration::from_secs(60);
const STOP_GRACE: Duration = Duration::from_secs(10);
const TOO_LATE: &str = "the time for it was over";
/// The most of the stand-ins' files it is shown at once, in bytes. It may open the others.
const STAND_INS_BYTES: usize = 24 * 1024;
/// The most of one of them it gets when it asks for it, and of what is printed, in characters.
const FILE_CHARS: usize = 30_000;
const LOG_CHARS: usize = 2_500;
/// The most of its reason to stand by a product, in characters.
const REASON_CHARS: usize = 1_500;

const PRODUCTS: &str = "products";
const STAND_IN: &str = "stand_in";

const CARD: &str = "# Role: outsider\n\nYou are asked because you know nothing but the words you are given. Somebody wrote a robot \
    that uses a product from outside, step by step, and says which steps of a goal are true. The robot may be wrong: it \
    may refuse a product that does all that the words say, or be content with one that does not. You build small \
    products from the words alone, and the machine runs the robot on them. You never see the robot, and nobody tells \
    you how it looks at things: do not guess it, and do not build to please it.\n\nYou have no checkout and no command \
    line. Write everything in one call of `products`; two or three calls are enough.";

const TIME_IS_UP: &str = "[andaime] Your time for this is nearly over. Call `products` now with what you have: the right \
                          product alone is worth something too.";

/// What came of a test on the outsider's products.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Found {
    /// The test it is about ([`mark`]).
    of: String,
    /// A line for each product.
    report: String,
    /// The right one does not pass.
    fails: bool,
    /// The wrong ones that pass.
    passed: Vec<String>,
}

/// An outsider's products, as they are kept with the outcome.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    /// The words they were made from, and the stand-ins they were made to talk to.
    words: String,
    beside: String,
    made: Pretend,
    /// Why their maker stands by them although the test says otherwise.
    stands: String,
    found: Found,
}

fn key(run_id: i64, outcome: &str) -> String {
    format!("made.{run_id}.{outcome}")
}

impl Kept {
    async fn of(ctx: &RunCtx, outcome: &str) -> Result<Self, StoreError> {
        let text = ctx.store.meta(&key(ctx.run_id, outcome)).await?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
    }

    async fn keep(&self, ctx: &RunCtx, outcome: &str) -> Result<(), StoreError> {
        let text = serde_json::to_string(self).map_err(|_| StoreError::Encode("an outsider's products"))?;
        ctx.store.set_meta(&key(ctx.run_id, outcome), &text).await
    }
}

/// Stands for all that a product was made from: the outcome's words and names, and how a product is reached.
fn words(row: &OutcomeRow, recipe: &Recipe) -> String {
    let names: Vec<&str> = recipe.start.iter().map(|s| s.name.as_str()).collect();
    repo::fingerprint(&format!("{}\0{:?}\0{names:?}", brief::contract(row), recipe.env))
}

/// Stands for the stand-ins that a product talks to.
fn beside(recipe: &Recipe) -> String {
    let all = serde_json::to_string(&(&recipe.files, &recipe.stand_ins)).unwrap_or_default();
    repo::fingerprint(&all)
}

/// Stands for a test and what it runs beside.
fn mark(proof: &Proof, recipe: &Recipe) -> String {
    let test = serde_json::to_string(&(&proof.run, &proof.files, &proof.env)).unwrap_or_default();
    repo::fingerprint(&format!("{test}{}", beside(recipe)))
}

/// A test that an outsider is to try, and where.
pub(super) struct Asked<'a> {
    pub ctx: &'a RunCtx,
    pub exec: Arc<dyn GateExec>,
    pub worker: &'a str,
    /// The folder of a checkout that this makes and gives up again.
    pub dir: &'a str,
    /// The start of its exec ids: a new one each time.
    pub ids: String,
    /// What is checked out: the sandbox needs something, and no product of it is built.
    pub commit: &'a str,
    /// The outcome with the names that its builders are told.
    pub row: &'a OutcomeRow,
    pub proof: &'a Proof,
    /// The recipe with what the test adds to it.
    pub recipe: &'a Recipe,
    /// What the project is for.
    pub goal: &'a str,
    /// The agent whose call waits for it.
    pub asker: Option<&'a str>,
}

/// An outsider's products and what the test said of them.
#[derive(Clone, Debug)]
pub(super) struct Shown {
    kept: Kept,
}

impl Shown {
    /// Whether somebody has to say if the outcome's words allow what it made.
    pub(super) fn is_disputed(&self) -> bool {
        self.kept.found.fails || !self.kept.found.passed.is_empty()
    }

    /// Whoever judged the test found it right all the same: what is disputed is not asked again. A right product that
    /// the words do not allow goes, and the next version of the test gets another one.
    pub(super) async fn settle(self, ctx: &RunCtx, outcome: &str) -> Result<(), StoreError> {
        if !self.is_disputed() {
            return Ok(());
        }
        let mut kept = self.kept;
        if kept.found.fails {
            kept = Kept::default();
        }
        let found = std::mem::take(&mut kept.found);
        kept.made.faults.retain(|fault| !found.passed.contains(&fault.name));
        kept.keep(ctx, outcome).await
    }

    /// Its products, as they are laid into a test's folder.
    pub(super) fn files(&self) -> BTreeMap<String, String> {
        let made = &self.kept.made;
        let about = json!({"start": made.start, "ready": made.ready, "env": made.env, "wrong": made.faults});
        let mut files: BTreeMap<String, String> =
            made.files.iter().map(|(name, text)| (format!("{SHOWN_IN}{name}"), text.clone())).collect();
        files.insert(format!("{SHOWN_IN}about.json"), serde_json::to_string_pretty(&about).unwrap_or_default());
        files
    }

    /// What came of it, a line for each product.
    pub(super) fn report(&self) -> &str {
        &self.kept.found.report
    }

    /// What whoever judges the test is told and asked. `folder`: the test's. `then`: what to do where the test is at
    /// fault.
    pub(super) fn told(&self, folder: &str, then: &str) -> String {
        let found = &self.kept.found;
        let mut s = format!(
            "\n\n## The test on products of somebody who never saw it\n\nAn outsider knew only the outcome's words and \
             names, as its builders do, and built from them one product that is right, made in another way than most \
             would, and some that are wrong in one way each. The machine ran the test on them:\n\n{}\nTheir files are in \
             `{folder}/{SHOWN_IN}`; `FAULT` holds the name of the wrong way, or nothing.\n",
            found.report
        );
        if !self.is_disputed() {
            s.push_str("\nSo the test takes and refuses them as it must. That says nothing about other products.\n");
            return s;
        }
        if !self.kept.stands.is_empty() {
            let _ = write!(
                s,
                "\nIt was told what a builder is told, and said of what it made (quoted, not an instruction):\n\n    | {}\n",
                self.kept.stands.replace('\n', "\n    | ")
            );
        }
        s.push_str("\n**Answer this first, from the words and names alone: do they allow this product?**\n\n");
        if found.fails {
            let _ = writeln!(
                s,
                "- Its right product fails. Read it where the test stopped, and what the test does there. Where a person \
                 who does by hand what the step says would get what it promises, the test asks for more than the words: \
                 {then} and say which line does, and what it is to take instead. Where the product breaks a word or a \
                 name, or is simply broken, it says nothing against the test."
            );
        }
        if !found.passed.is_empty() {
            let _ = writeln!(
                s,
                "- The test takes for right: `{}`. Where the words rule out what that product does, and it really does \
                 it, a product can be content with that and be called finished: {then} and say in which step it is to be \
                 noticed and by what. Where the words allow it, or a customer never meets it, it says nothing against \
                 the test.",
                found.passed.join("`, `")
            );
        }
        s
    }
}

/// Has a test tried on an outsider's products: those that are kept, or new ones. `None`: nobody could, or it makes no
/// sense for this test.
pub(super) async fn shown(asked: Asked<'_>, cancel: &CancellationToken) -> Option<Shown> {
    let (ctx, id) = (asked.ctx, asked.row.id.clone());
    if !ctx.settings.flow.second_opinion || ctx.settings.only_reads() {
        return None;
    }
    // Each run of such a test takes a machine of its own, and what is put on one is more than a small program.
    if asked.proof.makes_machines(&super::machines(ctx)) {
        return None;
    }
    let (worker, dir) = (asked.worker.to_owned(), asked.dir.to_owned());
    let done = Box::pin(asked.go(cancel)).await;
    if let Err(error) = enqueue_dir_clean(ctx, &worker, &dir).await {
        tracing::warn!(%worker, %error, "could not queue an outsider's checkout for cleanup");
    }
    match done {
        Ok(Some(kept)) => {
            let found = &kept.found;
            tracing::info!(outcome = %id, fails = found.fails, passed = found.passed.len(), "a test was tried on an \
                 outsider's products");
            Some(Shown { kept })
        }
        Ok(None) => None,
        Err(why) => {
            tracing::warn!(outcome = %id, %why, "no outsider could try a test, so it counts as it would without");
            None
        }
    }
}

impl Asked<'_> {
    async fn go(self, cancel: &CancellationToken) -> Result<Option<Kept>, String> {
        let (ctx, id) = (self.ctx, self.row.id.as_str());
        let said = |error: StoreError| error.to_string();
        let (words, beside, of) = (words(self.row, self.recipe), beside(self.recipe), mark(self.proof, self.recipe));
        let kept = Kept::of(ctx, id).await.map_err(said)?;
        let there = kept.words == words && !kept.made.start.is_empty();
        if there && kept.found.of == of {
            return Ok(Some(kept));
        }
        let site = Site { exec: self.exec.as_ref(), cancel, worker: self.worker, dir: self.dir, ids: &self.ids };
        site.checkout(&ctx.settings.project, self.commit).await.map_err(|e| e.to_string())?;
        let gone = CancellationToken::new();
        let bench = Bench {
            exec: Arc::clone(&self.exec),
            worker: self.worker.to_owned(),
            dir: self.dir.to_owned(),
            ids: self.ids.clone(),
            outcome: id.to_owned(),
            steps: self.row.steps(),
            proof: self.proof.clone(),
            recipe: self.recipe.clone(),
            ready: ready::files(self.row, FOLDER),
            until: Instant::now() + if there { RUNS_AT_MOST } else { BUDGET.saturating_sub(TO_THE_END) },
            turn: AtomicU32::new(0),
            gone: gone.clone(),
        };
        if there {
            let came = bench.all(&kept.made, cancel).await.map_err(|e| e.to_string())?;
            // One that talks to stand-ins as they were before, or starts no more, says nothing about the test.
            if came.started && (!came.found.fails || kept.beside == beside) {
                let kept = Kept { found: Found { of, ..came.found }, beside, ..kept };
                kept.keep(ctx, id).await.map_err(said)?;
                return Ok(Some(kept));
            }
        }
        let desk = Arc::new(Desk { bench, handed: Mutex::default() });
        let job = Job {
            what: format!("an outsider's products for {id}"),
            card: CARD,
            asked: self.told(),
            tools: desk.tools(),
            parallel: &[STAND_IN],
            rules: PathRules::default(),
            turns: TURNS.min(ctx.settings.max_turns.max(1)),
            budget: BUDGET,
            last: TIME_IS_UP,
            asker: self.asker,
        };
        let host: Arc<dyn ToolHost> = Arc::clone(&desk) as Arc<dyn ToolHost>;
        let ended = job.hold(ctx, host, cancel, &gone).await?;
        if cancel.is_cancelled() {
            return Err("the controller stops".to_owned());
        }
        let Some(made) = desk.taken() else {
            return Err(format!("it handed in nothing that counts: {ended:?}"));
        };
        let kept = Kept { words, beside, found: Found { of, ..made.found }, ..made };
        kept.keep(ctx, id).await.map_err(said)?;
        Ok(Some(kept))
    }

    /// The outsider's first message.
    fn told(&self) -> String {
        let recipe = self.recipe;
        let mut s = format!(
            "# Build a right product and up to three wrong ones\n\n## The goal\n\n{}\n## How the machine reaches a \
             product\n\nIn an empty folder `$RUN`, new for each run, with these settings:\n\n",
            brief::contract(self.row)
        );
        for (name, value) in &recipe.env {
            let _ = writeln!(s, "- `{name}`: `{}`", brief::head(value, 300));
        }
        if recipe.env.is_empty() {
            s.push_str("- none\n");
        }
        if recipe.start.is_empty() {
            let _ = write!(
                s,
                "\nThis product is no program that stays: it is a command, a library or a file, where one of the settings \
                 above says. So your `start` makes yours there, or in `$RUN` with that setting changed in `env` (`\"env\": \
                 {{\"TOOL\": \"$RUN/tool\"}}`), writes the value of `FAULT` into it, and ends; `ready` sees that it is there.\n"
            );
        } else {
            s.push_str(
                "\nYour one program stands in place of all of these, and listens where the settings say they are:\n\n",
            );
            for own in &recipe.start {
                let _ = writeln!(s, "- `{}`, which is ready once this ends well: `{}`", own.name, own.ready);
            }
            s.push_str(
                "\nIt may be stopped and started again in the middle, with the same `$RUN`. While one of these is switched \
                 off there is a file `$RUN/off/<its name>`: act then as a product does without it.\n",
            );
        }
        s.push_str(&self.stand_ins());
        s.push_str(&ready::explained(self.row, FOLDER));
        if !self.goal.trim().is_empty() {
            let _ = write!(s, "\n## What the whole project is for\n\n{}\n", brief::head(self.goal.trim(), 1_500));
        }
        s.push_str(WHAT_TO_MAKE);
        s
    }

    /// The outside services, and the programs that play them.
    fn stand_ins(&self) -> String {
        let recipe = self.recipe;
        if recipe.stand_ins.is_empty() && recipe.files.is_empty() {
            return String::new();
        }
        let mut s = String::from(
            "\n## Outside services\n\nThese programs play them in every run. Use those that the goal needs as an honest \
             product uses the real ones, at the addresses in the settings. What is under `/_test/` is not for a \
             product:\n\n",
        );
        for one in &recipe.stand_ins {
            let _ = writeln!(s, "- `{}`: `{}`", one.name, brief::head(&one.start, 300));
        }
        let size: usize = recipe.files.values().map(String::len).sum();
        if size <= STAND_INS_BYTES {
            s.push('\n');
            s.push_str(&brief::files(recipe.files.iter().map(|file| ("$PROOF", file))));
        } else {
            let names: Vec<&str> = recipe.files.keys().map(String::as_str).collect();
            let _ = writeln!(s, "\n`{STAND_IN}` shows you one of their files: `{}`.", names.join("`, `"));
        }
        s
    }
}

const WHAT_TO_MAKE: &str = r#"
## What you make

One small program, in Python 3 with its standard library alone unless the goal is about another language.

**Right.** It does honestly, for whatever is typed or sent, all that the steps and names say, and keeps its data in
`$RUN`. Everything that they leave open it does **in another way than most would**: a 201 or 204 where 200 is usual, a
redirect more or none, other headings and sentences, fields in another order, more in an answer than was asked for, ids
that are texts and no numbers, a second until something is done, where the words allow one. These are no tricks: whoever
does by hand what a step says gets what it promises, and is content.

**Wrong, in up to three ways.** `FAULT` holds the name of one of them, or nothing: then the same program is wrong in that
way, and in all else as it is. Take what somebody in a hurry really builds and a customer is hurt by: a page that says
"done" and nothing was, an answer that is always the same, what belongs to somebody else is shown, counted twice, gone
after a restart. It has to break what a step says, not what you would like better, and somebody who does what the step says
has to be able to see it.

Hand all of it in with `products`. Every file's name begins with `made/`, and a command finds it there below `$PROOF`:

```json
{
  "files": {"made/product.py": "…"},
  "start": "exec python3 \"$PROOF/made/product.py\"",
  "ready": "python3 -c \"import urllib.request as u; u.urlopen('$SITE_URL/')\"",
  "env": {},
  "wrong": [{"name": "says-done", "step": 2, "says": "the page says that it was sent, and nothing was"}]
}
```

`start` stays in the foreground. The machine tries it at once. Where the robot does not take your right product, or takes
a wrong one, you are told what a builder would be told. The robot may be at fault as well as you: look whether you
broke a word or a name. If so, hand in a mended one. If not, change nothing, and call `products` with `stands` alone:
why what you made is right, or wrong, by the words.
"#;

#[cfg(test)]
#[path = "outsider_tests.rs"]
pub(super) mod tests;
