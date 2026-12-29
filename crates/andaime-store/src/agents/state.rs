//! What an agent does now, on which worker and for which cluster.

use crate::{AgentState, Sql, Store, StoreError, now_ms};
use rusqlite::{Connection, params};
use serde_json::Value;

/// For an update of `agents` with the task as `?2`: what an agent told of one task does not stand beside another.
pub(crate) const NEW_WORK: &str = "data = CASE WHEN ?2 IS NULL OR json_extract(data, '$.status.task') = ?2
     THEN data ELSE json_remove(data, '$.status') END";

/// For an update of `agents` that sets the state to `?2` and the reason to `?3`: when it was paused for that reason.
/// `updated_at` moves with all kinds of things meanwhile, and whoever counts by the clock of a process starts anew
/// with each restart.
const PAUSED_AT: &str = "data = CASE WHEN ?2 = 'paused' AND (state <> 'paused' OR paused_reason <> ?3)
     THEN json_set(data, '$.paused_at', ?4) ELSE data END";

fn set_activity(c: &Connection, id: &str, state: AgentState, doing: &str) -> Result<(), StoreError> {
    c.execute(
        "UPDATE agents SET state = ?2, doing = ?3, updated_at = ?4 WHERE id = ?1 AND state NOT IN (?5, ?6)",
        params![id, state, doing, now_ms(), AgentState::Paused, AgentState::Stopped],
    )
    .ctx("set an agent's activity")
    .map(drop)
}

impl Store {
    /// Sets what the agent is doing now. A held agent (paused or stopped) stays held: what its
    /// session does while it winds down does not undo the hold; [`Store::set_agent_hold`] does.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_agent_activity(&self, id: &str, state: AgentState, doing: &str) -> Result<(), StoreError> {
        let (id, doing) = (id.to_owned(), doing.to_owned());
        self.db.write(move |c| set_activity(c, &id, state, &doing)).await
    }

    /// As [`Store::set_agent_activity`], for a session that goes on meanwhile: the write is queued,
    /// before any that is asked for later, and `done` hears on the store's own thread what came of
    /// it. An agent changes what it does three times a turn, and nothing it does next depends on
    /// that being on the disk.
    ///
    /// # Errors
    /// The store is closed.
    pub async fn note_agent_activity(
        &self,
        id: &str,
        state: AgentState,
        doing: &str,
        done: impl FnOnce(Result<(), StoreError>) + Send + 'static,
    ) -> Result<(), StoreError> {
        let (id, doing) = (id.to_owned(), doing.to_owned());
        self.db.post(move |c| set_activity(c, &id, state, &doing), done).await
    }

    /// Pauses (or stops) an agent with a reason, or brings it back to idle.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_agent_hold(&self, id: &str, state: AgentState, reason: &str) -> Result<(), StoreError> {
        let (id, reason) = (id.to_owned(), reason.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    &format!(
                        "UPDATE agents SET state = ?2, paused_reason = ?3, doing = '', updated_at = ?4, {PAUSED_AT}
                         WHERE id = ?1"
                    ),
                    params![id, state, reason, now_ms()],
                )
                .ctx("hold an agent")
                .map(drop)
            })
            .await
    }

    /// Gives an agent a task (or none) and the worker it works on. What it told of another task goes.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_agent_work(
        &self,
        id: &str,
        task_id: Option<&str>,
        worker_id: Option<&str>,
    ) -> Result<(), StoreError> {
        let (id, task, worker) = (id.to_owned(), task_id.map(str::to_owned), worker_id.map(str::to_owned));
        self.db
            .write(move |c| {
                c.execute(
                    &format!(
                        "UPDATE agents SET task_id = ?2, worker_id = COALESCE(?3, worker_id), updated_at = ?4,
                         {NEW_WORK} WHERE id = ?1"
                    ),
                    params![id, task, worker, now_ms()],
                )
                .ctx("set an agent's work")
                .map(drop)
            })
            .await
    }

    /// Takes an agent without a task off its worker, so nothing is handed to it there: no
    /// worker can run it now. Returns whether it had a worker and no task.
    ///
    /// # Errors
    /// The write failed.
    pub async fn unplace_agent(&self, id: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET worker_id = NULL, updated_at = ?2
                     WHERE id = ?1 AND task_id IS NULL AND worker_id IS NOT NULL",
                    params![id, now_ms()],
                )
                .ctx("take an agent off its worker")
                .map(|n| n == 1)
            })
            .await
    }

    /// Moves an agent that is idle (no task, no session, not held) to another cluster, updating
    /// its cluster and role and clearing its stored checkout paths. Returns whether it moved.
    /// A held agent, or one whose row still names a task, is never moved.
    ///
    /// # Errors
    /// The write failed.
    pub async fn reassign_idle_agent(&self, id: &str, cluster: &str, role: &str) -> Result<bool, StoreError> {
        let (id, cluster, role) = (id.to_owned(), cluster.to_owned(), role.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET cluster = ?2, role = ?3, updated_at = ?4,
                         data = CASE WHEN json_valid(data) THEN json_remove(data, '$.workspaces') ELSE data END
                     WHERE id = ?1 AND state = ?5 AND task_id IS NULL",
                    params![id, cluster, role, now_ms(), AgentState::Idle],
                )
                .ctx("reassign an idle agent")
                .map(|n| n == 1)
            })
            .await
    }

    /// Sets one key of the agent's `data` (the status block, the layer sizes, the last call).
    ///
    /// # Errors
    /// The value cannot be encoded, or the write failed.
    pub async fn set_agent_data(&self, id: &str, key: &str, value: &Value) -> Result<(), StoreError> {
        let path = format!("$.{key}");
        let value = serde_json::to_string(value).map_err(|_| StoreError::Encode("agent data"))?;
        let id = id.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE agents SET data = json_set(data, ?2, json(?3)) WHERE id = ?1",
                    params![id, path, value],
                )
                .ctx("set agent data")
                .map(drop)
            })
            .await
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
