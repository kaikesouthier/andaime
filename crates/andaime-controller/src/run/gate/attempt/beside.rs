//! The checks that are left, beside the audit: either of them can spare the other its work.

use super::AttemptOutcome;
use super::auditing::{AuditEnd, AuditRun, Auditing, tell_now};
use super::both::{both, told};
use super::notes::persist_checks;
use super::plan::{self, Queue};
use super::site::Site;
use super::step::{GateStep, Progress};
use super::verdict::set;
use crate::run::gate::commit::GateCommitter;
use crate::run::gate::groups;
use crate::run::pace;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// What the checks and the audit tell each other while both go on.
struct Between {
    /// Ends the audit, for the checks ended the attempt.
    audit: CancellationToken,
    /// The checks have ended.
    over: AtomicBool,
    /// Whether the audit approved the change, once it has ended.
    approved: watch::Sender<Option<bool>>,
}

impl Between {
    /// Waits for the audit's answer, and says whether it approved the change.
    async fn approved(&self) -> bool {
        self.approved.subscribe().wait_for(Option::is_some).await.is_ok_and(|answer| *answer == Some(true))
    }
}

/// Runs what is left in `queue` while the auditor reads `diff`, and gives back what passed both.
///
/// # Errors
/// How the attempt ended, for one of them or for what happened meanwhile.
pub(super) async fn beside_audit(
    site: &Site<'_>,
    committer: &GateCommitter,
    mut queue: Queue,
    progress: Progress,
    diff: Value,
) -> Result<Progress, AttemptOutcome> {
    let slow = pace::slow(site.attempt.ctx).await;
    queue.slow_last(&slow);
    let between = Between {
        audit: site.attempt.ctx.shutdown.child_token(),
        over: AtomicBool::new(false),
        approved: watch::Sender::new(None),
    };
    let auditing = Auditing::new(site, diff, queue.names(), progress.timings.audit_ms, &between.audit);
    let (checks, (audit, is_told)) = tokio::join!(
        check_side(site, &queue, &slow, &between, progress),
        audit_side(site, committer, &between, auditing)
    );
    if is_told {
        return Err(told(site, checks, audit).await);
    }
    both(site, checks, audit).await
}

/// Has the change audited. The task goes back with the auditor's reasons at once if its checks still run: then the
/// second answer is true.
async fn audit_side(
    site: &Site<'_>,
    committer: &GateCommitter,
    between: &Between,
    auditing: Auditing<'_>,
) -> (AuditRun, bool) {
    let run = auditing.run().await;
    let is_told = match &run.result {
        Ok(AuditEnd::SendBack(reason)) if !between.over.load(Ordering::Relaxed) => {
            tell_now(site, committer, &run, reason).await
        }
        _ => false,
    };
    between.approved.send_replace(Some(matches!(run.result, Ok(AuditEnd::Approved))));
    (run, is_told)
}

/// Runs the checks that are left, and stops the audit when one of them ends the attempt.
async fn check_side(
    site: &Site<'_>,
    queue: &Queue,
    slow: &[String],
    between: &Between,
    mut progress: Progress,
) -> Result<Progress, AttemptOutcome> {
    let result = run_left(site, queue, slow, between, &mut progress).await;
    if result.is_err() {
        between.audit.cancel();
    }
    between.over.store(true, Ordering::Relaxed);
    result.map(|()| progress)
}

/// Runs one step after the other, and then the project's done-test if none of them answered it. What takes minutes
/// waits for the audit, and does not run at all for work that goes back.
async fn run_left(
    site: &Site<'_>,
    queue: &Queue,
    slow: &[String],
    between: &Between,
    progress: &mut Progress,
) -> Result<(), AttemptOutcome> {
    for step in queue.left() {
        if site.attempt.ctx.shutdown.is_cancelled() {
            return Err(AttemptOutcome::Stopped);
        }
        if step.takes_minutes(slow) && !between.approved().await {
            return Ok(());
        }
        let ended = site.run_step(step, progress).await;
        if step.sieve.is_some() {
            sieved(site, step, ended, progress).await?;
        } else {
            ended?;
        }
    }
    progress.sample = progress.main_test.as_ref().and_then(|test| test.tests);
    // One that was let through is no verdict on main, and would only fail again.
    let passed = |s: &GateStep| progress.checks.get(s.check_index).is_some_and(|check| check.state == "pass");
    let answered = progress.main_test.is_some() || queue.steps.iter().any(|step| step.is_project_test && passed(step));
    match plan::project_test(site).filter(|_| !answered && !queue.leaves) {
        Some(cmd) => site.project_test(cmd, progress).await,
        None => Ok(()),
    }
}

/// What failed lately of a check that the group runs in full has `ended`. Only what is the change's own fault ends
/// the attempt: otherwise the check waits for the group.
async fn sieved(
    site: &Site<'_>,
    step: &GateStep,
    ended: Result<(), AttemptOutcome>,
    progress: &mut Progress,
) -> Result<(), AttemptOutcome> {
    let says = match ended {
        Ok(()) => groups::SIEVED,
        Err(AttemptOutcome::Superseded { .. }) => groups::LEFT,
        Err(outcome) => return Err(outcome),
    };
    set(&mut progress.checks, step.check_index, "queued", says.to_owned(), false, None);
    persist_checks(site.attempt.ctx, site.attempt.row.id, &progress.checks).await
}
