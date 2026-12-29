//! Changing what a task says, without losing what was done on it.

mod change;
mod deps;

use super::claim::refresh_ready;
use super::halt::{Halt, answer};
use super::lease::read_lease_row;
use super::{TASK_COLS, TaskData, TaskRow, encode, task_from_row};
use crate::lease::LeasePolicy;
use crate::query::{query_all, query_one};
use crate::{Sql, Store, StoreError, TaskState, now_ms};
use rusqlite::{Connection, params};

/// An in-place task packet amendment (used for repair/normalization without replace churn).
/// Lease fields are validated and bump `lease_rev`; `deps` are validated for existence and
/// cycles; `reset_send_backs`/`clear_failure` reset the failure counters/record; `requeue` moves
/// a paused/sent-back/ready/waiting task back to Ready (or Waiting when dependencies are open).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskAmend {
    pub title: Option<String>,
    pub description: Option<String>,
    pub contract: Option<String>,
    pub done_test: Option<String>,
    pub files: Option<Vec<String>>,
    pub reads: Option<Vec<String>>,
    pub exclusive: Option<Vec<String>>,
    pub deps: Option<Vec<String>>,
    pub priority: Option<String>,
    pub reset_send_backs: bool,
    pub clear_failure: bool,
    pub requeue: bool,
}

/// Why a task packet amendment was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AmendProblem {
    #[error("there is no task {0} in this run")]
    NotFound(String),
    #[error("task {task} is {state}; only ready, waiting, sent-back or paused tasks can be amended in place")]
    State { task: String, state: String },
    #[error("task {task} is at lease revision {current}, not {given}")]
    StaleRev { task: String, given: u64, current: u64 },
    #[error("{0}")]
    Invalid(String),
    #[error("task {task:?} depends on {dep:?}, which is not a task of this run")]
    UnknownDep { task: String, dep: String },
    #[error("task {task:?} depends on {dep:?}, which was replaced by other tasks")]
    ReplacedDep { task: String, dep: String },
    #[error("the dependencies of {0:?} would form a cycle")]
    Cycle(String),
}

impl Store {
    /// Amends a task's packet in place (no new row): title/description/contract/done_test/files/
    /// reads/exclusive/deps/priority, with compare-and-set on `lease_rev` when given. Allowed
    /// for `Ready`, `Waiting`, `SentBack` and `Paused` tasks (never `Running`, `Gate`, `Merged`
    /// or `Replaced`). Lease field changes bump `lease_rev`; dependencies are checked for
    /// existence, replacement and cycles; `requeue` moves the task back to `Ready`/`Waiting`,
    /// clears its repair/failure state and resets its send-back counters. Refusals write nothing.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn amend_task(
        &self,
        run_id: i64,
        id: &str,
        expected_rev: Option<u64>,
        amend: &TaskAmend,
        policy: LeasePolicy,
    ) -> Result<Result<TaskRow, AmendProblem>, StoreError> {
        let (id, amend) = (id.to_owned(), amend.clone());
        self.db
            .write(move |c| {
                answer(Packet::read(c, run_id, &id, expected_rev).and_then(|packet| packet.amend(c, &amend, policy)))
            })
            .await
    }
}

/// A task as an amendment finds it, and then as the amendment leaves it.
struct Packet {
    id: String,
    run_id: i64,
    kind: String,
    state: TaskState,
    title: String,
    data: TaskData,
}

