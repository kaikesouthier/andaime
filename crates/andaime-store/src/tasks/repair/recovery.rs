//! One pass over a run's paused tasks: what is safe to do for each of them.

use super::{RecoveryAction, RecoveryLimits};
use crate::lease::LeasePolicy;
use crate::query::{query_all, query_value};
use crate::tasks::claim::refresh_ready;
use crate::tasks::done_test::{DoneTestCheck, check_done_test};
use crate::tasks::failure::FailureClass;
use crate::tasks::{TASK_COLS, TaskData, TaskRow, encode, task_from_row};
use crate::{Sql, StoreError, TaskState};
use rusqlite::{Connection, params};

/// The pass, within its write transaction.
pub(super) struct Recovery<'a> {
    pub(super) c: &'a Connection,
    pub(super) run_id: i64,
    pub(super) limits: RecoveryLimits,
    pub(super) now: i64,
    pub(super) policy: LeasePolicy,
}

impl Recovery<'_> {
    pub(super) fn run(&self) -> Result<Vec<RecoveryAction>, StoreError> {
        let mut actions = Vec::new();
        for row in self.paused()? {
            if !self.is_left_alone(&row)? {
                actions.push(self.recover(row)?);
            }
        }
        refresh_ready(self.c, self.run_id)?;
        Ok(actions)
    }

    fn paused(&self) -> Result<Vec<TaskRow>, StoreError> {
        query_all(
            self.c,
            &format!("SELECT {TASK_COLS} FROM tasks WHERE run_id = ?1 AND state = 'paused' ORDER BY seq"),
            [self.run_id],
            task_from_row,
            ("prepare paused tasks for recovery", "list paused tasks for recovery"),
        )
    }

    /// Whether somebody sees to the task already (it was escalated, handed back or held by the
    /// gate), it was paused a moment ago, or helpers of it are open.
    fn is_left_alone(&self, row: &TaskRow) -> Result<bool, StoreError> {
        let (data, wait) = (&row.data, self.limits.paused_retry_after_ms);
        if data.repair_pending || data.recovery_escalated {
            return Ok(true);
        }
        if wait > 0 && data.paused_at.is_some_and(|at| self.now.saturating_sub(at) < wait) {
            return Ok(true);
        }
        let open_children: i64 = query_value(
            self.c,
            "SELECT COUNT(*) FROM tasks
             WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') = ?2
               AND state NOT IN ('merged', 'replaced')",
            params![self.run_id, row.id],
            |r| r.get(0),
            "count open helper children of a paused task",
        )?;
        Ok(open_children > 0)
    }

    fn recover(&self, row: TaskRow) -> Result<RecoveryAction, StoreError> {
        // Not every task has a done-test: those of the machine's own have none.
        let packet = if row.data.done_test.trim().is_empty() {
            DoneTestCheck::default()
        } else {
            check_done_test(&row.kind, &row.data.done_test)
        };
        let class = class_of(&row, &packet);
        if matches!(class, FailureClass::BaselineRedMain | FailureClass::WorkerInfra) {
            return Ok(RecoveryAction::Deferred { task: row.id, class });
        }
        let (spent, most) = (row.data.auto_reissues, self.limits.max_reissues_per_lineage);
        if !packet.problems.is_empty() {
            let (class, reason) = (FailureClass::Environment, packet.problems.join("; "));
            if spent < most {
                return Ok(RecoveryAction::NeedsRepair { task: row.id, class, reason });
            }
            return self.escalate(row, class, format!("automatic repair budget exhausted: {reason}"));
        }
        if spent >= most {
            return self.escalate(row, class, format!("automatic reissue budget exhausted ({spent} of {most})"));
        }
        if !class.auto_requeueable() {
            return Ok(RecoveryAction::Deferred { task: row.id, class });
        }
        self.hand_out_again(row, class, packet)
    }

    /// Leaves the task to a person, and remembers that it did.
    fn escalate(&self, mut row: TaskRow, class: FailureClass, reason: String) -> Result<RecoveryAction, StoreError> {
        row.data.recovery_escalated = true;
        let encoded = encode(&row.data)?;
        self.c
            .execute("UPDATE tasks SET data = ?2, updated_at = ?3 WHERE id = ?1", params![row.id, encoded, self.now])
            .ctx("escalate a paused task")?;
        Ok(RecoveryAction::Escalated { task: row.id, class, reason })
    }

    /// Requeues the task in place with its counters reset, and with its done-test as `packet` has it.
    fn hand_out_again(
        &self,
        mut row: TaskRow,
        class: FailureClass,
        packet: DoneTestCheck,
    ) -> Result<RecoveryAction, StoreError> {
        let from = std::mem::replace(&mut row.data.done_test, packet.command);
        start_anew(&mut row.data);
        row.data.worked_by = self.who_worked_on(&row.id)?;
        let next_state = if self.waits_for_others(&row.id)? { TaskState::Waiting } else { TaskState::Ready };
        let encoded = encode(&row.data)?;
        self.c
            .execute(
                "UPDATE tasks SET state = ?2, owner = NULL, data = ?3, updated_at = ?4 WHERE id = ?1",
                params![row.id, next_state, encoded, self.now],
            )
            .ctx("recover a paused task")?;
        crate::claims::refresh_active(self.c, &row.id, &row.data, &row.kind, self.policy)?;
        Ok(if packet.normalized_from.is_some() {
            RecoveryAction::Normalized { task: row.id, from, to: row.data.done_test }
        } else {
            RecoveryAction::Reissued { task: row.id, class, attempts: row.data.auto_reissues }
        })
    }

    fn who_worked_on(&self, id: &str) -> Result<Vec<String>, StoreError> {
        query_all(
            self.c,
            "SELECT DISTINCT agent_id FROM agent_sessions WHERE task_id = ?1 ORDER BY agent_id",
            [id],
            |r| r.get(0),
            ("prepare who worked on a task", "list who worked on a task"),
        )
    }

    fn waits_for_others(&self, id: &str) -> Result<bool, StoreError> {
        let open_deps: i64 = query_value(
            self.c,
            "SELECT COUNT(*) FROM task_deps d JOIN tasks t ON t.id = d.depends_on
             WHERE d.task_id = ?1 AND t.state <> 'merged'",
            [id],
            |r| r.get(0),
            "count open dependencies of a recovered task",
        )?;
        Ok(open_deps > 0)
    }
}

/// Why the task was paused: what is recorded of it, else what its packet shows.
fn class_of(row: &TaskRow, packet: &DoneTestCheck) -> FailureClass {
    let recorded = row.data.last_failure.as_ref().or(row.data.held_for.last()).map(|f| f.class);
    recorded.unwrap_or_else(|| {
        if row.kind == "build" && (!packet.problems.is_empty() || packet.normalized_from.is_some()) {
            FailureClass::Environment
        } else {
            FailureClass::Unknown
        }
    })
}

/// Counts one more reissue, and clears what was held against the task before.
fn start_anew(data: &mut TaskData) {
    data.auto_reissues = data.auto_reissues.saturating_add(1);
    data.send_backs = 0;
    data.conflict_send_backs = 0;
    data.last_failure = None;
    data.paused_at = None;
    data.repair_pending = false;
    data.recovery_escalated = false;
}
