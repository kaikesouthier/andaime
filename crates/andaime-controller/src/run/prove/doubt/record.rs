//! What is remembered of the last look at an outcome's test.

use crate::run::RunCtx;
use crate::run::prove::cause::Cause;
use andaime_store::{StoreError, TaskRow, now_ms};
use serde::{Deserialize, Serialize};

/// So many times is the test of one step mended. Found wrong once more, it is written anew.
pub(in crate::run::prove) const MENDS: u32 = 2;
/// So many builders are heard in a day who say that the test of one outcome is wrong.
const HEARD: usize = 3;
pub(super) const DAY_MS: i64 = 24 * 3_600_000;

/// What the last look at an outcome's test found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::run::prove) struct Doubt {
    /// The test's version, and the pieces of work that had ended.
    pub(super) proof: u32,
    pub(super) ended: usize,
    /// The steps that worked on main.
    pub(super) green: u32,
    pub(super) at: i64,
    /// Why the test is wrong. Empty: it counts.
    pub wrong: Vec<String>,
    /// How often it was found wrong with so many steps working.
    pub(super) times: u32,
    /// How often it was mended with so many steps working.
    pub(super) mended: u32,
    /// It is how the product is built and started that is wrong, not what the test does then.
    pub starts: bool,
    /// Why the step fails, where somebody looked for that alone and found it.
    pub(super) cause: Option<Cause>,
    /// Who was heard: the commit a builder spoke of, or the task if that is on main or was to mend the test, with the
    /// test's version, and when.
    pub(super) heard: Vec<(String, u32, i64)>,
    /// The builders who said it while they were at work and were answered: their task, and when.
    pub(super) answered: Vec<(String, i64)>,
    /// The mend of it that was given back, until somebody has looked at the test once more.
    pub(super) back: Option<Back>,
}

/// The mend of a test that was given back, with the test as it was.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Back {
    pub task: String,
    /// What its writer says, and what had been found wrong.
    pub says: String,
}

/// Whether a writer says in its reason that there is nothing to mend. It is told to begin with the first of these.
pub(in crate::run::prove) fn says_it_is_right(reason: &str) -> bool {
    let reason = reason.to_lowercase();
    ["test is right", "recipe is right", "test is correct"].iter().any(|words| reason.contains(words))
}

impl Back {
    /// What the writer says who gave `task` back, which was to mend what was `found`. One who finds the test right has
    /// looked at it: then it counts.
    pub(super) fn of(task: &TaskRow, found: &[String]) -> Option<Self> {
        let back = task.data.last_failure.as_ref().filter(|failure| failure.cause == "blocked")?;
        if says_it_is_right(&back.reason) {
            return None;
        }
        let says = format!("{}\n\nIt was to mend this:\n\n{}", back.reason.trim(), found.join("\n"));
        Some(Self { task: task.id.clone(), says })
    }
}

/// What one look at a test was about.
#[derive(Clone, Copy, Debug)]
pub(in crate::run::prove) struct About {
    /// The test's version.
    pub proof: u32,
    /// The pieces of work that had ended.
    pub ended: usize,
    /// The steps that worked, and whether the product started at all.
    pub green: u32,
    pub started: bool,
}

fn key(run_id: i64, outcome: &str) -> String {
    format!("doubt.{run_id}.{outcome}")
}

impl Doubt {
    pub(in crate::run::prove) async fn of(ctx: &RunCtx, outcome: &str) -> Result<Self, StoreError> {
        let text = ctx.store.meta(&key(ctx.run_id, outcome)).await?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
    }

    pub(in crate::run::prove) async fn keep(&self, ctx: &RunCtx, outcome: &str) -> Result<(), StoreError> {
        let text = serde_json::to_string(self).map_err(|_| StoreError::Encode("what was found about a test"))?;
        ctx.store.set_meta(&key(ctx.run_id, outcome), &text).await
    }

