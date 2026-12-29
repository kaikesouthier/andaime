//! What an attempt comes to once its checks and its audit have both ended.

use super::AttemptOutcome;
use super::auditing::{AuditEnd, AuditRun, keep_audit};
use super::notes::persist_progress;
use super::site::Site;
use super::step::Progress;
use crate::run::gate::rounds;

/// Puts what the checks and the audit found together: what passed both, or how the attempt ended.
pub(super) async fn both(
    site: &Site<'_>,
    checks: Result<Progress, AttemptOutcome>,
    audit: AuditRun,
) -> Result<Progress, AttemptOutcome> {
    let mut done = match checks {
        Ok(done) => done,
        Err(outcome) => return Err(checks_ended(site, outcome, audit).await),
    };
    done.timings.audit_ms = audit.audit_ms;
    done.checks.extend(audit.check);
    let end = audit.result?;
    // Stored before the last look at main: when a sibling landed meanwhile, the entry's next
    // attempt finds an approval here.
    let (ctx, id) = (site.attempt.ctx, site.attempt.row.id);
    persist_progress(ctx, id, &done.checks, audit.audits, audit.no_verdicts, &done.timings).await?;
    match end {
        AuditEnd::Approved => Ok(done),
        AuditEnd::SendBack(reason) => Err(AttemptOutcome::SentBack { checks: done.checks, reason, cause: "audit" }),
        AuditEnd::Held(reason) => Err(AttemptOutcome::Held { checks: done.checks, reason, cause: "audit_no_verdict" }),
    }
}

/// How the attempt ended that its checks ended with `outcome`, with what the audit has to say by then.
async fn checks_ended(site: &Site<'_>, outcome: AttemptOutcome, audit: AuditRun) -> AttemptOutcome {
    let (ctx, id) = (site.attempt.ctx, site.attempt.row.id);
    // Told one at a time, they would cost the agent and the gate a round each.
    let outcome = match (outcome, &audit.result) {
        (AttemptOutcome::SentBack { checks, reason, cause }, Ok(AuditEnd::SendBack(asks))) => {
            AttemptOutcome::SentBack { checks, reason: format!("{reason}\n\n{asks}"), cause }
        }
        (AttemptOutcome::SentBack { checks, reason, cause }, Ok(AuditEnd::Approved)) => {
            let remarks = rounds::remarks(audit.check.as_slice());
            AttemptOutcome::SentBack { checks, reason: reason + &remarks, cause }
        }
        (outcome, _) => outcome,
    };
    if !matches!(outcome, AttemptOutcome::Stopped | AttemptOutcome::Paused) {
        let _ = ctx.store.attempt_audit_counters(id, audit.audits, audit.no_verdicts).await;
    }
    // The attempt ends for a reason that is not the task's (a sibling landed first, its
    // worker went away): keep the approval it has, for the entry's next attempt.
    if !matches!(outcome, AttemptOutcome::SentBack { .. } | AttemptOutcome::Held { .. })
        && let Some(check) = audit.check.filter(|check| check.state == "pass")
    {
        keep_audit(ctx, id, check).await;
    }
    outcome
}

/// What is left to do for a task that went back with the auditor's reasons while its checks ran: to keep what they
/// found since.
pub(super) async fn told(site: &Site<'_>, checks: Result<Progress, AttemptOutcome>, audit: AuditRun) -> AttemptOutcome {
    let (mut checks, late) = match checks {
        Ok(done) => (done.checks, None),
        Err(AttemptOutcome::SentBack { checks, reason, .. }) => (checks, Some(reason)),
        Err(_) => return AttemptOutcome::Told { late: None },
    };
    checks.extend(audit.check);
    let (ctx, task) = (site.attempt.ctx, &site.attempt.task);
    if let Err(e) = ctx.store.attempt_checks(site.attempt.row.id, &checks).await {
        tracing::warn!(task = %task.id, error = %e, "could not store what the checks of a task that is back found");
    }
    AttemptOutcome::Told { late }
}
