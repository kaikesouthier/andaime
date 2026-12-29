//! An attempt ends without landing: its books, what its agent and the overseer hear, and what it is counted as.

use super::Unmerged;
use crate::run::RunEvent;
use crate::run::gate::attempt::record_gate_event;
use crate::run::gate::commit::GateCommitter;
use crate::run::gate::commit::outcome::{UnmergedCause, UnmergedOutcome};
use crate::run::gate::commit::standing::{Standing, superseded};
use crate::run::gate::failure::{FailureClass, class_of};
use crate::run::gate::metrics::SendBackCause;
use crate::run::gate::{held_for, send_back_detail, send_back_holds};
use crate::run::repo::gist;
use andaime_store::{AttemptEnd, Level, TaskData};

/// An attempt that ends without landing, and why.
pub(super) struct Ending<'a> {
    pub(super) committer: &'a GateCommitter,
    pub(super) at: Standing,
    pub(super) cause: UnmergedCause,
    pub(super) reason: &'a str,
}

impl Ending<'_> {
    /// Writes the books of the attempt, its entry and its task, all of them or none.
    async fn books(&self, end: AttemptEnd, data: &TaskData) -> Unmerged<()> {
        let Standing { attempt, entry, task } = &self.at;
        let cause = self.cause.cause_str();
        let store = &self.committer.ctx.store;
        let wrote =
            store.gate_attempt_unmerged(attempt.id, entry.id, &task.id, end, None, cause, self.reason, data).await?;
        if wrote { Ok(()) } else { Err(superseded("the attempt was superseded before its books were written")) }
    }

    /// Tells everybody that the task left the gate, and removes what the gate had of it.
    async fn leaves(&self, level: Level, title: String, detail: String) {
        let Standing { entry, task, .. } = &self.at;
        let ctx = &self.committer.ctx;
        record_gate_event(ctx, level, &task.id, title, detail).await;
        ctx.emit(RunEvent::Task { id: task.id.clone() });
        ctx.emit(RunEvent::Gate);
        self.committer.delete_entry_branches(task, entry).await;
    }

    fn class(&self) -> FailureClass {
        class_of(self.cause.cause_str())
    }

    /// Environment/toolchain and invalid-packet failures are handed back for repair without
    /// charging the task's send-back budget, and never hold/pause the task.
    pub(super) async fn for_repair(&self) -> Unmerged {
        let (task, class) = (&self.at.task, self.class());
        self.books(AttemptEnd::SentBack, &task.data).await?;
        let (label, counted) = match class {
            FailureClass::Environment => ("environment fault", SendBackCause::Environment),
            FailureClass::PacketInvalid => ("invalid task packet", SendBackCause::PacketInvalid),
            _ => ("non-task fault", SendBackCause::Check),
        };
        tracing::warn!(
            task = %task.id,
            class = class.as_str(),
            cause = self.cause.cause_str(),
            reason = %gist(self.reason),
            "the gate sent a task back for repair without charging its send-back budget"
        );
        let title = format!("{} sent back by the gate ({label})", task.id);
        self.leaves(Level::Note, title, format!("{label}: {}", gist(self.reason))).await;
        self.committer.metrics.record_failure_class(class.as_str());
        self.committer.metrics.record_send_back(counted);
        Ok(UnmergedOutcome::SentBack { escalated_to: None })
    }

    /// Sends the task back to its agent, and charges it with that. One send-back too many holds it for the overseer
    /// instead.
    pub(super) async fn charged(&self) -> Unmerged {
        let conflict = self.cause == UnmergedCause::Conflict;
        let mut data = self.at.task.data.clone();
        data.send_backs = data.send_backs.saturating_add(1);
        if conflict {
            data.conflict_send_backs = data.conflict_send_backs.saturating_add(1);
        }
        let maxed = send_back_holds(&self.committer.ctx.settings, &data);
        if maxed {
            data.held_for.push(held_for(self.cause.cause_str(), self.reason, Some(self.at.attempt.id)));
        }
        self.books(if maxed { AttemptEnd::Held } else { AttemptEnd::SentBack }, &data).await?;
        self.committer.metrics.record_failure_class(self.class().as_str());
        let detail = send_back_detail(self.reason, conflict);
        Ok(if maxed { self.one_too_many(&data, detail).await } else { self.sent_back(&data, detail).await })
    }

    async fn one_too_many(&self, data: &TaskData, detail: String) -> UnmergedOutcome {
        let (task, metrics) = (&self.at.task, &self.committer.metrics);
        tracing::warn!(
            task = %task.id,
            send_backs = data.send_backs,
            conflict_send_backs = data.conflict_send_backs,
            reason = %gist(self.reason),
            "the gate held a task for the overseer"
        );
        self.leaves(Level::Warn, format!("{} held by the gate for the overseer", task.id), detail).await;
        metrics.record_send_back(SendBackCause::MaxSendBacks);
        metrics.record_hold();
        let agent = task.owner.clone().unwrap_or_else(|| "gate".to_owned());
        let why = format!(
            "{} was sent back {} times and is paused; the last time: {}",
            task.id,
            data.send_backs,
            gist(self.reason)
        );
        self.committer.escalate(&agent, why);
        UnmergedOutcome::SentBack { escalated_to: Some(agent) }
    }

    async fn sent_back(&self, data: &TaskData, detail: String) -> UnmergedOutcome {
        let (task, metrics) = (&self.at.task, &self.committer.metrics);
        tracing::info!(
            task = %task.id,
            send_backs = data.send_backs,
            conflict_send_backs = data.conflict_send_backs,
            reason = %gist(self.reason),
            "the gate sent a task back"
        );
        self.leaves(Level::Note, format!("{} sent back by the gate", task.id), detail).await;
        metrics.record_send_back(match self.cause {
            UnmergedCause::DoneTestFailed => SendBackCause::DoneTest,
            UnmergedCause::AuditSendBack => SendBackCause::Audit,
            UnmergedCause::Conflict => SendBackCause::Conflict,
            _ => SendBackCause::Check,
        });
        if self.cause == UnmergedCause::Conflict {
            metrics.record_conflict_sent_back();
        }
        UnmergedOutcome::SentBack { escalated_to: None }
    }

    /// Holds the task for the overseer: nobody could say whether its work is good.
    pub(super) async fn held(&self) -> Unmerged {
        let (task, metrics) = (&self.at.task, &self.committer.metrics);
        self.books(AttemptEnd::Held, &task.data).await?;
        tracing::warn!(task = %task.id, reason = %gist(self.reason), "the gate held a task for the overseer");
        self.leaves(Level::Warn, format!("{} held by the gate for the overseer", task.id), gist(self.reason)).await;
        if self.cause == UnmergedCause::AuditNoVerdict {
            metrics.record_send_back(SendBackCause::AuditNoVerdict);
        }
        metrics.record_failure_class(self.class().as_str());
        metrics.record_hold();
        self.committer.escalate("gate", format!("{} is paused: {}", task.id, self.reason));
        Ok(UnmergedOutcome::Held { escalated: true })
    }
}
