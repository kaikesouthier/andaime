//! Who and what works on an outcome: its tasks in a run, and their agents.

use crate::query::{query_all, query_one};
use crate::tasks::{TASK_COLS, task_from_row};
use crate::{Store, StoreError, TaskRow};
use rusqlite::{Connection, params};
use std::collections::HashMap;

impl Store {
    /// Who worked on the tasks of an outcome in a run: each task's id with an agent, once.
    ///
    /// # Errors
    /// The read failed.
    pub async fn outcome_agents(&self, run_id: i64, outcome: &str) -> Result<Vec<(String, String)>, StoreError> {
        let outcome = outcome.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT DISTINCT task_id, agent_id FROM agent_sessions
                     WHERE task_id IN (SELECT id FROM tasks WHERE outcome = ?1 AND run_id = ?2)
                     ORDER BY task_id, agent_id",
                    params![outcome, run_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare an outcome's agents", "list an outcome's agents"),
                )
            })
            .await
    }

    /// The tasks of a run that work on outcomes, by outcome, each list as [`Store::outcome_tasks`].
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn tasks_by_outcome(&self, run_id: i64) -> Result<HashMap<String, Vec<TaskRow>>, StoreError> {
        let all = self
            .db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {TASK_COLS}, outcome FROM tasks WHERE outcome IS NOT NULL AND run_id = ?1 ORDER BY seq"
                    ),
                    [run_id],
                    |r| Ok((r.get::<_, String>("outcome")?, task_from_row(r)?)),
                    ("prepare the outcomes' tasks", "list the outcomes' tasks"),
                )
            })
            .await?;
        let mut by: HashMap<String, Vec<TaskRow>> = HashMap::new();
        for (outcome, task) in all {
            by.entry(outcome).or_default().push(task);
        }
        Ok(by)
    }

    /// The tasks of a run that work on an outcome, oldest first, without their dependencies.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn outcome_tasks(&self, run_id: i64, outcome: &str) -> Result<Vec<TaskRow>, StoreError> {
        let outcome = outcome.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {TASK_COLS} FROM tasks WHERE outcome = ?1 AND run_id = ?2 ORDER BY seq"),
                    params![outcome, run_id],
                    task_from_row,
                    ("prepare an outcome's tasks", "list an outcome's tasks"),
                )
            })
            .await
    }
}

/// The outcome the tasks a batch replaces work on, if any.
pub(crate) fn outcome_of(c: &Connection, tasks: &[String]) -> Result<Option<String>, StoreError> {
    for id in tasks {
        let found: Option<Option<String>> =
            query_one(c, "SELECT outcome FROM tasks WHERE id = ?1", [id], |r| r.get(0), "read a task's outcome")?;
        if let Some(outcome) = found.flatten() {
            return Ok(Some(outcome));
        }
    }
    Ok(None)
}
