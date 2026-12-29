//! Execs: tool calls sent to workers. The id is the idempotency key: a worker runs it at most
//! once, and the controller stores at most one result for it.

mod create;
mod looks;
mod progress;
mod session;

pub use create::{NewExec, OTHER_CALL, valid_exec_id};
pub use looks::{LookRow, ShownLook, turned_away};
pub use progress::Abandoned;
pub use session::SessionCall;

use crate::query::{query_all, query_one, query_value};
use crate::{ExecState, Store, StoreError, json_column};
use andaime_core::ToolOutput;
use andaime_proto::Sandbox;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExecRow {
    pub id: String,
    pub worker_id: String,
    pub tool: String,
    pub input: Value,
    pub cwd: Option<String>,
    pub timeout_secs: u32,
    pub state: ExecState,
    pub requested_by: String,
    pub created_at: i64,
    pub sent_at: Option<i64>,
    pub done_at: Option<i64>,
    pub duration_ms: Option<u64>,
    pub output: Option<ToolOutput>,
    /// The agent's sandbox it runs in, sent with it every time it goes out. `None`: it runs
    /// as the worker (the owner's and the merge gate's calls).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Sandbox>,
}

impl ExecRow {
    /// Queued or sent: no result yet.
    #[must_use]
    pub fn is_open(&self) -> bool {
        matches!(self.state, ExecState::Queued | ExecState::Sent)
    }

    /// Whether it is a call of that worker, tool and folder.
    #[must_use]
    pub fn is_of(&self, (worker, tool, cwd): (&str, &str, Option<&str>)) -> bool {
        self.worker_id == worker && self.tool == tool && self.cwd.as_deref() == cwd
    }
}

const EXEC_COLS: &str = "id, worker_id, tool, input, cwd, timeout_secs, state, requested_by, created_at, sent_at, \
                         done_at, duration_ms, output, sandbox";

/// A nullable JSON column, decoded.
fn optional_json<T: serde::de::DeserializeOwned>(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Option<T>> {
    let text: Option<String> = r.get(i)?;
    text.map(|text| {
        serde_json::from_str(&text)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e)))
    })
    .transpose()
}

fn exec_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ExecRow> {
    let output = optional_json(r, 12)?;
    Ok(ExecRow {
        id: r.get(0)?,
        worker_id: r.get(1)?,
        tool: r.get(2)?,
        input: json_column(r, 3)?,
        cwd: r.get(4)?,
        timeout_secs: r.get(5)?,
        state: r.get(6)?,
        requested_by: r.get(7)?,
        created_at: r.get(8)?,
        sent_at: r.get(9)?,
        done_at: r.get(10)?,
        duration_ms: r.get::<_, Option<i64>>(11)?.map(|d| u64::try_from(d).unwrap_or(0)),
        output,
        // A sandbox that cannot be read fails the read: the exec must never go out without it.
        sandbox: optional_json(r, 13)?,
    })
}

impl Store {
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn exec(&self, id: &str) -> Result<Option<ExecRow>, StoreError> {
        let id = id.to_owned();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {EXEC_COLS} FROM execs WHERE id = ?1"),
                    [id],
                    exec_from_row,
                    "read an exec",
                )
            })
            .await
    }

    /// A worker's open execs (queued or sent), oldest first: what to re-send after it reconnects.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn open_execs(&self, worker_id: &str) -> Result<Vec<ExecRow>, StoreError> {
        let w = worker_id.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {EXEC_COLS} FROM execs WHERE worker_id = ?1 AND state IN ('queued', 'sent')
                         ORDER BY created_at, rowid"
                    ),
                    [w],
                    exec_from_row,
                    ("prepare open execs", "list open execs"),
                )
            })
            .await
    }

    /// How many open execs (queued or sent) each worker has.
    ///
    /// # Errors
    /// The read failed.
    pub async fn open_exec_counts(&self) -> Result<HashMap<String, u32>, StoreError> {
        let counts = self
            .db
            .read(|c| {
                query_all(
                    c,
                    "SELECT worker_id, COUNT(*) FROM execs WHERE state IN ('queued', 'sent') GROUP BY worker_id",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare the open execs", "count the open execs"),
                )
            })
            .await?;
        Ok(counts.into_iter().collect())
    }

    /// Who has a call that is open (queued or sent): an agent, or a part of the machine.
    ///
    /// # Errors
    /// The read failed.
    pub async fn askers_of_open_execs(&self) -> Result<HashSet<String>, StoreError> {
        let askers = self
            .db
            .read(|c| {
                query_all(
                    c,
                    "SELECT DISTINCT requested_by FROM execs WHERE state IN ('queued', 'sent')",
                    [],
                    |r| r.get(0),
                    ("prepare who has open execs", "read who has open execs"),
                )
            })
            .await?;
        Ok(askers.into_iter().collect())
    }

    /// The run a call is of: the one that asked for it, else that of the agent it is of.
    ///
    /// # Errors
    /// The read failed.
    pub async fn run_of_exec(&self, id: &str) -> Result<Option<i64>, StoreError> {
        let id = id.to_owned();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "SELECT COALESCE(run_id, (SELECT a.run_id FROM agents a WHERE a.id = execs.requested_by))
                     FROM execs WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                    "read whose a call is",
                )
                .map(Option::flatten)
            })
            .await
    }

    /// How many calls were made since `since_ms`.
    ///
    /// # Errors
    /// The read failed.
    pub async fn exec_count(&self, since_ms: i64) -> Result<u32, StoreError> {
        let whose = self.whose();
        self.db
            .read(move |c| {
                query_value(
                    c,
                    &format!("SELECT COUNT(*) FROM execs WHERE created_at >= ?1{whose}"),
                    [since_ms],
                    |r| r.get(0),
                    "count the calls since a moment",
                )
            })
            .await
    }

    /// The latest execs, newest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn recent_execs(&self, limit: u32) -> Result<Vec<ExecRow>, StoreError> {
        let whose = self.whose();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {EXEC_COLS} FROM execs INDEXED BY execs_by_created WHERE TRUE{whose} ORDER BY created_at DESC, rowid DESC LIMIT ?1"
                    ),
                    [limit],
                    exec_from_row,
                    ("prepare recent execs", "list recent execs"),
                )
            })
            .await
    }
}

#[cfg(test)]
#[path = "execs_tests.rs"]
mod tests;
