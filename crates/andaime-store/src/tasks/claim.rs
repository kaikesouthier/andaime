//! Who holds a task: an agent takes it, gives it back, or is gone.

use super::{TaskData, encode};
use crate::query::query_all;
use crate::{Sql, Store, StoreError, now_ms};
use rusqlite::params;

/// Puts a task `owner` has running back in the queue, without an owner, in the same
/// statement that checks it. Returns whether it did. Its active claim is released in the same
/// write.
pub(crate) fn release(c: &rusqlite::Connection, task: &str, owner: &str) -> Result<bool, StoreError> {
    let now = now_ms();
    let n = c
        .execute(
            "UPDATE tasks SET state = 'ready', owner = NULL, updated_at = ?3
             WHERE id = ?1 AND owner = ?2 AND state = 'running'",
            params![task, owner, now],
        )
        .ctx("release a task")?;
    if n == 1 {
        crate::claims::deactivate(c, task, now)?;
    }
    Ok(n == 1)
}

/// Makes ready every waiting task of the run whose dependencies are all merged. Returns them.
/// Shared by the task graph and the merge gate.
pub(crate) fn refresh_ready(c: &rusqlite::Connection, run_id: i64) -> Result<Vec<String>, StoreError> {
    query_all(
        c,
        "UPDATE tasks SET state = 'ready', updated_at = ?2 WHERE run_id = ?1 AND state = 'waiting'
         AND NOT EXISTS (SELECT 1 FROM task_deps d JOIN tasks t ON t.id = d.depends_on
                         WHERE d.task_id = tasks.id AND t.state <> 'merged')
         RETURNING id",
        params![run_id, now_ms()],
        |r| r.get(0),
        ("prepare ready tasks", "mark tasks ready"),
    )
}

impl Store {
    /// Gives a ready (or sent back) task to `agent`, if it still is: two dispatchers never
    /// give one task twice. Returns whether it did.
    ///
    /// # Errors
    /// The write failed.
    pub async fn claim_task(&self, id: &str, agent: &str, data: TaskData) -> Result<bool, StoreError> {
        let (id, agent) = (id.to_owned(), agent.to_owned());
        let data = encode(&data)?;
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE tasks SET state = 'running', owner = ?2, data = ?3, updated_at = ?4
                         WHERE id = ?1 AND state IN ('ready', 'sent_back')",
                        params![id, agent, data, now_ms()],
                    )
                    .ctx("claim a task")?;
                Ok(n == 1)
            })
            .await
    }

    /// Puts a task `owner` has running back in the queue, without an owner. A task that moved
    /// on (another owner, or no longer running) is left alone. Returns whether it went back.
    ///
    /// # Errors
    /// The write failed.
    pub async fn release_task(&self, id: &str, owner: &str) -> Result<bool, StoreError> {
        let (id, owner) = (id.to_owned(), owner.to_owned());
        self.db.write(move |c| release(c, &id, &owner)).await
    }

    /// Puts every running task of the run that no agent holds (its owner is gone, or its
    /// owner's task is another one) back in the queue, without an owner. Returns their ids.
    /// Their active claims are released in the same write.
    ///
    /// # Errors
    /// The write failed.
    pub async fn release_unheld_tasks(&self, run_id: i64) -> Result<Vec<String>, StoreError> {
        self.db
            .write(move |c| {
                let now = now_ms();
                let ids: Vec<String> = query_all(
                    c,
                    "UPDATE tasks SET state = 'ready', owner = NULL, updated_at = ?2
                     WHERE run_id = ?1 AND state = 'running'
                       AND (owner IS NULL OR NOT EXISTS (
                           SELECT 1 FROM agents a WHERE a.id = tasks.owner AND a.task_id = tasks.id))
                     RETURNING id",
                    params![run_id, now],
                    |r| r.get(0),
                    ("prepare unheld tasks", "release unheld running tasks"),
                )?;
                for id in &ids {
                    crate::claims::deactivate(c, id, now)?;
                }
                Ok(ids)
            })
            .await
    }
}

#[cfg(test)]
#[path = "claim_tests.rs"]
mod tests;
