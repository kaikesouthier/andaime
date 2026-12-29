//! One gate batch's runner: chains the independently checked member attempts into the combined
//! merge tree, runs the project's checks and done-test once on that tree, and marks the batch
//! `ready`. Never moves main or writes terminal gate/task books: the committer does.
//!
//! A batch is how what passed on an older main lands (see [`super::scheduler`]): it is built on
//! main as it is now, whatever main its members were checked on, and has one member or more.
//!
//! Tree binding (audit P0-08): member checks, task done-tests and audits are not rerun here; they
//! stay bound to each attempt's own merge commit/tree (`gate_batch_entry.attempt_merged_sha` /
//! `attempt_tree_sha`). The batch's configured checks and the project's done-test run on the
//! combined tree (`head_sha`/`tree_sha`, recorded in `gate_batch.checks`, `sample`, `main_test`
//! and `binding`). When one fails, main alone is checked first: a red main is nobody's fault here,
//! and neither is a test that fails with everybody's work (see [`super::chance`]): the batch ends,
//! its members stay ready, and the next one is checked in a moment.
//! Otherwise the batch fails, and the scheduler finds the member at fault with smaller batches.
//!
//! Beside the checks, what already works on main for a customer is tried on the combined tree
//! ([`crate::run::prove::kept`]). A batch that breaks it fails as with a check.
//!
//! Main may move on while a batch is checked, for others are checked beside it. Its checks go on: the
//! committer sees that it cannot land as it is, and the scheduler carries it over to the new main,
//! where only the short checks run.
//!
//! A member that git cannot merge leaves the batch, another one may take its place, and the rest go on
//! (see [`super::left_out`]).
//!
//! Durable step branch (audit P0-09): before every `repo merge` call the step branch is stored
//! with `gate_batch_begin_step`; recovery reuses the stored branch and exec ids, adopts a branch
//! the worker already pushed when it verifies against the expected parents, and advances only
//! through the guarded `gate_batch_record_step`.

#![allow(clippy::result_large_err)]

mod again;
mod blame;
mod chain;
mod checkout;
mod checks;
mod outcome;
mod project_test;
mod site;

pub use outcome::BatchOutcome;

use super::GateExec;
use super::job::Job;
use super::metrics::GateMetrics;
use super::parts::Before;
use crate::run::prove::kept::{self, Trial};
use crate::run::{RunCtx, RunEvent};
use andaime_store::{BatchState, GateBatchEntryRow, GateBatchRow, GateCheck};
use checks::Progress;
use outcome::{infra, invalid};
use site::{Batch, Combined, Site};
use std::sync::Arc;

/// Runs one batch to its boundary (`ready`, `failed`, `conflict`, `stale`, ...). Never writes
/// terminal gate/task state and never moves main. `before`: what its members passed of the long checks
/// together already. The short ones run always.
pub async fn run_batch(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    metrics: &Arc<GateMetrics>,
    batch: GateBatchRow,
    entries: Vec<GateBatchEntryRow>,
    before: Before,
) -> BatchOutcome {
    let run = async {
        let batch = Batch::begin(ctx, exec, metrics, batch.id, entries, before).await?;
        let (site, trial) = merged(batch).await?;
        let progress = Box::pin(checked(&site)).await?;
        if let Some(reason) = trial.verdict().await {
            return Err(BatchOutcome::Failed { step: None, reason, cause: kept::BROKE });
        }
        ready(site, progress).await
    };
    run.await.unwrap_or_else(|ended| ended)
}

/// Has every member merged, proves that the worker has the result, and begins to try there what works for a
/// customer.
async fn merged(mut batch: Batch<'_>) -> Result<(Site<'_>, Trial), BatchOutcome> {
    batch.chain().await?;
    let commit = batch.row.head_sha.clone().filter(|commit| !commit.is_empty());
    let commit = commit.ok_or_else(|| invalid("the batch has no merged head"))?;
    let tree = batch.row.tree_sha.clone().filter(|tree| !tree.is_empty());
    let tree = tree.ok_or_else(|| invalid("the batch has no merged tree"))?;
    let on = Combined { commit, tree };
    batch.may_ask().await?;
    batch.prove_checkout(&on).await?;
    let trial = Trial::begin(batch.ctx, batch.exec, &batch.row, &batch.entries, batch.before == Before::All);
    let env = batch.environment().await?;
    Ok((Site { batch, on, env }, trial))
}

/// Runs the checks on the combined tree, and the project's done-test once.
async fn checked(site: &Site<'_>) -> Result<Progress, BatchOutcome> {
    let batch = &site.batch;
    let checks: Vec<GateCheck> =
        batch.ctx.settings.checks.iter().map(|check| Job::check(check, site.env.cache_on).queued()).collect();
    begin_checks(batch, &checks).await?;
    let mut progress = Progress { checks, sample: None, main_test: None, answered: false, timings: batch.timings };
    site.run_checks(&mut progress).await?;
    // A check of the same command answers it, and fails the batch as the done-test itself would
    // when its test counts say it did not really pass.
    if let Some(test) = progress.main_test.as_ref().filter(|test| !test.passed) {
        let reason = format!("The project's done-test failed on main merged with {}: {}", batch.whose(), test.detail);
        return Err(BatchOutcome::Failed { step: None, reason, cause: "done_test" });
    }
    progress.sample = progress.main_test.as_ref().and_then(|test| test.tests);
    let answered = progress.main_test.is_some() || progress.answered;
    let asks = !answered && !matches!(batch.before, Before::All | Before::Checks);
    if let Some(cmd) = batch.project_test().filter(|_| asks) {
        site.project_test(cmd, &mut progress).await?;
    }
    Ok(progress)
}

/// Stores that the checks begin, all of them queued. After a restart they begin anew.
async fn begin_checks(batch: &Batch<'_>, checks: &[GateCheck]) -> Result<(), BatchOutcome> {
    let (store, id) = (&batch.ctx.store, batch.row.id);
    let (begun, state) = if batch.row.state == BatchState::Constructing {
        (store.gate_batch_begin_checks(id, checks).await, "constructing")
    } else {
        (store.gate_batch_checks(id, checks).await, "checking")
    };
    if begun.map_err(infra)? { Ok(()) } else { Err(invalid(format!("the batch is no longer {state}"))) }
}

/// Marks the batch as ready to land, if main did not go another way meanwhile.
async fn ready(site: Site<'_>, done: Progress) -> Result<BatchOutcome, BatchOutcome> {
    let Site { batch, on, .. } = site;
    batch.goes_on().await?;
    let Progress { checks, sample, main_test, timings, .. } = done;
    let (store, id, tree_sha) = (&batch.ctx.store, batch.row.id, on.tree);
    let ready = store.gate_batch_ready(id, &checks, &tree_sha, sample, main_test.as_ref(), &timings).await;
    if !ready.map_err(infra)? {
        return Err(invalid("the batch is no longer checking"));
    }
    batch.ctx.emit(RunEvent::Gate);
    Ok(BatchOutcome::Ready { checks, sample, main_test, tree_sha, timings })
}
