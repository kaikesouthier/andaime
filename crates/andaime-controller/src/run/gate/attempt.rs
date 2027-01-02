//! One gate attempt's runner: merge, checks, task done-test, project done-test and audit. Never
//! writes terminal gate/task state, never moves main and never deletes branches: that is the
//! committer's job.

#![allow(clippy::result_large_err)]

mod auditing;
mod beside;
mod both;
mod candidate;
mod checkout;
mod merge;
mod notes;
mod outcome;
mod plan;
mod project_test;
mod site;
mod step;
mod verdict;

pub(super) use candidate::Candidate;
pub(in crate::run) use checkout::checkout_matches;
pub(super) use merge::{MergeExpect, MergeVerdict, assess_merge, base_on_main, broken_check_is_lost_checkout};
pub(super) use notes::record_gate_event;
pub use outcome::{AttemptOutcome, AttemptPlan};
pub(super) use outcome::{Ran, map_call_error};
pub(in crate::run) use verdict::{counts_against, describe, no_memory, set, tail};
pub(super) use verdict::{
    judge, judge_done_test, known_pass, remembered_verdict, strings, text, unreadable_reason, verdict,
};

use super::GateExec;
use super::commit::GateCommitter;
use super::metrics::GateMetrics;
use super::settle::enqueue_dir_clean;
use crate::run::{RunCtx, repo};
use andaime_store::{GateAttemptRow, GateRow, TaskRow};
use auditing::DIFF_BYTES;
use beside::beside_audit;
use notes::persist_progress;
use outcome::superseded_not_running;
use plan::Planned;
use serde_json::Value;
use site::{Attempt, Site};
use std::sync::Arc;
use std::time::{Duration, Instant};
use step::Progress;

/// Runs one attempt to its boundary. Never writes terminal gate/task state or moves main.
pub async fn run_attempt(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    metrics: &Arc<GateMetrics>,
    committer: &GateCommitter,
    attempt: GateAttemptRow,
    entry: GateRow,
    task: TaskRow,
) -> AttemptOutcome {
    let run = async {
        let attempt = Attempt::begin(ctx, exec, metrics, attempt.id, entry, task).await?;
        let site = merged(attempt).await?;
        let progress = checked(&site, committer).await?;
        ready(&site, progress).await
    };
    run.await.unwrap_or_else(|ended| ended)
}

/// The merge that is to be checked, proven to be at the worker, and the tools that are there.
async fn merged(mut attempt: Attempt<'_>) -> Result<Site<'_>, AttemptOutcome> {
    let on = attempt.candidate().await?;
    attempt.leaves_owners_files(&on).await?;
    attempt.prove_checkout(&on).await?;
    let env = attempt.environment().await?;
    Ok(Site { attempt, on, env })
}

/// Runs what the task has to pass: its own done-test first, for that is cheap, then the checks and the project's
/// done-test beside the audit.
async fn checked(site: &Site<'_>, committer: &GateCommitter) -> Result<Progress, AttemptOutcome> {
    let row = &site.attempt.row;
    let mut planned = Planned::of(site);
    planned.refuse_noop(site).await?;
    let (mut queue, checks) = planned.queued(site).await;
    let mut progress = Progress { checks, tests: None, sample: None, main_test: None, timings: row.timings };
    if let Some(step) = queue.first_alone() {
        site.run_step(step, &mut progress).await?;
        let Progress { checks, timings, .. } = &progress;
        persist_progress(site.attempt.ctx, row.id, checks, row.audits, row.no_verdicts, timings).await?;
    }
    site.goes_on().await?;
    let ask = repo::diff_input(&row.checkout_dir, &site.on.base, &site.on.commit, DIFF_BYTES);
    let diff = site.attempt.repo(site.attempt.exec_id("diff"), "diff", ask).await?;
    Box::pin(beside_audit(site, committer, queue, progress, diff)).await
}

/// Marks the attempt as ready to land, if what it found still counts.
async fn ready(site: &Site<'_>, done: Progress) -> Result<AttemptOutcome, AttemptOutcome> {
    site.goes_on().await?;
    let Progress { checks, tests, sample, main_test, timings } = done;
    let (store, id) = (&site.attempt.ctx.store, site.attempt.row.id);
    match store.attempt_ready(id, &checks, tests, sample, main_test.as_ref(), &timings).await {
        Ok(true) => {
            give_back(site.attempt.ctx, &site.attempt.row).await;
            Ok(AttemptOutcome::Ready { checks, tests, sample, main_test, timings })
        }
        Ok(false) => Err(superseded_not_running()),
        Err(e) => Err(AttemptOutcome::Infra(e.into())),
    }
}

/// Has the checkouts of an attempt that is ready cleaned: it lands from its branch, by itself or in a batch with a
/// checkout of its own. Seen live: 57 of them waited for hours with 1 to 1.5 GB each.
async fn give_back(ctx: &RunCtx, row: &GateAttemptRow) {
    let worker = row.worker_id.as_deref().unwrap_or_default();
    let audit = repo::audit_dir(&ctx.settings.project, row.gate_id, row.attempt_no);
    for dir in [&row.checkout_dir, &audit] {
        if let Err(error) = enqueue_dir_clean(ctx, worker, dir).await {
            tracing::warn!(worker, %dir, %error, "could not queue the checkout of a ready attempt for cleanup");
        }
    }
}

/// The milliseconds since `started`.
pub(in crate::run) fn ms_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The shell input for a command, and the exec's timeout.
pub(super) fn shell(command: &str, secs: u32) -> (Value, Duration) {
    repo::shell_input(command, secs)
}
