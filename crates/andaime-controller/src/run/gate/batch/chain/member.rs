//! Whose turn it is to be merged, and whether that work is still what was checked by itself.

use super::super::outcome::BatchOutcome;
use super::super::site::Batch;
use crate::run::repo::{self, task_branch};
use andaime_store::{AttemptState, GateBatchEntryRow, TaskState};

/// The member whose turn it is.
pub(super) struct Member {
    pub(super) entry: GateBatchEntryRow,
    /// The task's branch.
    pub(super) branch: String,
}

impl Batch<'_> {
    /// Takes the next member, unless its work is not what was checked any more.
    pub(super) async fn member(&self) -> Result<Member, BatchOutcome> {
        let invalid = |why: &str| self.fails("invalid_state", why);
        let store = &self.ctx.store;
        let entry = self.entries.get(self.step()).cloned();
        let entry = entry.ok_or_else(|| invalid("the batch has no member at this step"))?;
        if entry.batch_id != self.row.id {
            return Err(invalid("the batch entry is foreign"));
        }
        let task = store.task(&entry.task_id).await.ok().flatten();
        let task = task.ok_or_else(|| invalid("the member task no longer exists"))?;
        let attempt = store.gate_attempt(entry.attempt_id).await.ok().flatten();
        let attempt = attempt.ok_or_else(|| invalid("the member attempt no longer exists"))?;
        if task.state != TaskState::Gate
            || attempt.state != AttemptState::Ready
            || attempt.gate_id != entry.gate_id
            || attempt.task_head_sha.as_deref() != Some(entry.task_head_sha.as_str())
        {
            return Err(invalid("a batch member moved before its merge"));
        }
        if repo::plan_fingerprint(&self.ctx.settings, &task) != attempt.plan_fp {
            return Err(self.fails("plan_changed", "the check plan changed while the batch ran"));
        }
        let branch = task_branch(&task);
        if self.branch_head(&branch).await.as_deref() != Some(entry.task_head_sha.as_str()) {
            let reason = format!("the task branch {branch} moved while the batch ran");
            return Err(self.fails("task_branch_changed", reason));
        }
        Ok(Member { entry, branch })
    }
}
