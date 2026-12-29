//! Taking a task out of the run that nobody needs any more.

use super::claim::refresh_ready;
use super::{TASK_COLS, TaskRow, task_from_row};
use crate::query::{query_all, query_one};
use crate::{Sql, Store, StoreError, TaskState, now_ms};
use rusqlite::params;

/// Why a task cannot be retired by the owner.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RetireProblem {
    #[error("{0} cannot be retired: {1}")]
    NotRetirable(String, String),
    #[error("{0} cannot be retired: the merge gate is checking it now ({1}); wait for the gate to finish first")]
    GateActive(String, String),
}

/// Why `id` cannot be retired from `run_id`, if it cannot: the same checks [`Store::retire_task_with`]
/// makes in its write transaction, for callers that must refuse before ending a live session. With
/// `force`, an active gate attempt is not a problem: the forced retirement supersedes it.
fn retire_problem(
    c: &rusqlite::Connection,
    run_id: i64,
    id: &str,
    force: bool,
) -> Result<Option<RetireProblem>, StoreError> {
    let state: Option<TaskState> = query_one(
        c,
        "SELECT state FROM tasks WHERE id = ?1 AND run_id = ?2",
        params![id, run_id],
        |r| r.get(0),
        "read the task to retire",
    )?;
    let why = match state {
        None => "it is not a task of this run".to_owned(),
        Some(TaskState::Merged) => "it is merged".to_owned(),
        Some(TaskState::Replaced) => "it is replaced".to_owned(),
        Some(state) => {
            let open_children: Vec<(String, TaskState)> = query_all(
                c,
                "SELECT id, state FROM tasks
                 WHERE run_id = ?1 AND json_valid(data) AND json_extract(data, '$.parent') = ?2
                   AND state NOT IN ('merged', 'replaced')
                 ORDER BY seq",
                params![run_id, id],
                |r| Ok((r.get(0)?, r.get(1)?)),
                ("prepare open helper children", "list open helper children"),
            )?;
            if !open_children.is_empty() {
                let list: Vec<String> = open_children.iter().map(|(child, state)| format!("{child} {state}")).collect();
                return Ok(Some(RetireProblem::NotRetirable(
                    id.to_owned(),
                    format!("it has open helper tasks ({})", list.join(", ")),
                )));
            }
            if state == TaskState::Gate && !force {
                let open_gates: Vec<i64> = query_all(
                    c,
                    "SELECT id FROM gate WHERE run_id = ?1 AND task_id = ?2 AND state IN ('queued', 'checking')
                     ORDER BY id DESC",
                    params![run_id, id],
                    |r| r.get(0),
                    ("prepare open gate entries for a retirement", "list open gate entries"),
                )?;
                for gate_id in open_gates {
                    let active: Option<(i64, String)> = query_one(
                        c,
                        "SELECT id, state FROM gate_attempt
                         WHERE gate_id = ?1 AND state IN ('running', 'ready', 'landing')
                         ORDER BY id DESC LIMIT 1",
                        [gate_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                        "read a gate entry's active attempt",
                    )?;
                    if let Some((attempt_id, attempt_state)) = active {
                        return Ok(Some(RetireProblem::GateActive(
                            id.to_owned(),
                            format!("attempt {attempt_id} of entry {gate_id} is {attempt_state}"),
                        )));
                    }
                }
            }
            return Ok(None);
        }
    };
    Ok(Some(RetireProblem::NotRetirable(id.to_owned(), why)))
}

impl Store {
    /// Whether `id` of `run_id` can be retired right now, and why not: the same checks
    /// [`Store::retire_task_with`] makes in its write transaction. Lets an owner handler refuse before
    /// stopping the task's live owner session. With `force`, a task in the gate with an active
    /// attempt is allowed: the forced retirement supersedes the attempt instead of refusing.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn retire_check_with(
        &self,
        run_id: i64,
        id: &str,
        force: bool,
    ) -> Result<Option<RetireProblem>, StoreError> {
        let id = id.to_owned();
        self.db.read(move |c| retire_problem(c, run_id, &id, force)).await
    }

    /// [`Store::retire_check_with`] without `force`: an active gate attempt refuses the retirement.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn retire_check(&self, run_id: i64, id: &str) -> Result<Option<RetireProblem>, StoreError> {
        self.retire_check_with(run_id, id, false).await
    }

    /// Retires one task of `run_id` by owner request, in one write transaction. Unknown tasks,
    /// merged or replaced tasks and tasks with open helper children are refused; a task in the
    /// gate whose entry has an active attempt is refused too unless `force` is true, leaving the
    /// live attempt alone. A queued gate entry is withdrawn as `sent_back` with the owner's
    /// reason; the task's dependents stop waiting on it and become ready when nothing else
    /// blocks them; the task becomes `replaced` with no owner and its active claim is
    /// deactivated. Task data, history and gate attempts are kept.
    ///
    /// # Errors
    /// The write failed. A refused retirement is `Ok(Err(RetireProblem))` with nothing written.
    pub async fn retire_task(
        &self,
        run_id: i64,
        id: &str,
        reason: &str,
    ) -> Result<Result<TaskRow, RetireProblem>, StoreError> {
        self.retire_task_with(run_id, id, reason, false).await
    }

    /// [`Store::retire_task`] with the owner's `force` option. With `force`, a task in the gate
    /// whose open entry has active attempts is retired in the same transaction: every open entry
    /// is withdrawn as `sent_back`, and each active attempt (`running`, `ready`, `landing`) of
    /// those entries becomes terminal `superseded` with cause `retired`, the owner's reason in
    /// its reason, `ended_at` set and `dir_clean = 0` so the existing cleanup picks its checkout
    /// up later. Attempt history is never deleted; the caller is responsible for abandoning the
    /// attempts' workers' execs and deleting their gate branches under the landing lock.
    ///
    /// # Errors
    /// The write failed. A refused retirement is `Ok(Err(RetireProblem))` with nothing written.
    pub async fn retire_task_with(
        &self,
        run_id: i64,
        id: &str,
        reason: &str,
        force: bool,
    ) -> Result<Result<TaskRow, RetireProblem>, StoreError> {
        let (id, reason) = (id.to_owned(), reason.trim().to_owned());
        self.db
            .write(move |c| {
                if let Some(problem) = retire_problem(c, run_id, &id, force)? {
                    return Ok(Err(problem));
                }
                let state: TaskState = query_one(
                    c,
                    "SELECT state FROM tasks WHERE id = ?1 AND run_id = ?2",
                    params![id, run_id],
                    |r| r.get(0),
                    "read the task to retire",
                )?
                .ok_or(StoreError::Refused("the task to retire disappeared"))?;
                let now = now_ms();
                if state == TaskState::Gate {
                    let gate_reason = if reason.is_empty() {
                        "retired by owner".to_owned()
                    } else {
                        format!("retired by owner: {reason}")
                    };
                    let open_gates: Vec<i64> = query_all(
                        c,
                        "SELECT id FROM gate WHERE run_id = ?1 AND task_id = ?2 AND state IN ('queued', 'checking')
                         ORDER BY id",
                        params![run_id, id],
                        |r| r.get(0),
                        ("prepare open gate entries for a retirement", "list open gate entries"),
                    )?;
                    for gate_id in open_gates {
                        if force {
                            c.execute(
                                "UPDATE gate_attempt
                                 SET state = 'superseded', cause = 'retired', reason = ?2,
                                     ended_at = ?3, dir_clean = 0
                                 WHERE gate_id = ?1 AND state IN ('running', 'ready', 'landing')",
                                params![gate_id, gate_reason, now],
                            )
                            .ctx("supersede an active gate attempt for a retirement")?;
                        }
                        c.execute(
                            "UPDATE gate SET state = 'sent_back', reason = ?2,
                                 started_at = COALESCE(started_at, ?3), done_at = ?3
                             WHERE id = ?1 AND state IN ('queued', 'checking')",
                            params![gate_id, gate_reason, now],
                        )
                        .ctx("withdraw a retired task's gate entry")?;
                        c.execute("DELETE FROM meta WHERE key = ?1", [format!("gate_progress.{gate_id}")])
                            .ctx("drop retired gate progress")?;
                    }
                }
                c.execute("DELETE FROM task_deps WHERE depends_on = ?1", [&id])
                    .ctx("unlink a retired task's dependents")?;
                c.execute(
                    "UPDATE tasks SET state = 'replaced', owner = NULL, updated_at = ?2 WHERE id = ?1 AND run_id = ?3",
                    params![id, now, run_id],
                )
                .ctx("retire a task")?;
                crate::claims::deactivate(c, &id, now)?;
                refresh_ready(c, run_id)?;
                let mut row = query_one(
                    c,
                    &format!("SELECT {TASK_COLS} FROM tasks WHERE id = ?1 AND run_id = ?2"),
                    params![id, run_id],
                    task_from_row,
                    "read a retired task",
                )?
                .ok_or(StoreError::Refused("the retired task disappeared"))?;
                row.deps = query_all(
                    c,
                    "SELECT depends_on FROM task_deps WHERE task_id = ?1 ORDER BY depends_on",
                    [&id],
                    |r| r.get(0),
                    ("prepare deps", "read deps"),
                )?;
                Ok(Ok(row))
            })
            .await
    }

    /// Retires a task that nobody works on, for the planner and the overseer, and returns the owner
    /// it had. What [`Self::retire_task`] refuses is refused here too, and so are a task its agent
    /// works on, one in the gate, and one that open tasks wait for. A running task whose agent is
    /// paused or stopped is not worked on. One transaction checks and retires, so
    /// the dispatcher cannot hand the task out in between.
    ///
    /// # Errors
    /// The write failed. A refused retirement is `Ok(Err(RetireProblem))` with nothing written.
    pub async fn retire_unused_task(
        &self,
        run_id: i64,
        id: &str,
    ) -> Result<Result<Option<String>, RetireProblem>, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                if let Some(problem) = retire_problem(c, run_id, &id, false)? {
                    return Ok(Err(problem));
                }
                let (state, owner): (TaskState, Option<String>) = query_one(
                    c,
                    "SELECT state, owner FROM tasks WHERE id = ?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "read the task to retire",
                )?
                .ok_or(StoreError::Refused("the task to retire disappeared"))?;
                let waiting: Vec<String> = query_all(
                    c,
                    "SELECT id FROM tasks WHERE state NOT IN ('merged', 'replaced')
                       AND (id IN (SELECT task_id FROM task_deps WHERE depends_on = ?1)
                            OR id = (SELECT json_extract(data, '$.parent') FROM tasks WHERE id = ?1))
                     ORDER BY seq",
                    [&id],
                    |r| r.get(0),
                    ("prepare the waiting tasks", "list the waiting tasks"),
                )?;
                let held: bool = query_one(
                    c,
                    "SELECT EXISTS (SELECT 1 FROM agents WHERE id = ?1 AND state IN ('paused', 'stopped'))",
                    [&owner],
                    |r| r.get(0),
                    "read the agent of the task to retire",
                )?
                .unwrap_or(false);
                let why = match state {
                    TaskState::Running if !held => "an agent is working on it".to_owned(),
                    TaskState::Gate => "its work is in the merge gate".to_owned(),
                    _ if !waiting.is_empty() => format!("other tasks wait for it ({})", waiting.join(", ")),
                    _ => {
                        let now = now_ms();
                        c.execute(
                            "UPDATE tasks SET state = 'replaced', owner = NULL, updated_at = ?2 WHERE id = ?1",
                            params![id, now],
                        )
                        .ctx("retire a task")?;
                        crate::claims::deactivate(c, &id, now)?;
                        return Ok(Ok(owner));
                    }
                };
                Ok(Err(RetireProblem::NotRetirable(id, why)))
            })
            .await
    }
}

#[cfg(test)]
#[path = "retire_tests.rs"]
mod tests;
