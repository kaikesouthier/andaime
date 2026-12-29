//! The queue of the merge gate.

use super::{GateCheck, GateRow};
use crate::query::{query_all, query_one, query_value};
use crate::{GateState, Sql, Store, StoreError, json_column, now_ms};
use rusqlite::params;

pub(crate) const GATE_COLS: &str = "id, run_id, task_id, entered_at, started_at, done_at, state, checks, reason, commit_sha, \
     checks_commit_sha, checks_tree_sha";

pub(crate) fn gate_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<GateRow> {
    Ok(GateRow {
        id: r.get(0)?,
        run_id: r.get(1)?,
        task_id: r.get(2)?,
        entered_at: r.get(3)?,
        started_at: r.get(4)?,
        done_at: r.get(5)?,
        state: r.get(6)?,
        checks: json_column(r, 7)?,
        reason: r.get(8)?,
        commit_sha: r.get(9)?,
        checks_commit_sha: r.get(10)?,
        checks_tree_sha: r.get(11)?,
    })
}

/// Queues a gate entry for a task. Returns the entry's id.
pub(super) fn enter_gate(c: &rusqlite::Connection, run_id: i64, task: &str, now: i64) -> Result<i64, StoreError> {
    c.execute(
        "INSERT INTO gate (run_id, task_id, entered_at, state) VALUES (?1, ?2, ?3, 'queued')",
        params![run_id, task, now],
    )
    .ctx("enter the gate")?;
    Ok(c.last_insert_rowid())
}

impl Store {
    // ---- the merge gate -----------------------------------------------------------------------

    /// Puts a task in the gate's queue and the task in state `gate`.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_enter(&self, run_id: i64, task_id: &str) -> Result<i64, StoreError> {
        let task = task_id.to_owned();
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute("UPDATE tasks SET state = 'gate', updated_at = ?2 WHERE id = ?1", params![task, now])
                    .ctx("move a task to the gate")?;
                enter_gate(c, run_id, &task, now)
            })
            .await
    }

    /// The gate entry to work on: one that was checking when the controller stopped, else the
    /// oldest queued.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_next(&self, run_id: i64) -> Result<Option<GateRow>, StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!(
                        "SELECT {GATE_COLS} FROM gate WHERE run_id = ?1 AND state IN ('checking', 'queued')
                         ORDER BY state = 'queued', id LIMIT 1"
                    ),
                    [run_id],
                    gate_from_row,
                    "next gate entry",
                )
            })
            .await
    }

    /// Updates a gate entry's state, checks, reason and commit.
    ///
    /// # Errors
    /// The checks cannot be encoded, or the write failed.
    pub async fn gate_update(
        &self,
        id: i64,
        state: GateState,
        checks: &[GateCheck],
        reason: &str,
        commit: Option<&str>,
    ) -> Result<(), StoreError> {
        let checks = serde_json::to_string(checks).map_err(|_| StoreError::Encode("gate checks"))?;
        let (reason, commit) = (reason.to_owned(), commit.map(str::to_owned));
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "UPDATE gate SET state = ?2, checks = ?3, reason = ?4, commit_sha = COALESCE(?5, commit_sha),
                         started_at = CASE WHEN ?2 = 'checking' THEN COALESCE(started_at, ?6) ELSE started_at END,
                         done_at = CASE WHEN ?2 IN ('merged', 'sent_back') THEN ?6 ELSE done_at END
                     WHERE id = ?1",
                    params![id, state, checks, reason, commit, now],
                )
                .ctx("update a gate entry")
                .map(drop)
            })
            .await
    }

    /// The run's gate entries, newest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_rows(&self, run_id: i64, limit: u32) -> Result<Vec<GateRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {GATE_COLS} FROM gate WHERE run_id = ?1 ORDER BY id DESC LIMIT ?2"),
                    params![run_id, limit],
                    gate_from_row,
                    ("prepare gate rows", "list gate rows"),
                )
            })
            .await
    }

    /// Merged and sent-back entries since `since_ms`.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_counts(&self, run_id: i64, since_ms: i64) -> Result<(u32, u32), StoreError> {
        self.db
            .read(move |c| {
                query_value(
                    c,
                    "SELECT COALESCE(SUM(state = 'merged'), 0), COALESCE(SUM(state = 'sent_back'), 0) FROM gate
                     WHERE run_id = ?1 AND done_at >= ?2",
                    params![run_id, since_ms],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "count gate results",
                )
            })
            .await
    }
}
