//! Finish-time preflight: runs the opted-in checks (and optionally the task's done-test) on a
//! clean, verified checkout of the pushed head before the task enters the merge gate.
//!
//! A real check failure returns a tool error and leaves the task running (no gate entry, no
//! send-back). The other checks run all the same: the writer hears at once of all that fail.
//! Infrastructure problems, timeouts and a missing worker fail open to the gate with
//! `PreflightState::Unknown`. Only verified passing checks fill the gate cache, and the buffer is
//! flushed only when the whole preflight passes.
//!
//! A check can tell what the change is about: `CHECK_BASE` is the commit it starts from. With `git diff
//! --name-only "$CHECK_BASE"` it begins with what the change touches, for its time may not reach further.
//!
//! A check that fails in the same way on the commit the branch started from is not the task's
//! fault: the work goes on to the gate, which checks it with the latest main and waits for a
//! broken one to be repaired. Where the failures differ, part of it may be the writer's: the first
//! `finish` says so, and the next one for the same commit goes on.

mod checkout;
mod judge;
mod link;
mod on_base;
mod outcome;
mod site;
mod step;
mod told;
mod which;

pub(crate) use link::LinkExec;
pub(crate) use outcome::Outcome;
pub(super) use which::runs_done_test;

use super::host::WorkerLink;
use super::reasons::together;
use super::{Caller, RunCtx};
use andaime_store::TaskData;
use outcome::{Progress, Stop};
use site::Site;
use std::sync::Arc;

/// What a `finish` wants to be tried: the pushed head `sha` of a task's branch, on the worker that has it.
pub(crate) struct Ask<'a> {
    pub(crate) caller: &'a Caller,
    pub(crate) task_id: &'a str,
    /// The call of `finish`: the preflight's own calls are named after it.
    pub(crate) exec_id: &'a str,
    pub(crate) data: &'a TaskData,
    pub(crate) sha: &'a str,
    pub(crate) worker: &'a str,
    pub(crate) branch: &'a str,
}

/// Runs the preflight that is asked for, in a fresh verified checkout.
pub(crate) async fn run(ctx: &RunCtx, link: &Arc<dyn WorkerLink>, ask: &Ask<'_>) -> Outcome {
    let mut progress = Progress::of(ask.sha);
    let site = match Site::find(ctx, link, ask, &mut progress.preflight).await {
        Ok(site) => site,
        Err(why) => return progress.unknown(why),
    };
    let outcome = match checked(&site, &mut progress).await {
        Ok(()) => progress.passed(),
        Err(Stop::Unknown(why)) => progress.unknown(why),
        Err(Stop::Failed { detail, error }) => progress.failed(detail, error),
    };
    // Every preflight branch (passed, failed, unknown, timed out or cancelled) queues its
    // checkout for the worker's guarded `clean_gate`; otherwise one fresh directory per finish
    // would accumulate on the worker forever.
    let (task, worker, dir) = (ask.task_id, ask.worker, &site.dir);
    if let Err(e) = super::gate::settle::enqueue_dir_clean(ctx, worker, dir).await {
        tracing::warn!(task, worker, dir = %dir, error = %e, "could not queue the preflight checkout for cleanup");
    }
    outcome
}

/// Checks the commit out and runs what is to run on it, one after the other, whatever fails.
async fn checked(site: &Site<'_>, progress: &mut Progress) -> Result<(), Stop> {
    site.check_out().await?;
    let env = site.environment().await?;
    let steps = which::steps(site, env.cache_on).await;
    progress.checks = steps.iter().map(|step| step.job.queued()).collect();
    let (mut details, mut errors) = (Vec::new(), Vec::new());
    for (i, step) in steps.iter().enumerate() {
        match site.run_step(&env, step, i, progress).await {
            Err(Stop::Failed { detail, error }) => {
                details.push(detail);
                errors.push(error);
            }
            // What failed is known, whether or not the rest could be seen.
            Err(Stop::Unknown(_)) if !errors.is_empty() => break,
            done => done?,
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(Stop::Failed { detail: details.join("; "), error: together(&errors) }) }
}