impl Packet {
    /// Refused when the task is not one of the run, may not be amended now, or is at another
    /// lease revision than the one expected.
    fn read(c: &Connection, run_id: i64, id: &str, expected_rev: Option<u64>) -> Result<Self, Halt<AmendProblem>> {
        let row = read_lease_row(c, id)?.filter(|(_, task_run, _, _)| *task_run == run_id);
        let Some((kind, _, state, raw)) = row else {
            return Err(Halt::Refused(AmendProblem::NotFound(id.to_owned())));
        };
        if !matches!(state, TaskState::Ready | TaskState::Waiting | TaskState::SentBack | TaskState::Paused) {
            return Err(Halt::Refused(AmendProblem::State { task: id.to_owned(), state: state.as_str().to_owned() }));
        }
        let data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
        if let Some(given) = expected_rev
            && data.lease_rev != given
        {
            return Err(Halt::Refused(AmendProblem::StaleRev { task: id.to_owned(), given, current: data.lease_rev }));
        }
        let title = query_one(
            c,
            "SELECT title FROM tasks WHERE id = ?1",
            [id],
            |r| r.get::<_, String>(0),
            "read a task title for an amendment",
        )?
        .unwrap_or_default();
        Ok(Self { id: id.to_owned(), run_id, kind, state, title, data })
    }

    /// Checks every change before it writes the first one, then writes them all.
    fn amend(mut self, c: &Connection, amend: &TaskAmend, policy: LeasePolicy) -> Result<TaskRow, Halt<AmendProblem>> {
        self.change(amend).map_err(Halt::Refused)?;
        if let Some(asked) = &amend.deps {
            let deps = self.allowed_deps(c, asked)?;
            self.replace_deps(c, &deps)?;
        }
        self.reset(amend);
        self.state = self.next_state(c, amend)?;
        self.write(c, amend, policy)?;
        refresh_ready(c, self.run_id)?;
        Ok(self.read_back(c)?)
    }

    /// Where the task goes: a requeued one is handed out again, and a ready one waits when it was
    /// given something to wait for.
    fn next_state(&self, c: &Connection, amend: &TaskAmend) -> Result<TaskState, StoreError> {
        let given_deps = amend.deps.is_some() && self.state == TaskState::Ready;
        if !amend.requeue && !given_deps {
            return Ok(self.state);
        }
        Ok(if self.waits_for_others(c)? { TaskState::Waiting } else { TaskState::Ready })
    }

    /// Writes the task, and its claim with it: a requeued task has no owner and holds nothing.
    fn write(&self, c: &Connection, amend: &TaskAmend, policy: LeasePolicy) -> Result<(), StoreError> {
        let Self { id, title, state, data, .. } = self;
        let clear_owner = amend.requeue;
        let encoded = encode(data)?;
        let now = now_ms();
        if let Some(priority) = &amend.priority {
            c.execute(
                "UPDATE tasks SET title = ?2, priority = ?3, state = ?4, owner = CASE WHEN ?5 THEN NULL ELSE owner END,
                     data = ?6, updated_at = ?7 WHERE id = ?1",
                params![id, title, priority, state, clear_owner, encoded, now],
            )
        } else {
            c.execute(
                "UPDATE tasks SET title = ?2, state = ?3, owner = CASE WHEN ?4 THEN NULL ELSE owner END,
                     data = ?5, updated_at = ?6 WHERE id = ?1",
                params![id, title, state, clear_owner, encoded, now],
            )
        }
        .ctx("amend a task")?;
        if clear_owner {
            crate::claims::deactivate(c, id, now)
        } else {
            crate::claims::refresh_active(c, id, data, &self.kind, policy)
        }
    }

    fn read_back(&self, c: &Connection) -> Result<TaskRow, StoreError> {
        let mut row = query_one(
            c,
            &format!("SELECT {TASK_COLS} FROM tasks WHERE id = ?1 AND run_id = ?2"),
            params![self.id, self.run_id],
            task_from_row,
            "read an amended task",
        )?
        .ok_or(StoreError::Refused("the amended task disappeared"))?;
        row.deps = query_all(
            c,
            "SELECT depends_on FROM task_deps WHERE task_id = ?1 ORDER BY depends_on",
            [&self.id],
            |r| r.get(0),
            ("prepare amended deps", "read amended deps"),
        )?;
        Ok(row)
    }
}
