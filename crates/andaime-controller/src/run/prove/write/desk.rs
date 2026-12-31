//! What a writer finds: the outcome, the test there was, and what stands beside it.

use super::try_test::{Tried, tried};
use super::why;
use crate::run::RunCtx;
use crate::run::prove::doubt::{Doubt, says_it_is_right};
use crate::run::prove::{Proof, Recipe, Standing, beside, draft, needed, ready, script, standing, wave};
use andaime_store::{OutcomeRow, ProofResult, StoreError, TaskState};
use std::collections::BTreeMap;
use std::time::Duration;

/// So many times a finished test is fitted to what others kept in the same minutes.
pub(super) const FITS: u32 = 4;
/// What an exam may take beyond the times its recipe and proof give, for the checkout and waiting.
pub(super) const AROUND: Duration = Duration::from_secs(900);

/// How far an outcome came on main.
#[derive(Clone, Copy)]
pub(super) struct Came {
    /// So many steps worked.
    pub(super) green: u32,
    /// So long it took, in milliseconds.
    pub(super) ms: i64,
}

/// An outcome, the recipe and its version, the proof it has, and the other outcomes with theirs.
pub(super) struct Desk {
    pub(super) row: OutcomeRow,
    pub(super) recipe: Option<(u32, Recipe)>,
    /// The recipe of the plan, where nothing works by it yet: a new test only adds to it.
    pub(super) fixed: Option<Recipe>,
    pub(super) proof: Option<Proof>,
    /// What the proof it has said the last time it ran, where it is to be mended.
    pub(super) said: String,
    /// Why it was found wrong beside the product. Empty: it failed by itself.
    pub(super) wrong: Vec<String>,
    /// That is about how the product is built and started.
    pub(super) starts: bool,
    /// The step that is to be written anew instead of mended.
    pub(super) anew: Option<u32>,
    pub(super) others: Vec<(OutcomeRow, Proof)>,
    /// Those of them that work today.
    work: Vec<String>,
    /// How far each came the last time its test ran, where any step worked.
    pub(super) green: BTreeMap<String, Came>,
    /// What an earlier task left since the proof was kept, or where there is none.
    pub(super) begun: Option<Begun>,
}

/// A draft that noticed every wrong product and still was not kept, or the test of an outcome that says
/// something else since.
pub(super) struct Begun {
    /// Whose it is: a task, in most cases.
    pub(super) task: String,
    files: BTreeMap<String, String>,
    pub(super) why: String,
    /// What the auditor asked for so far.
    pub(super) asked: Vec<String>,
}

impl Begun {
    /// The last one of `row`, if any. Where it has the test `kept`, that is a later one that was to take its place.
    ///
    /// Seen live: one test was mended to the end five times in three days, and each time it was given back over
    /// something else. Every mender began with the old one, for nobody told them of the others.
    async fn of(
        ctx: &RunCtx,
        row: &OutcomeRow,
        (kept, recipe): (Option<&Proof>, Option<&Recipe>),
    ) -> Result<Option<Self>, StoreError> {
        let since = match kept {
            Some(_) => ctx.store.proof_kept_at(&row.project, &row.id).await?.unwrap_or(i64::MAX),
            None => 0,
        };
        let mut tasks = ctx.store.outcome_tasks(ctx.run_id, &row.id).await?;
        tasks.retain(|t| t.writes_test().is_some() && !t.state.is_open() && t.state != TaskState::Merged);
        tasks.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        let dropped = ctx.store.dropped_proof(&row.project, &row.id).await?;
        for task in tasks {
            if since > task.updated_at || dropped.as_ref().is_some_and(|(at, _)| *at > task.updated_at) {
                break;
            }
            let Tried { files, asked, changed, warned, .. } = tried(ctx, &task.id).await?;
            let why = why(&task);
            let other = changed.unwrap_or_else(|| is_changed(row, (kept, recipe), &files));
            if !files.is_empty() && other && !(warned && says_it_is_right(&why)) {
                return Ok(Some(Self { why, task: task.id, files, asked }));
            }
        }
        let Some((_, body)) = dropped else { return Ok(None) };
        let proof: Proof = serde_json::from_value(body).map_err(|_| StoreError::Encode("a proof"))?;
        Ok(Some(Self {
            task: "an earlier writer".to_owned(),
            files: draft::given(None, &[], Some((row, &proof))),
            why: "The outcome says something else since then. Compare every step above with what the test does."
                .to_owned(),
            asked: Vec::new(),
        }))
    }
}

/// Whether a writer's `files` say something else than the test that `row` has.
fn is_changed(
    row: &OutcomeRow,
    (kept, recipe): (Option<&Proof>, Option<&Recipe>),
    files: &BTreeMap<String, String>,
) -> bool {
    kept.is_none_or(|proof| draft::of_proof(recipe, (row, proof)) != *files)
}

