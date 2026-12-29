//! One member of a batch that is to land, and whether it is still what was merged for it.

use crate::run::RunSettings;
use crate::run::repo::{plan_fingerprint, task_branch};
use andaime_store::{
    AttemptState, GateAttemptRow, GateBatchEntryRow, GateBatchRow, GateRow, GateState, Store, StoreError, TaskRow,
    TaskState,
};

/// A member as the batch has it, and what the store has of it now.
pub(super) struct Member<'a> {
    entry: &'a GateBatchEntryRow,
    pub(super) attempt: GateAttemptRow,
    /// The attempt that its entry in the gate waits for.
    active: Option<i64>,
    gate: GateRow,
    task: TaskRow,
}

impl<'a> Member<'a> {
    /// Reads the member `entry`, or says what of it is gone.
    pub(super) async fn read(
        store: &Store,
        entry: &'a GateBatchEntryRow,
    ) -> Result<Result<Self, &'static str>, StoreError> {
        let Some(attempt) = store.gate_attempt(entry.attempt_id).await? else {
            return Ok(Err("a member attempt no longer exists"));
        };
        let active = store.active_gate_attempt_for(entry.gate_id).await?.map(|a| a.id);
        let Some(gate) = store.gate_row(entry.gate_id).await? else {
            return Ok(Err("a member gate entry no longer exists"));
        };
        let Some(task) = store.task(&entry.task_id).await? else {
            return Ok(Err("a member task no longer exists"));
        };
        Ok(Ok(Self { entry, attempt, active, gate, task }))
    }
}

impl Member<'_> {
    /// Whether it still waits to land.
    pub(super) fn waits(&self) -> bool {
        self.active == Some(self.attempt.id)
            && self.attempt.state == AttemptState::Ready
            && self.gate.state == GateState::Checking
            && self.task.state == TaskState::Gate
    }

    /// Whether `batch` was made of what it is now.
    pub(super) fn is_as_merged(&self, batch: &GateBatchRow) -> bool {
        let Self { entry, attempt, gate, .. } = self;
        gate.task_id == entry.task_id
            && attempt.gate_id == entry.gate_id
            && attempt.task_id == entry.task_id
            && entry.base_sha == batch.base_sha
            && attempt.task_head_sha.as_deref() == Some(entry.task_head_sha.as_str())
            && attempt.merged_sha.as_deref() == Some(entry.attempt_merged_sha.as_str())
            && attempt.tree_sha.as_deref() == Some(entry.attempt_tree_sha.as_str())
    }

    /// Whether it was checked for what the run asks of a task now.
    pub(super) fn same_plan(&self, settings: &RunSettings) -> bool {
        plan_fingerprint(settings, &self.task) == self.attempt.plan_fp
    }

    pub(super) fn branch(&self) -> String {
        task_branch(&self.task)
    }
}
