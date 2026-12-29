//! A task that goes back to its agent: how often it may, what is said of it, and when it is held for the
//! overseer instead.

use super::{Gate, GateError, SendBackCause, UnmergedCause};
use crate::run::RunEvent;
use crate::run::repo::gist;
use andaime_store::{FailureClass, FailureInfo, GateCheck, GateRow, Level, TaskRow, now_ms};

/// The limit on merge-conflict send-backs: `max_conflict_send_backs`, or `max_send_backs` when 0.
fn conflict_send_back_limit(settings: &crate::run::RunSettings) -> u32 {
    if settings.max_conflict_send_backs == 0 { settings.max_send_backs } else { settings.max_conflict_send_backs }
}

/// What a held task's record says of the send-back that was one too many.
pub(in crate::run::gate) fn held_for(cause: &str, reason: &str, attempt: Option<i64>) -> FailureInfo {
    let class = if cause == "conflict" { FailureClass::Conflict } else { FailureClass::TaskCode };
    FailureInfo::now(cause, reason, now_ms(), attempt, Some(class))
}

/// Whether a task's send-back history holds it for the overseer. Under the legacy policy and
/// the default `max_conflict_send_backs = 0` every send-back counts alike (the existing
/// behavior); under the optimistic policy or an explicit conflict limit, merge conflicts and
/// other causes hold separately: `max_send_backs` for the others and the conflict limit for
/// conflicts.
pub(in crate::run::gate) fn send_back_holds(
    settings: &crate::run::RunSettings,
    data: &andaime_store::TaskData,
) -> bool {
    let separated =
        settings.lease_policy == andaime_store::LeasePolicy::Optimistic || settings.max_conflict_send_backs > 0;
    if !separated {
        return data.send_backs >= settings.max_send_backs;
    }
    let conflicts = data.conflict_send_backs.min(data.send_backs);
    let others = data.send_backs.saturating_sub(conflicts);
    others >= settings.max_send_backs || conflicts >= conflict_send_back_limit(settings)
}

/// The persisted gate event detail: conflict-caused send-backs start with `merge conflict: `.
pub(in crate::run::gate) fn send_back_detail(reason: &str, conflict: bool) -> String {
    let line = gist(reason);
    if conflict { format!("merge conflict: {line}") } else { line }
}

/// Maps an attempt's typed send-back cause to the committer's cause.
pub(in crate::run::gate) fn unmerged_cause(cause: &str) -> UnmergedCause {
    match cause {
        "done_test" => UnmergedCause::DoneTestFailed,
        "audit" => UnmergedCause::AuditSendBack,
        "env_command_not_found" => UnmergedCause::EnvCommandNotFound,
        "env_missing_module" => UnmergedCause::EnvMissingModule,
        "env_toolchain" => UnmergedCause::EnvToolchain,
        "packet_noop_done_test" => UnmergedCause::PacketInvalid,
        "packet_done_test_syntax" => UnmergedCause::PacketSyntax,
        _ => UnmergedCause::CheckFailed,
    }
}

impl Gate {
    /// Sends a task back without creating an attempt (the task, or its branch, is gone): the old
    /// wrapper transaction, events, branch cleanup and the `max_send_backs` hold.
    pub(in crate::run::gate) async fn sent_back_without_attempt(
        &self,
        entry: &GateRow,
        task: &TaskRow,
        checks: &[GateCheck],
        reason: &str,
        cause: SendBackCause,
    ) -> Result<(), GateError> {
        let mut data = task.data.clone();
        let conflict = cause == SendBackCause::Conflict;
        data.send_backs = data.send_backs.saturating_add(1);
        if conflict {
            data.conflict_send_backs = data.conflict_send_backs.saturating_add(1);
        }
        let maxed = send_back_holds(&self.ctx.settings, &data);
        let detail = send_back_detail(reason, conflict);
        if maxed {
            data.held_for.push(held_for(cause.as_str(), reason, None));
            self.ctx.store.gate_held(entry.id, &task.id, Some(checks), reason, &data).await?;
            tracing::warn!(
                task = %task.id,
                send_backs = data.send_backs,
                conflict_send_backs = data.conflict_send_backs,
                reason = %gist(reason),
                "the gate held a task for the overseer"
            );
            let title = format!("{} held by the gate for the overseer", task.id);
            self.event(Level::Warn, &task.id, title, detail).await;
            self.ctx.emit(RunEvent::Task { id: task.id.clone() });
            self.ctx.emit(RunEvent::Gate);
            self.delete_gate_branches(task, entry).await;
            let agent = task.owner.clone().unwrap_or_else(|| "gate".to_owned());
            let why = format!(
                "{} was sent back {} times and is paused; the last time: {}",
                task.id,
                data.send_backs,
                gist(reason)
            );
            self.escalate(&agent, why);
            self.metrics.record_send_back(SendBackCause::MaxSendBacks);
            self.metrics.record_hold();
        } else {
            self.ctx.store.gate_sent_back(entry.id, &task.id, checks, reason, &data).await?;
            tracing::info!(
                task = %task.id,
                send_backs = data.send_backs,
                conflict_send_backs = data.conflict_send_backs,
                reason = %gist(reason),
                "the gate sent a task back"
            );
            let title = format!("{} sent back by the gate", task.id);
            self.event(Level::Note, &task.id, title, detail).await;
            self.ctx.emit(RunEvent::Task { id: task.id.clone() });
            self.ctx.emit(RunEvent::Gate);
            self.delete_gate_branches(task, entry).await;
            self.metrics.record_send_back(cause);
        }
        Ok(())
    }
}
