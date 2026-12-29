//! Reading attempts and the entries they belong to: what waits, what runs, what ended.

use super::claim::next_attempt_no;
use super::{ATTEMPT_COLS, GateAttemptRow, attempt_from_row};
use crate::query::{query_all, query_one};
use crate::tasks::{GATE_COLS, gate_from_row};
use crate::{GateRow, Store, StoreError};
use rusqlite::params;

/// Every open gate entry of a run. The `+` keeps the order off `gate_by_run_id`: SQLite would
/// otherwise walk every entry the run ever had to save sorting the few open ones.
fn open_entries_sql() -> String {
    format!("SELECT {GATE_COLS} FROM gate WHERE run_id = ?1 AND state IN ('queued', 'checking') ORDER BY +id")
}

/// Open gate entries with no active attempt. The state is a plain condition as well as part of
/// the `OR`, because only a plain one can use `gate_by_run`; the `+` as in [`open_entries_sql`].
const WAITING_ENTRIES: &str =
    "SELECT g.id, g.run_id, g.task_id, g.entered_at, g.started_at, g.done_at, g.state, g.checks,
            g.reason, g.commit_sha, g.checks_commit_sha, g.checks_tree_sha
     FROM gate g
     WHERE g.run_id = ?1
       AND g.state IN ('queued', 'checking')
       AND (g.state = 'queued'
            OR NOT EXISTS (
                SELECT 1 FROM gate_attempt a
                WHERE a.gate_id = g.id AND a.state IN ('running', 'ready', 'landing')))
     ORDER BY +g.id";

