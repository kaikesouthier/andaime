//! The audit beside the checks: asked, asked again, and kept for the next attempt.

use super::notes::record_gate_event;
use super::site::{Attempt, Site};
use super::{AttemptOutcome, ms_since, superseded_not_running};
use crate::run::gate::audit::{Audit, Review};
use crate::run::gate::commit::GateCommitter;
use crate::run::gate::{AUDIT_TRIES, GateError, audit, rounds};
use crate::run::repo;
use andaime_store::{GateAttemptRow, GateCheck, Level};
use serde_json::Value;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// The size of the diff the audit gets.
pub(super) const DIFF_BYTES: usize = 32 * 1024;

/// The completed audit loop, kept separate from the concurrent check state so neither clobbers
/// the other's persisted progress.
pub(super) struct AuditRun {
    pub(super) result: Result<AuditEnd, AttemptOutcome>,
    pub(super) audits: u32,
    pub(super) no_verdicts: u32,
    pub(super) audit_ms: u64,
    /// Its verdict, as it is shown among the checks. Without one there is none.
    pub(super) check: Option<GateCheck>,
}

/// How the audit loop ended an attempt.
pub(super) enum AuditEnd {
    Approved,
    SendBack(String),
    Held(String),
}

/// The audit of one attempt while it goes on.
pub(super) struct Auditing<'a> {
    site: &'a Site<'a>,
    /// What the auditor is shown: the change, and the names of the checks beside it.
    diff: Value,
    names: Vec<String>,
    /// Stops it promptly when a check fails.
    cancel: &'a CancellationToken,
    /// Audits begun, and those of them that ended without a verdict, in all attempts of the entry.
    audits: u32,
    no_verdicts: u32,
    audit_ms: u64,
}

/// The audit's check, as it is shown among the others.
fn shown(state: &str, detail: String) -> GateCheck {
    GateCheck { name: rounds::CHECK.into(), state: state.into(), detail, ..GateCheck::default() }
}

/// How an approval is stored in the audit's check: with the digest of what was approved.
fn approval(digest: &str) -> String {
    format!("approved change {digest}")
}

/// The check in which an audit of this entry already approved exactly this change: in an earlier
/// attempt, or in this one before it was interrupted (`attempt` is its row as the runner found it).
/// Its first line says what was approved, and the auditor's remarks follow.
async fn approved_before(ctx: &crate::run::RunCtx, attempt: &GateAttemptRow, digest: &str) -> Option<GateCheck> {
    let approved = approval(digest);
    let approval_in = |a: &GateAttemptRow| {
        let of_this = |c: &&GateCheck| {
            c.name == rounds::CHECK && c.state == "pass" && c.detail.lines().next() == Some(&*approved)
        };
        a.checks.iter().find(of_this).cloned()
    };
    if let Some(check) = approval_in(attempt) {
        return Some(check);
    }
    match ctx.store.gate_attempts(attempt.gate_id).await {
        Ok(attempts) => attempts.iter().find_map(approval_in),
        Err(e) => {
            tracing::warn!(task = %attempt.task_id, error = %e, "could not read earlier audits; auditing again");
            None
        }
    }
}

/// Sends the task back with what the audit asks for while its checks still run, which may take many
/// times as long: its agent can start on it. Returns whether it did; if not, it goes back when the
/// checks have ended.
pub(super) async fn tell_now(site: &Site<'_>, committer: &GateCommitter, run: &AuditRun, reason: &str) -> bool {
    let Attempt { ctx, row, entry, task, .. } = &site.attempt;
    let _ = ctx.store.attempt_audit_counters(row.id, run.audits, run.no_verdicts).await;
    if let Some(check) = run.check.clone() {
        keep_audit(ctx, row.id, check).await;
    }
    committer.told_early(row, entry, task, reason).await.unwrap_or_else(|e| {
        tracing::warn!(task = %task.id, error = %e, "could not send a task back before its checks ended");
        false
    })
}

/// Adds the audit's verdict to the stored checks of an attempt that ends before it is ready.
/// Best effort: without an approval the next attempt is audited again.
pub(super) async fn keep_audit(ctx: &crate::run::RunCtx, attempt_id: i64, check: GateCheck) {
    let kept = match ctx.store.gate_attempt(attempt_id).await {
        Ok(Some(row)) => {
            let mut checks = row.checks;
            checks.retain(|c| c.name != check.name);
            checks.push(check);
            ctx.store.attempt_checks(attempt_id, &checks).await.map(drop)
        }
        Ok(None) => Ok(()),
        Err(e) => Err(e),
    };
    if let Err(e) = kept {
        tracing::warn!(attempt = attempt_id, error = %e, "could not keep an audit's verdict");
    }
}

impl<'a> Auditing<'a> {
    /// The audit of `diff` beside the checks called `names`, on from the counts and the `audit_ms` that the
    /// attempt has.
    pub(super) fn new(
        site: &'a Site<'a>,
        diff: Value,
        names: Vec<String>,
        audit_ms: u64,
        cancel: &'a CancellationToken,
    ) -> Self {
        let GateAttemptRow { audits, no_verdicts, .. } = site.attempt.row;
        Self { site, diff, names, cancel, audits, no_verdicts, audit_ms }
    }

