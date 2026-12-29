//! Agents, their sessions and messages, and the bad turns they threw away.
//!
//! An agent is a row; its work is a series of sessions (one per task, plan or review), and a
//! session is its messages in order. A session's message is stored before the agent goes on,
//! so an agent resumes from these rows after any stop.

mod bad_turns;
mod create;
mod sessions;
pub(crate) mod state;
#[cfg(test)]
mod testkit;
mod workers;

pub use bad_turns::BadTurnCount;
pub use sessions::{OutOfTurns, SessionRows, SessionTail};
pub use workers::AgentsOn;

use crate::query::{query_all, query_one};
use crate::{AgentOrigin, AgentState, Store, StoreError, json_column};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The paused_reason of an extra retired by the dynamic pool. Watch auto-retry only scans
/// `Paused`, and resume_all skips `Stopped`, so this hold is inert until re-activated.
pub const POOL_RETIRED_REASON: &str = "pool: retired";

/// One agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentRow {
    pub id: String,
    pub run_id: i64,
    pub cluster: String,
    pub role: String,
    pub state: AgentState,
    pub updated_at: i64,
    pub worker_id: Option<String>,
    pub task_id: Option<String>,
    pub doing: String,
    pub turns: u32,
    /// The latest session number; 0 before the first.
    pub session: u32,
    pub paused_reason: String,
    /// What else the panel shows: the status block, the layer sizes, the last call.
    pub data: Value,
    /// Who may retire this row: the configured floor, the dynamic pool or the owner.
    pub origin: AgentOrigin,
}

impl AgentRow {
    /// Whether the dynamic pool retired this row: an extra stopped with the pool's reason.
    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.origin == AgentOrigin::Extra
            && self.state == AgentState::Stopped
            && self.paused_reason == POOL_RETIRED_REASON
    }

    /// Since when it is paused for the reason it has now.
    #[must_use]
    pub fn paused_at(&self) -> Option<i64> {
        self.data.get("paused_at").and_then(Value::as_i64).filter(|_| self.state == AgentState::Paused)
    }

    /// What it told last of its work, unless that is about another task than the one it has now.
    ///
    /// Older versions kept no task with it: such a report may be about any.
    #[must_use]
    pub fn told(&self) -> Option<&Value> {
        let told = self.data.get("status").filter(|v| !v.is_null())?;
        let of_now = |task: &String| told.get("task").and_then(Value::as_str) == Some(task);
        self.task_id.as_ref().is_none_or(of_now).then_some(told)
    }
}

/// An agent to create, or to move into a new run.
#[derive(Clone, Debug)]
pub struct NewAgent {
    pub id: String,
    pub run_id: i64,
    pub cluster: String,
    pub role: String,
}

const AGENT_COLS: &str = "id, run_id, cluster, role, state, updated_at, worker_id, task_id, doing, turns, session, paused_reason, data, origin";

fn agent_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentRow> {
    Ok(AgentRow {
        id: r.get(0)?,
        run_id: r.get(1)?,
        cluster: r.get(2)?,
        role: r.get(3)?,
        state: r.get(4)?,
        updated_at: r.get(5)?,
        worker_id: r.get(6)?,
        task_id: r.get(7)?,
        doing: r.get(8)?,
        turns: r.get(9)?,
        session: r.get(10)?,
        paused_reason: r.get(11)?,
        data: json_column(r, 12)?,
        origin: r.get(13)?,
    })
}

impl Store {
    /// The run's agents.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn agents(&self, run_id: i64) -> Result<Vec<AgentRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {AGENT_COLS} FROM agents WHERE run_id = ?1 ORDER BY id"),
                    [run_id],
                    agent_from_row,
                    ("prepare agents", "list agents"),
                )
            })
            .await
    }

    /// The run's agents without what they do and their `data`, each with what its task is called
    /// (empty without one): for a drawing of all of them, again and again.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn agents_in_short(&self, run_id: i64) -> Result<Vec<(AgentRow, String)>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT a.id, a.run_id, a.cluster, a.role, a.state, a.updated_at, a.worker_id, a.task_id, '',
                            a.turns, a.session, a.paused_reason, 'null', a.origin, coalesce(t.title, '')
                     FROM agents a LEFT JOIN tasks t ON t.id = a.task_id WHERE a.run_id = ?1 ORDER BY a.id",
                    [run_id],
                    |r| Ok((agent_from_row(r)?, r.get(14)?)),
                    ("prepare agents in short", "list agents in short"),
                )
            })
            .await
    }

    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn agent(&self, id: &str) -> Result<Option<AgentRow>, StoreError> {
        let id = id.to_owned();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {AGENT_COLS} FROM agents WHERE id = ?1"),
                    [id],
                    agent_from_row,
                    "read an agent",
                )
            })
            .await
    }
}
