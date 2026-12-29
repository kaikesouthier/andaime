//! The tests that were found wrong and are not mended yet.

use super::Doubt;
use super::record::Back;
use crate::run::RunCtx;
use crate::run::prove::next::Case;
use crate::run::prove::round::Prover;
use crate::run::prove::{Standing, proof, standing};
use andaime_store::{OutcomeRow, ProofResult, ProofRunRow, StoreError, TaskRow, TaskState};
use std::collections::{BTreeMap, HashSet};

/// The tasks for `outcome` that an agent began.
async fn begun(ctx: &RunCtx, outcome: &str) -> Result<HashSet<String>, StoreError> {
    let agents = ctx.store.outcome_agents(ctx.run_id, outcome).await?;
    Ok(agents.into_iter().map(|(task, _)| task).collect())
}

/// The outcome whose test was found wrong and is mended by the open task `task`, if nobody began it yet.
///
/// Seen live: the overseer retired two such mends as duplicates of a repair of the product. The product was right,
/// so its builders looked for a fault that was not there.
pub(in crate::run) async fn waiting_mend(ctx: &RunCtx, task: &TaskRow) -> Result<Option<String>, StoreError> {
    let Some(outcome) = task.writes_test() else { return Ok(None) };
    let doubt = Doubt::of(ctx, outcome).await?;
    let wrong = proof(ctx, outcome).await?.is_some_and(|(version, _)| doubt.holds(version));
    Ok((wrong && !begun(ctx, outcome).await?.contains(&task.id)).then(|| outcome.to_owned()))
}

/// Whether the test that `outcome` is tried with now was found wrong.
pub(in crate::run) async fn is_wrong(ctx: &RunCtx, outcome: &str) -> Result<bool, StoreError> {
    let Some((version, _)) = proof(ctx, outcome).await? else { return Ok(false) };
    Ok(Doubt::of(ctx, outcome).await?.holds(version))
}

/// The owner said what holds for `outcome`: what a look found without those words counts no more, and a mend that
/// follows from it ends.
///
/// Seen live: a test looked for the certificate on a page, and a look found that no step says so. The owner said that
/// the page shows it, and the test was mended all the same.
pub(in crate::run) async fn owner_decided(ctx: &RunCtx, outcome: &str) -> Result<(), StoreError> {
    let doubt = Doubt::of(ctx, outcome).await?;
    if doubt.wrong.is_empty() && doubt.cause.is_none() && doubt.back.is_none() {
        return Ok(());
    }
    Doubt { wrong: Vec::new(), starts: false, times: 0, cause: None, back: None, ..doubt }.keep(ctx, outcome).await
}

/// What is to be known of the outcomes in `all` that do not work because their test is wrong, by outcome.
pub(in crate::run) async fn wrong_tests(
    ctx: &RunCtx,
    all: &[(OutcomeRow, Option<ProofRunRow>)],
) -> Result<BTreeMap<String, String>, StoreError> {
    let mut wrong = BTreeMap::new();
    for (row, last) in all {
        let Some(last) = last.as_ref().filter(|_| standing(row, last.as_ref()) != Standing::Works) else { continue };
        let doubt = Doubt::of(ctx, &row.id).await?;
        if !doubt.is_of_the_test_alone(last.run.proof) {
            continue;
        }
        let tasks = ctx.store.outcome_tasks(ctx.run_id, &row.id).await?;
        let mend = tasks.iter().find(|t| t.writes_test().is_some() && t.state.is_open());
        let who = mend.map_or_else(|| "that is mended next".to_owned(), |t| format!("{} mends it", t.id));
        let note = format!("its test is wrong there, not the product: {who}, and the product needs no repair for it");
        wrong.insert(row.id.clone(), note);
    }
    Ok(wrong)
}

impl Prover {
    /// The outcomes whose test was found wrong and is not mended yet. A writer who left a test as it
    /// was has looked too: then it counts, but if the writer does not say that it is right, somebody looks at it once
    /// more before anybody builds. One whose task was taken away before it began has not. `recipe`: its version. One
    /// that somebody mended is tried before it is mended again.
    ///
    /// Seen live: a writer named the line that was wrong and gave the task back, for it had been told that it may not
    /// write there. The test counted, and a builder opened a customer's admin pages to everybody to please it.
    pub(in crate::run::prove) async fn doubted(
        &self,
        cases: &[Case],
        recipe: u32,
    ) -> Result<HashSet<String>, StoreError> {
        let mut doubted = HashSet::new();
        for case in cases {
            let id = &case.row.id;
            let doubt = Doubt::of(&self.ctx, id).await?;
            if !doubt.holds(case.version) || standing(&case.row, case.last.as_ref()) == Standing::Works {
                continue;
            }
            let last = case.last.as_ref().map(|last| &last.run);
            if doubt.starts && last.is_some_and(|run| run.recipe != recipe) {
                continue;
            }
            let tasks = self.ctx.store.outcome_tasks(self.ctx.run_id, id).await?;
            let starts_now = doubt.starts && last.is_some_and(|run| run.result != ProofResult::NotStarted);
            let begun = begun(&self.ctx, id).await?;
            let had =
                |t: &TaskRow| t.state == TaskState::Merged || t.data.last_failure.is_some() || begun.contains(&t.id);
            let looked =
                |t: &TaskRow| t.writes_test().is_some() && !t.state.is_open() && t.updated_at > doubt.at && had(t);
            let left = tasks.iter().rfind(|t| looked(t));
            if starts_now || left.is_some() {
                let back = left.filter(|_| !starts_now).and_then(|task| Back::of(task, &doubt.wrong));
                Doubt { wrong: Vec::new(), starts: false, back, ..doubt }.keep(&self.ctx, id).await?;
            } else {
                doubted.insert(id.clone());
            }
        }
        Ok(doubted)
    }
}