    /// Runs the audit lens until it gives its verdict, doing an audit again when one ends without a
    /// verdict. Each audit's number is persisted before it starts (and is unique across attempts).
    /// The audit runs concurrently with the remaining configured checks and the project done-test;
    /// `cancel` stops it promptly when a check fails, and the audit itself bounds its wall time.
    /// An approval of the entry's earlier attempt stands while the change is the same.
    pub(super) async fn run(mut self) -> AuditRun {
        let (result, check) = match self.verdict().await {
            Ok((end, check)) => (Ok(end), Some(check)),
            Err(outcome) => (Err(outcome), None),
        };
        let Self { audits, no_verdicts, audit_ms, .. } = self;
        AuditRun { result, audits, no_verdicts, audit_ms, check }
    }

    async fn verdict(&mut self) -> Result<(AuditEnd, GateCheck), AttemptOutcome> {
        let Attempt { ctx, row, task, .. } = &self.site.attempt;
        if let Some(why) = ctx.settings.on_checks_alone() {
            return Ok((AuditEnd::Approved, shown("skipped", why.into())));
        }
        let digest = audit::digest(&self.site.on.head, task, &self.diff, &self.names);
        if let Some(check) = approved_before(ctx, row, &digest).await {
            tracing::info!(task = %task.id, entry = row.id, "the audit already approved this change");
            return Ok((AuditEnd::Approved, GateCheck { cached: true, ..check }));
        }
        loop {
            if let Some(end) = self.once(&digest).await? {
                return Ok(end);
            }
        }
    }

    /// One audit. `None`: it ended without a verdict, and may be done again.
    async fn once(&mut self, digest: &str) -> Result<Option<(AuditEnd, GateCheck)>, AttemptOutcome> {
        let Attempt { ctx, metrics, task, .. } = &self.site.attempt;
        if self.cancel.is_cancelled() {
            return Err(AttemptOutcome::Stopped);
        }
        self.site.attempt.may_ask().await?;
        self.audits = self.audits.saturating_add(1);
        self.keep_counts().await?;
        metrics.record_audit_started();
        let (result, remarks) = self.ask().await?;
        Ok(Some(match result {
            Audit::Approve => {
                let remarks = rounds::listed(&[], &remarks);
                let detail = format!("{}\n{remarks}", approval(digest)).trim_end().to_owned();
                (AuditEnd::Approved, shown("pass", detail))
            }
            Audit::SendBack(reasons) => {
                let detail = rounds::listed(&reasons, &remarks);
                (AuditEnd::SendBack(rounds::reason(&detail)), shown("fail", detail))
            }
            Audit::Skipped(why) => {
                let title = format!("{} merges on its checks alone", task.id);
                record_gate_event(ctx, Level::Note, &task.id, title, why.clone()).await;
                (AuditEnd::Approved, shown("skipped", why))
            }
            Audit::NoVerdict(why) => return self.no_verdict(why).await,
            Audit::WorkerGone(why) => return Err(AttemptOutcome::WorkerGone(why)),
            // Waiting here would keep the worker and the slot for as long as the model is away
            // (a spent budget: until the next day). No attempt is claimed meanwhile.
            Audit::Unavailable(why) => {
                let reason = GateError::NoAudit(why).to_string();
                return Err(AttemptOutcome::Superseded { cause: "audit_unavailable", reason });
            }
            Audit::Stopped => return Err(AttemptOutcome::Stopped),
        }))
    }

    /// Has the auditor look at the change, in a checkout of its own where the worker can make one.
    async fn ask(&mut self) -> Result<(Audit, Vec<String>), AttemptOutcome> {
        let Attempt { ctx, exec, row, entry, task, worker, .. } = &self.site.attempt;
        let on = &self.site.on;
        let prefix = repo::gate_audit_prefix(&task.id, entry.id, row.attempt_no, self.audits);
        let mut dir = row.checkout_dir.clone();
        if self.site.attempt.makes_checkouts().is_some() {
            dir = repo::audit_dir(&ctx.settings.project, entry.id, row.attempt_no);
            self.site.attempt.check_out_for_audit(&prefix, &dir, on, &self.site.env.tag).await?;
        }
        let review = Review {
            task,
            diff: &self.diff,
            between: (&on.base, &on.commit),
            checks: self.names.clone(),
            entry: entry.id,
            worker,
            cwd: &dir,
            exec_prefix: prefix,
            session: u32::try_from(entry.id).unwrap_or(0),
        };
        let started = Instant::now();
        let answer = audit::audit(ctx, exec, review, self.cancel).await;
        self.audit_ms = self.audit_ms.saturating_add(ms_since(started));
        Ok(answer)
    }

    /// Counts an audit that ended without a verdict, and holds the entry after the last one it gets.
    async fn no_verdict(&mut self, why: String) -> Result<Option<(AuditEnd, GateCheck)>, AttemptOutcome> {
        if self.cancel.is_cancelled() {
            return Err(AttemptOutcome::Stopped);
        }
        self.site.attempt.still_worker().await?;
        self.no_verdicts = self.no_verdicts.saturating_add(1);
        self.site.attempt.metrics.record_audit_no_verdict();
        self.keep_counts().await?;
        if self.no_verdicts >= AUDIT_TRIES {
            let reason = format!("The audit ended without a verdict {AUDIT_TRIES} times; the last time: {why}");
            return Ok(Some((AuditEnd::Held(reason), shown("fail", why))));
        }
        tracing::info!(task = %self.site.attempt.task.id, %why, "the audit ended without a verdict; auditing again");
        Ok(None)
    }

    async fn keep_counts(&self) -> Result<(), AttemptOutcome> {
        let Attempt { ctx, row, .. } = &self.site.attempt;
        match ctx.store.attempt_audit_counters(row.id, self.audits, self.no_verdicts).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(superseded_not_running()),
            Err(e) => Err(AttemptOutcome::Infra(e.into())),
        }
    }
}