impl Store {
    /// Every open gate entry of the run (`queued` or `checking`), oldest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_open_entries(&self, run_id: i64) -> Result<Vec<GateRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &open_entries_sql(),
                    [run_id],
                    gate_from_row,
                    ("prepare open gate entries", "list open gate entries"),
                )
            })
            .await
    }

    /// The gate entry with `id`, if it exists.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn gate_row(&self, id: i64) -> Result<Option<GateRow>, StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {GATE_COLS} FROM gate WHERE id = ?1"),
                    [id],
                    gate_from_row,
                    "read a gate entry",
                )
            })
            .await
    }

    /// Open gate entries with no active attempt: `queued` ones, or a `checking` one whose attempt
    /// ended (a crash after supersede, a legacy store). Oldest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_waiting_entries(&self, run_id: i64) -> Result<Vec<GateRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    WAITING_ENTRIES,
                    [run_id],
                    gate_from_row,
                    ("prepare waiting gate entries", "list waiting gate entries"),
                )
            })
            .await
    }

    /// The run's active attempts (`running`, `ready`, `landing`), oldest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn active_gate_attempts(&self, run_id: i64) -> Result<Vec<GateAttemptRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {ATTEMPT_COLS} FROM gate_attempt
                         WHERE run_id = ?1 AND state IN ('running', 'ready', 'landing') ORDER BY id"
                    ),
                    [run_id],
                    attempt_from_row,
                    ("prepare active gate attempts", "list active gate attempts"),
                )
            })
            .await
    }

    /// The active attempt of one gate entry, if any.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn active_gate_attempt_for(&self, gate_id: i64) -> Result<Option<GateAttemptRow>, StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!(
                        "SELECT {ATTEMPT_COLS} FROM gate_attempt
                         WHERE gate_id = ?1 AND state IN ('running', 'ready', 'landing') ORDER BY id DESC LIMIT 1"
                    ),
                    [gate_id],
                    attempt_from_row,
                    "read an entry's active attempt",
                )
            })
            .await
    }

    /// One attempt by id.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn gate_attempt(&self, id: i64) -> Result<Option<GateAttemptRow>, StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {ATTEMPT_COLS} FROM gate_attempt WHERE id = ?1"),
                    [id],
                    attempt_from_row,
                    "read a gate attempt",
                )
            })
            .await
    }

    /// One gate entry's attempt history, newest attempt first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_attempts(&self, gate_id: i64) -> Result<Vec<GateAttemptRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {ATTEMPT_COLS} FROM gate_attempt WHERE gate_id = ?1 ORDER BY attempt_no DESC, id DESC"
                    ),
                    [gate_id],
                    attempt_from_row,
                    ("prepare gate attempts", "list gate attempts"),
                )
            })
            .await
    }

    /// The tasks whose changes a check of the run failed on since `since`, each with what it said and
    /// when, the newest first. A check may have failed after an audit sent the change back. An older
    /// controller wrote `max_send_backs` for every held attempt.
    ///
    /// # Errors
    /// The read failed.
    pub async fn failed_gate_checks(
        &self,
        run_id: i64,
        since: i64,
        limit: u32,
    ) -> Result<Vec<(String, String, i64)>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT task_id, reason, ended_at FROM gate_attempt
                     WHERE run_id = ?1 AND ended_at >= ?2
                       AND (state IN ('sent_back', 'held') AND cause IN ('check', 'done_test', 'max_send_backs')
                            OR state IN ('sent_back', 'held') AND cause = 'audit' AND EXISTS (
                                 SELECT 1 FROM json_each(gate_attempt.checks) c
                                 WHERE json_extract(c.value, '$.state') = 'fail'
                                   AND json_extract(c.value, '$.name') <> 'audit')
                            OR state = 'superseded' AND cause = 'everybodys_tests')
                     ORDER BY id DESC LIMIT ?3",
                    params![run_id, since, limit],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    ("prepare failed gate checks", "list failed gate checks"),
                )
            })
            .await
    }

    /// Why auditors sent the work on a task of the run back, the oldest first.
    ///
    /// # Errors
    /// The read failed.
    pub async fn sent_back_by_auditors(&self, run_id: i64, task: &str) -> Result<Vec<String>, StoreError> {
        let task = task.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT reason FROM gate_attempt
                     WHERE run_id = ?1 AND state IN ('sent_back', 'held') AND cause = 'audit' AND task_id = ?2
                     ORDER BY id",
                    params![run_id, task],
                    |r| r.get(0),
                    ("prepare what auditors said", "list what auditors said"),
                )
            })
            .await
    }

    /// The entry's latest attempt, the source of counters for the next one.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn latest_gate_attempt(&self, gate_id: i64) -> Result<Option<GateAttemptRow>, StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!(
                        "SELECT {ATTEMPT_COLS} FROM gate_attempt WHERE gate_id = ?1 ORDER BY attempt_no DESC, id DESC LIMIT 1"
                    ),
                    [gate_id],
                    attempt_from_row,
                    "read the latest gate attempt",
                )
            })
            .await
    }

    /// Every attempt of the run, oldest first (for history and attempt metrics).
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_attempts_for_run(&self, run_id: i64) -> Result<Vec<GateAttemptRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {ATTEMPT_COLS} FROM gate_attempt WHERE run_id = ?1 ORDER BY id"),
                    [run_id],
                    attempt_from_row,
                    ("prepare a run's gate attempts", "list a run's gate attempts"),
                )
            })
            .await
    }

    /// The run's attempts that ended at or after `since` (ms), oldest first, each with when its
    /// gate entry entered the gate.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_attempts_ended_since(
        &self,
        run_id: i64,
        since: i64,
    ) -> Result<Vec<(GateAttemptRow, i64)>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {ATTEMPT_COLS},
                                (SELECT entered_at FROM gate WHERE gate.id = gate_attempt.gate_id) AS entered_at
                         FROM gate_attempt WHERE run_id = ?1 AND ended_at >= ?2 ORDER BY +id"
                    ),
                    [run_id, since],
                    |r| Ok((attempt_from_row(r)?, r.get("entered_at")?)),
                    ("prepare the attempts that ended", "list the attempts that ended"),
                )
            })
            .await
    }

    /// How many merge checks run on `worker` now, for any run that is at work: attempts, and batches being
    /// checked. One of a run that is paused or archived stands still, and nobody knows for how long.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_work_on(&self, worker: &str) -> Result<u32, StoreError> {
        let worker = worker.to_owned();
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "WITH at_work AS (SELECT r.id FROM runs r LEFT JOIN projects p ON p.id = r.project
                                      WHERE r.ended_at IS NULL AND r.paused = 0 AND p.archived_at IS NULL)
                     SELECT (SELECT COUNT(*) FROM gate_attempt
                             WHERE worker_id = ?1 AND state = 'running' AND run_id IN at_work)
                          + (SELECT COUNT(*) FROM gate_batch
                             WHERE worker_id = ?1 AND state IN ('constructing', 'checking') AND run_id IN at_work)",
                    [worker],
                    |r| r.get(0),
                    "count the merge checks on a worker",
                )
                .map(Option::unwrap_or_default)
            })
            .await
    }

    /// The number the next attempt of `gate_id` will get: one past its highest attempt and past
    /// its legacy progress round. Used to name the attempt's checkout and branch before the claim;
    /// [`Store::claim_gate_attempt`] recomputes it in its transaction and refuses a mismatch.
    ///
    /// # Errors
    /// The read failed or the stored progress is corrupt.
    pub async fn gate_attempt_next_no(&self, gate_id: i64) -> Result<u32, StoreError> {
        self.db.read(move |c| next_attempt_no(c, gate_id)).await
    }

    /// Whether any active attempt has `branch` as its gate branch.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_attempt_branch_active(&self, branch: &str) -> Result<bool, StoreError> {
        let branch = branch.to_owned();
        self.db
            .read(move |c| {
                let found: i64 = query_one(
                    c,
                    "SELECT EXISTS (SELECT 1 FROM gate_attempt
                                    WHERE gate_branch = ?1 AND state IN ('running', 'ready', 'landing'))",
                    [branch],
                    |r| r.get(0),
                    "check an active gate branch",
                )?
                .unwrap_or(0);
                Ok(found != 0)
            })
            .await
    }
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