    /// Whether the test's version `proof` is the one that was found wrong.
    pub(in crate::run::prove) fn holds(&self, proof: u32) -> bool {
        self.proof == proof && !self.wrong.is_empty()
    }

    /// Whether that is so, and not for how the product is started: then a mend of it helps no other outcome.
    pub(in crate::run::prove) fn is_of_the_test_alone(&self, proof: u32) -> bool {
        self.holds(proof) && !self.starts
    }

    /// Why the product fails with the test's version `proof`, if somebody found that out after the last of the
    /// `ended` pieces of work.
    pub(in crate::run::prove) fn found_out(&self, proof: u32, ended: usize) -> Option<&Cause> {
        self.cause.as_ref().filter(|cause| cause.is_for_builders() && (self.proof, self.ended) == (proof, ended))
    }

    /// The step whose test is to be written anew instead of mended, from 1.
    pub(in crate::run::prove) fn anew(&self) -> Option<u32> {
        (self.mended >= MENDS && !self.wrong.is_empty()).then_some(self.green + 1)
    }

    /// How often the builder of `task` was answered.
    pub(in crate::run::prove) fn answers(&self, task: &str) -> usize {
        self.answered.iter().filter(|(t, _)| t == task).count()
    }

    /// The same after the builder of `task` was answered.
    pub(in crate::run::prove) fn with_answer(mut self, task: &str) -> Self {
        self.answered.retain(|(_, at)| now_ms().saturating_sub(*at) < DAY_MS);
        self.answered.push((task.to_owned(), now_ms()));
        self
    }

    /// What is known after a look at `about` that found the test `wrong` for these reasons, or right.
    pub(in crate::run::prove) fn after(self, about: About, wrong: Vec<String>) -> Self {
        let same_step = self.at > 0 && self.green == about.green;
        // Another version than the one that was found wrong is what a writer made of it.
        let mended = match (same_step, self.wrong.is_empty()) {
            (false, _) => 0,
            (true, true) => self.mended,
            (true, false) if self.anew().is_some() => 0,
            (true, false) => self.mended + 1,
        };
        Self {
            proof: about.proof,
            ended: about.ended,
            green: about.green,
            at: now_ms(),
            starts: !about.started && !wrong.is_empty(),
            wrong,
            mended,
            cause: None,
            back: None,
            ..self
        }
    }

    /// The news of a test that was found wrong at its step.
    pub(in crate::run::prove) fn news(&self, id: &str) -> String {
        if self.starts {
            return format!("{id}: the product cannot start the way the recipe says. That is mended");
        }
        let then = if self.anew().is_some() { "It is written anew" } else { "It is mended" };
        format!("{id}: its test is wrong at step {}, not the product. {then}", self.green + 1)
    }

    /// Whether a builder is heard at `now` who says that the test's version `proof` is wrong on `commit`, or for
    /// the task of that name: once for the two, and not all day.
    pub(super) fn hears(&self, commit: &str, proof: u32, now: i64) -> bool {
        let today = self.heard.iter().filter(|(_, _, at)| now.saturating_sub(*at) < DAY_MS);
        today.count() < HEARD && !self.heard.iter().any(|(c, p, _)| c == commit && *p == proof)
    }

    /// The mend of the test's version `proof` that was given back, if its writer is to be heard at `now`.
    pub(super) fn given_back(&self, proof: u32, now: i64) -> Option<&Back> {
        self.back.as_ref().filter(|back| self.proof == proof && self.hears(&back.task, proof, now))
    }

    /// Who was heard, with one more at `now`.
    pub(super) fn with_heard(&self, on: &str, proof: u32, now: i64) -> Vec<(String, u32, i64)> {
        let mut heard = self.heard.clone();
        heard.retain(|(_, _, at)| now.saturating_sub(*at) < DAY_MS);
        heard.push((on.to_owned(), proof, now));
        heard
    }
}
