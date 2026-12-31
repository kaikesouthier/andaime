//! Bringing back a task that stands still: held for repair, handed out again, or left to a person.

mod recovery;

use super::claim::refresh_ready;
use super::failure::FailureClass;
use super::lease::read_lease_row;
use super::{TaskData, encode};
use crate::lease::LeasePolicy;
use crate::query::query_one;
use crate::{Sql, Store, StoreError, TaskState, now_ms};
use recovery::Recovery;
use rusqlite::params;

/// Bounds for automatic paused-task recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoveryLimits {
    /// Most automatic in-place reissues/repair requests per task/lineage.
    pub max_reissues_per_lineage: u32,
    /// Do not touch a task paused more recently than this (0 = immediately eligible).
    pub paused_retry_after_ms: i64,
}

impl Default for RecoveryLimits {
    fn default() -> Self {
        Self { max_reissues_per_lineage: 2, paused_retry_after_ms: 0 }
    }
}

/// What the bounded paused-task recovery pass did (or recommends) for one task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryAction {
    /// A paused task's done-test was normalized in place and the task requeued.
    Normalized { task: String, from: String, to: String },
    /// A paused task was requeued in place with its failure counters reset.
    Reissued { task: String, class: FailureClass, attempts: u32 },
    /// A paused task has a packet defect that needs a planner repair/replacement request.
    NeedsRepair { task: String, class: FailureClass, reason: String },
    /// A paused task is held by a baseline/infra condition; no automatic requeue is safe yet.
    Deferred { task: String, class: FailureClass },
    /// No safe automatic action remains (budget exhausted or invalid packet); alert the owner.
    Escalated { task: String, class: FailureClass, reason: String },
}

impl Store {
    /// Marks or clears a task's pending split/reissue repair flag. While pending, dispatch skips
    /// the task (it is not paused and not re-dispatched before the replacement is accepted).
    /// Setting the flag on a `Running` task releases it to `Ready` with no owner (the overseer
    /// has already taken it off its agent); other states are kept. Returns whether the task was
    /// updated; gate/merged/replaced tasks cannot be marked pending.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn set_task_repair_pending(&self, id: &str, pending: bool) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                let Some((kind, _run, state, raw)) = read_lease_row(c, &id)? else { return Ok(false) };
                if pending && matches!(state, TaskState::Gate | TaskState::Merged | TaskState::Replaced) {
                    return Ok(false);
                }
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                let mut next_state = state;
                let mut clear_owner = false;
                if pending && state == TaskState::Running {
                    next_state = TaskState::Ready;
                    clear_owner = true;
                }
                data.repair_pending = pending;
                if !pending {
                    data.recovery_escalated = false;
                }
                let encoded = encode(&data)?;
                let now = now_ms();
                if clear_owner {
                    c.execute(
                        "UPDATE tasks SET state = ?2, owner = NULL, data = ?3, updated_at = ?4 WHERE id = ?1",
                        params![id, next_state, encoded, now],
                    )
                    .ctx("mark a task for repair")?;
                    crate::claims::deactivate(c, &id, now)?;
                } else if !pending {
                    c.execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![id, encoded, now])
                        .ctx("clear a task's repair marker")?;
                    let _ = kind;
                    if let Some(run) = query_one(
                        c,
                        "SELECT run_id FROM tasks WHERE id = ?1",
                        [&id],
                        |r| r.get::<_, i64>(0),
                        "read a task's run for repair",
                    )? {
                        refresh_ready(c, run)?;
                    }
                } else {
                    c.execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![id, encoded, now])
                        .ctx("mark a task for repair")?;
                }
                Ok(true)
            })
            .await
    }

    /// Holds a task back from dispatch while a planner writes its replacement, unless an agent has
    /// it or it is past that: a running task, one in the gate and a closed one stay as they are,
    /// unlike with [`Self::set_task_repair_pending`]. Returns whether the task is held.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn hold_for_repair(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                let Some((_, _, state, raw)) = read_lease_row(c, &id)? else { return Ok(false) };
                if matches!(state, TaskState::Running | TaskState::Gate | TaskState::Merged | TaskState::Replaced) {
                    return Ok(false);
                }
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                if !data.repair_pending {
                    data.repair_pending = true;
                    c.execute(
                        "UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1",
                        params![id, encode(&data)?, now_ms()],
                    )
                    .ctx("hold a task for repair")?;
                }
                Ok(true)
            })
            .await
    }

    /// Counts one automatic reissue/repair request for a task (bounded lineage recovery).
    /// Returns the new count, or `None` when the task does not exist.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn count_auto_reissue(&self, id: &str) -> Result<Option<u32>, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                let Some(raw) = query_one(
                    c,
                    "SELECT data FROM tasks WHERE id = ?1",
                    [&id],
                    |r| r.get::<_, String>(0),
                    "read a task for an auto reissue",
                )?
                else {
                    return Ok(None);
                };
                let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
                data.auto_reissues = data.auto_reissues.saturating_add(1);
                let encoded = encode(&data)?;
                c.execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![id, encoded, now_ms()])
                    .ctx("count an auto reissue")?;
                Ok(Some(data.auto_reissues))
            })
            .await
    }

    /// Bounded automatic recovery for paused tasks. Each paused task is classified from its
    /// stored [`FailureInfo`] (or from its packet when no failure was recorded):
    /// * a fixable environment defect is normalized in place and requeued;
    /// * a valid packet whose class is auto-requeueable is requeued in place with counters reset,
    ///   bounded by `limits.max_reissues_per_lineage`;
    /// * a bad packet that cannot be normalized becomes [`RecoveryAction::NeedsRepair`] for a
    ///   planner reissue/repair request;
    /// * baseline/infra faults are [`RecoveryAction::Deferred`] (no automatic requeue);
    /// * exhausted budgets or unfixable packets are escalated once.
    ///
    /// Tasks with open helpers, an outstanding repair request, a recent `paused_at` or an
    /// existing escalation (including a gate hold) are left untouched.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn recover_paused_tasks(
        &self,
        run_id: i64,
        limits: &RecoveryLimits,
        now: i64,
        policy: LeasePolicy,
    ) -> Result<Vec<RecoveryAction>, StoreError> {
        let limits = *limits;
        self.db.write(move |c| Recovery { c, run_id, limits, now, policy }.run()).await
    }
}

#[cfg(test)]
#[path = "repair_tests.rs"]
mod tests;