impl Desk {
    pub(super) async fn of(ctx: &RunCtx, outcome: &str) -> Result<Option<Self>, StoreError> {
        let (mut found, mut others, mut work, mut green) = (None, Vec::new(), Vec::new(), BTreeMap::new());
        let doubt = Doubt::of(ctx, outcome).await?;
        for (row, last) in crate::run::prove::list(ctx).await? {
            let proof = crate::run::prove::proof(ctx, &row.id).await?;
            if row.id == outcome {
                let wrong = proof.as_ref().is_some_and(|(version, _)| doubt.holds(*version));
                let said = last.filter(|l| wrong || l.run.result == ProofResult::Broken).map(|l| l.run.detail);
                let wrong = if wrong { doubt.wrong.clone() } else { Vec::new() };
                found = Some((row, proof.map(|(_, proof)| proof), said.unwrap_or_default(), wrong));
            } else if let Some((version, proof)) = proof {
                if standing(&row, last.as_ref()) == Standing::Works {
                    work.push(row.id.clone());
                }
                if let Some(last) = last.filter(|l| l.run.proof == version && l.run.green > 0) {
                    green.insert(row.id.clone(), Came { green: last.run.green, ms: last.run.ms });
                }
                others.push((row, proof));
            }
        }
        let Some((row, proof, said, wrong)) = found else { return Ok(None) };
        // What does a part of the same comes first: that is what it has to do again.
        let kin = beside::kin(&row, &others);
        others.sort_by_key(|(o, _)| {
            (!kin.contains(&o.id), !row.data.all_needs().any(|need| needed(need).0 == o.id), o.rank)
        });
        let recipe = crate::run::prove::recipe(ctx).await?;
        let begun = Begun::of(ctx, &row, (proof.as_ref(), recipe.as_ref().map(|(_, recipe)| recipe))).await?;
        let anew = doubt.anew().filter(|_| !wrong.is_empty());
        let starts = doubt.starts && !wrong.is_empty();
        let fixed = if proof.is_none() && work.is_empty() { wave::says_start(ctx).await? } else { None };
        Ok(Some(Self { row, recipe, fixed, proof, said, wrong, starts, anew, others, work, green, begun }))
    }

    /// Whether a writer's `files` say something else than the test there is.
    pub(super) fn is_changed(&self, files: &BTreeMap<String, String>) -> bool {
        is_changed(&self.row, (self.proof.as_ref(), self.recipe()), files)
    }

    pub(super) fn recipe(&self) -> Option<&Recipe> {
        self.recipe.as_ref().map(|(_, recipe)| recipe)
    }

    /// The version of the recipe; 0 where there is none.
    pub(super) fn version(&self) -> u32 {
        self.recipe.as_ref().map_or(0, |(version, _)| *version)
    }

    /// Whether `call` began an exam of `task` before the controller started again. Then the recipe is as it was for
    /// that: the exam goes on, and is fitted to what others changed since when it is over.
    pub(super) async fn goes_on(&mut self, ctx: &RunCtx, task: &str, call: &str) -> Result<bool, StoreError> {
        let Some(begun) = tried(ctx, task).await?.begun.filter(|begun| begun.call == call) else { return Ok(false) };
        if begun.recipe != self.version()
            && let Some(recipe) = crate::run::prove::recipe_at(ctx, begun.recipe).await?
        {
            self.recipe = Some((begun.recipe, recipe));
        }
        Ok(true)
    }

    /// The tests that were perhaps written beside this one. One that is mended was there before them, and they
    /// agree with it.
    pub(super) fn beside(&self) -> &[(OutcomeRow, Proof)] {
        if self.proof.is_some() { &[] } else { &self.others }
    }

    /// What is laid into the writer's folder, with as many of the other proofs as one command
    /// can carry, and the outcomes they are of.
    pub(super) fn given(&self) -> (BTreeMap<String, String>, Vec<String>) {
        let mend = self.proof.as_ref().map(|proof| (&self.row, proof));
        let size = |files: &BTreeMap<String, String>| files.values().map(|t| script::pack(t).len()).sum::<usize>();
        let mut n = self.others.len();
        loop {
            let shown = self.others.get(..n).unwrap_or_default();
            let mut files = draft::given(self.recipe(), shown, mend);
            files.extend(ready::files(&self.row, draft::GIVEN));
            files.extend(self.begun.iter().flat_map(|begun| begun.files.clone()));
            if n == 0 || size(&files) <= crate::run::prove::MAX_PACKED_BYTES {
                return (files, shown.iter().map(|(row, _)| row.id.clone()).collect());
            }
            n -= 1;
        }
    }
}

/// The tests of other outcomes that work today, what `outcome` needs first, as many as one command
/// can carry beside its own.
pub(in crate::run::prove) async fn tests_that_work(
    ctx: &RunCtx,
    outcome: &str,
) -> Result<Vec<(OutcomeRow, Proof)>, StoreError> {
    let Some(mut desk) = Desk::of(ctx, outcome).await? else { return Ok(Vec::new()) };
    desk.others.retain(|(row, _)| desk.work.contains(&row.id));
    let shown = desk.given().1.len();
    desk.others.truncate(shown);
    Ok(desk.others)
}
