//! Durable gate attempts (W4 Phase 1): one row per try of a gate entry, with conditional
//! transitions, an append-only history, and the strict terminal books that only an active attempt
//! can write.

use crate::query::{query_all, query_one};
use crate::tasks::{GATE_COLS, gate_from_row};
use crate::{
    GateCheck, GateProgress, GateRow, MainTest, Sql, Store, StoreError, TaskData, TaskState, TestCounts, UnknownValue,
    json_column, now_ms,
};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

text_enum! {
    /// Where one gate attempt stands.
    pub enum AttemptState {
        Running = "running",
        /// Every check, done-test and audit passed; ready for the committer to land.
        Ready = "ready",
        /// The committer holds the landing lock and has started the CAS/books.
        Landing = "landing",
        Merged = "merged",
        /// The attempt lost its base, worker, plan or branch; a new attempt replaces it.
        Superseded = "superseded",
        SentBack = "sent_back",
        Held = "held",
    }
}

impl AttemptState {
    /// Whether the attempt is active (occupies its entry and slot).
    #[must_use]
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Ready | Self::Landing)
    }

    /// Whether the attempt has ended.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

/// One durable gate attempt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GateAttemptRow {
    pub id: i64,
    pub gate_id: i64,
    pub run_id: i64,
    pub task_id: String,
    pub attempt_no: u32,
    pub slot: u32,
    pub worker_id: Option<String>,
    pub checkout_dir: String,
    pub gate_branch: String,
    pub base_sha: Option<String>,
    pub task_head_sha: Option<String>,
    pub merged_sha: Option<String>,
    pub tree_sha: Option<String>,
    pub plan_fp: String,
    /// The environment tag of the worker when the attempt was claimed (empty for a legacy worker).
    pub env_tag: String,
    pub state: AttemptState,
    pub checks: Vec<GateCheck>,
    pub task_tests: Option<TestCounts>,
    pub sample: Option<TestCounts>,
    pub main_test: Option<MainTest>,
    pub audits: u32,
    pub no_verdicts: u32,
    pub failures: u32,
    pub moves: u32,
    pub external_moves: u32,
    pub cause: String,
    pub reason: String,
    pub timings: AttemptTimings,
    pub dir_clean: bool,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub ready_at: Option<i64>,
    pub ended_at: Option<i64>,
}

/// How long each phase of an attempt took, in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AttemptTimings {
    pub merge_ms: u64,
    pub checks_ms: u64,
    pub done_test_ms: u64,
    pub audit_ms: u64,
    pub landing_ms: u64,
}

/// Counters carried from the previous attempt of an entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AttemptCarry {
    pub failures: u32,
    pub moves: u32,
    pub external_moves: u32,
    pub audits: u32,
    pub no_verdicts: u32,
}

impl AttemptCarry {
    /// The counters a new attempt inherits from the entry's latest attempt.
    #[must_use]
    pub fn from_latest(row: Option<&GateAttemptRow>) -> Self {
        row.map_or_else(Self::default, |r| Self {
            failures: r.failures,
            moves: r.moves,
            external_moves: r.external_moves,
            audits: r.audits,
            no_verdicts: r.no_verdicts,
        })
    }
}

/// How a strict unmerged transition ends the task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptEnd {
    SentBack,
    Held,
}

const ATTEMPT_COLS: &str = "id, gate_id, run_id, task_id, attempt_no, slot, worker_id, checkout_dir, gate_branch, \
     base_sha, task_head_sha, merged_sha, tree_sha, plan_fp, env_tag, state, checks, task_tests, sample, main_test, \
     audits, no_verdicts, failures, moves, external_moves, cause, reason, timings, dir_clean, created_at, started_at, \
     ready_at, ended_at";

fn json_opt<T: serde::de::DeserializeOwned>(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<T>> {
    let text: Option<String> = r.get(idx)?;
    match text {
        None => Ok(None),
        Some(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e))),
    }
}

fn attempt_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<GateAttemptRow> {
    let state: String = r.get(15)?;
    let state = state
        .parse::<AttemptState>()
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(15, rusqlite::types::Type::Text, Box::new(e)))?;
    Ok(GateAttemptRow {
        id: r.get(0)?,
        gate_id: r.get(1)?,
        run_id: r.get(2)?,
        task_id: r.get(3)?,
        attempt_no: r.get(4)?,
        slot: r.get(5)?,
        worker_id: r.get(6)?,
        checkout_dir: r.get(7)?,
        gate_branch: r.get(8)?,
        base_sha: r.get(9)?,
        task_head_sha: r.get(10)?,
        merged_sha: r.get(11)?,
        tree_sha: r.get(12)?,
        plan_fp: r.get(13)?,
        env_tag: r.get(14)?,
        state,
        checks: json_column(r, 16)?,
        task_tests: json_opt(r, 17)?,
        sample: json_opt(r, 18)?,
        main_test: json_opt(r, 19)?,
        audits: r.get(20)?,
        no_verdicts: r.get(21)?,
        failures: r.get(22)?,
        moves: r.get(23)?,
        external_moves: r.get(24)?,
        cause: r.get(25)?,
        reason: r.get(26)?,
        timings: json_column(r, 27)?,
        dir_clean: r.get::<_, bool>(28)?,
        created_at: r.get(29)?,
        started_at: r.get(30)?,
        ready_at: r.get(31)?,
        ended_at: r.get(32)?,
    })
}

fn encode<T: Serialize>(value: &T, what: &'static str) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|_| StoreError::Encode(what))
}

fn progress_key(gate_id: i64) -> String {
    format!("gate_progress.{gate_id}")
}

/// The failure class stored beside `gate_cause` in a task's data: environment, baseline and
/// infrastructure causes are never charged to the task, so lifecycle recovery can repair them.
#[must_use]
pub(crate) fn failure_class_of_cause(cause: &str) -> &'static str {
    match cause {
        "env_command_not_found" | "env_missing_module" | "env_toolchain" => "environment",
        c if c.starts_with("env_") => "environment",
        "baseline_red_main" => "baseline_red_main",
        "packet_invalid_noop_done_test" => "packet_invalid",
        c if c.starts_with("packet_") => "packet_invalid",
        "infra" | "worker_gone" | "worker_fault" | "worker_lost_checkout" | "worker_conflict" => "worker_infra",
        "conflict" => "conflict",
        "conflict_stale_base_sibling" | "conflict_stale_base_external" => "stale_base",
        c if c.starts_with("main_moved") => "stale_base",
        "audit" => "audit",
        "audit_no_verdict" | "audit_unavailable" => "audit_no_verdict",
        _ => "task_code",
    }
}

/// Encodes `data` with the gate's reason, typed cause and failure class in its JSON (what the
/// owner and lifecycle recovery hear on resuming). The task fields stay backward compatible;
/// the extra keys are ignored by older readers.
pub(crate) fn encode_unmerged_data(data: &TaskData, reason: &str, cause: &str) -> Result<String, StoreError> {
    let mut value = serde_json::to_value(data).map_err(|_| StoreError::Encode("task data"))?;
    if let Value::Object(map) = &mut value {
        map.insert("gate_reason".into(), Value::String(reason.to_owned()));
        map.insert("gate_cause".into(), Value::String(cause.to_owned()));
        map.insert("gate_failure_class".into(), Value::String(failure_class_of_cause(cause).to_owned()));
    }
    serde_json::to_string(&value).map_err(|_| StoreError::Encode("task data"))
}

/// Maps a conditionally refused write to `None`, keeping any other error.
fn refused_none<T>(result: Result<T, StoreError>) -> Result<Option<T>, StoreError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(StoreError::Refused(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Maps a conditionally refused write to `false`, keeping any other error.
fn refused_false(result: Result<(), StoreError>) -> Result<bool, StoreError> {
    match result {
        Ok(()) => Ok(true),
        Err(StoreError::Refused(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The legacy progress of an entry, if its meta key is still there.
fn legacy_progress(c: &Connection, gate_id: i64) -> Result<Option<GateProgress>, StoreError> {
    let Some(text) = query_one(
        c,
        "SELECT value FROM meta WHERE key = ?1",
        [progress_key(gate_id)],
        |r| r.get::<_, String>(0),
        "read legacy gate progress",
    )?
    else {
        return Ok(None);
    };
    serde_json::from_str(&text).map(Some).map_err(|_| StoreError::Encode("gate progress"))
}

/// The next attempt number of `gate_id`, before it is claimed: one past the highest attempt, and
/// past any legacy progress round (so old round exec ids are never reused).
pub(crate) fn next_attempt_no(c: &Connection, gate_id: i64) -> Result<u32, StoreError> {
    let max: u32 = query_one(
        c,
        "SELECT COALESCE(MAX(attempt_no) + 1, 0) FROM gate_attempt WHERE gate_id = ?1",
        [gate_id],
        |r| r.get(0),
        "read the next attempt number",
    )?
    .unwrap_or(0);
    let legacy = legacy_progress(c, gate_id)?.map_or(0, |p| p.round.saturating_add(1));
    Ok(max.max(legacy))
}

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

    /// Claims a new attempt of a gate entry in one transaction: the entry is open, the task is in
    /// the gate, no attempt is active, the next attempt number matches `attempt_no`, and the
    /// entry's legacy progress (if any) is carried into the new row and removed. The entry moves
    /// to `checking` (keeping its original `started_at` when it had one).
    ///
    /// # Errors
    /// The write failed. A refused claim is `Ok(None)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn claim_gate_attempt(
        &self,
        gate_id: i64,
        attempt_no: u32,
        slot: u32,
        worker: &str,
        checkout_dir: &str,
        gate_branch: &str,
        plan_fp: &str,
        env_tag: &str,
        mut carry: AttemptCarry,
    ) -> Result<Option<GateAttemptRow>, StoreError> {
        let (worker, checkout_dir, gate_branch, plan_fp, env_tag) = (
            worker.to_owned(),
            checkout_dir.to_owned(),
            gate_branch.to_owned(),
            plan_fp.to_owned(),
            env_tag.to_owned(),
        );
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let Some((run_id, task_id, state)) = query_one(
                    c,
                    "SELECT run_id, task_id, state FROM gate WHERE id = ?1",
                    [gate_id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
                    "read the gate entry being claimed",
                )?
                else {
                    return Err(StoreError::Refused("the gate entry does not exist"));
                };
                if state != "queued" && state != "checking" {
                    return Err(StoreError::Refused("the gate entry is no longer open"));
                }
                let task_state: Option<String> = query_one(
                    c,
                    "SELECT state FROM tasks WHERE id = ?1 AND run_id = ?2",
                    params![task_id, run_id],
                    |r| r.get(0),
                    "read the task being claimed",
                )?;
                if task_state.as_deref() != Some("gate") {
                    return Err(StoreError::Refused("the task is not in the gate"));
                }
                let active: i64 = query_one(
                    c,
                    "SELECT EXISTS (SELECT 1 FROM gate_attempt
                                    WHERE gate_id = ?1 AND state IN ('running', 'ready', 'landing'))",
                    [gate_id],
                    |r| r.get(0),
                    "check for an active gate attempt",
                )?
                .unwrap_or(0);
                if active != 0 {
                    return Err(StoreError::Refused("the gate entry already has an active attempt"));
                }
                let slot_taken: i64 = query_one(
                    c,
                    "SELECT EXISTS (SELECT 1 FROM gate_attempt
                                    WHERE run_id = ?1 AND slot = ?2 AND state IN ('running', 'ready', 'landing'))",
                    params![run_id, slot],
                    |r| r.get(0),
                    "check for an active slot",
                )?
                .unwrap_or(0);
                if slot_taken != 0 {
                    return Err(StoreError::Refused("the gate slot is already in use"));
                }
                if next_attempt_no(c, gate_id)? != attempt_no {
                    return Err(StoreError::Refused("the attempt number changed"));
                }
                if let Some(progress) = legacy_progress(c, gate_id)? {
                    carry.failures = carry.failures.saturating_add(progress.failures);
                    carry.moves = carry.moves.saturating_add(progress.moves);
                    carry.external_moves = carry.external_moves.saturating_add(progress.moves);
                    carry.audits = carry.audits.saturating_add(progress.audits);
                    carry.no_verdicts = carry.no_verdicts.saturating_add(progress.no_verdicts);
                }
                let row = query_one(
                    c,
                    &format!(
                        "INSERT INTO gate_attempt
                           (gate_id, run_id, task_id, attempt_no, slot, worker_id, checkout_dir, gate_branch, plan_fp,
                            env_tag, state, checks, audits, no_verdicts, failures, moves, external_moves, timings,
                            created_at, started_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'running', '[]', ?11, ?12, ?13, ?14, ?15, '{{}}',
                                 ?16, ?16)
                         RETURNING {ATTEMPT_COLS}"
                    ),
                    params![
                        gate_id,
                        run_id,
                        task_id,
                        attempt_no,
                        slot,
                        worker,
                        checkout_dir,
                        gate_branch,
                        plan_fp,
                        env_tag,
                        carry.audits,
                        carry.no_verdicts,
                        carry.failures,
                        carry.moves,
                        carry.external_moves,
                        now
                    ],
                    attempt_from_row,
                    "insert a gate attempt",
                )?
                .ok_or(StoreError::Refused("the attempt was not inserted"))?;
                let n = c
                    .execute(
                        "UPDATE gate SET state = 'checking', started_at = COALESCE(started_at, ?2)
                         WHERE id = ?1 AND state IN ('queued', 'checking')",
                        params![gate_id, now],
                    )
                    .ctx("mark the gate entry checking")?;
                if n != 1 {
                    return Err(StoreError::Refused("the gate entry moved"));
                }
                c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(gate_id)]).ctx("drop legacy progress")?;
                Ok(row)
            })
            .await;
        refused_none(result)
    }

    /// Records the attempt's candidate merge commit, write-once while the attempt is running.
    /// Returns whether it was recorded (false when the candidate was already recorded or the
    /// attempt is no longer running).
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_record_candidate(
        &self,
        attempt_id: i64,
        base_sha: &str,
        task_head_sha: &str,
        merged_sha: &str,
        tree_sha: &str,
    ) -> Result<bool, StoreError> {
        let (base_sha, task_head_sha, merged_sha, tree_sha) =
            (base_sha.to_owned(), task_head_sha.to_owned(), merged_sha.to_owned(), tree_sha.to_owned());
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET base_sha = ?2, task_head_sha = ?3, merged_sha = ?4, tree_sha = ?5
                         WHERE id = ?1 AND state = 'running' AND base_sha IS NULL",
                        params![attempt_id, base_sha, task_head_sha, merged_sha, tree_sha],
                    )
                    .ctx("record an attempt's candidate")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt candidate was not recorded"));
                }
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Stores an attempt's checks while they run, mirroring them to the gate row for the panel: also
    /// of one that an audit sent back meanwhile. Returns false when the attempt ended otherwise.
    ///
    /// # Errors
    /// The checks cannot be encoded, or the write failed.
    pub async fn attempt_checks(&self, attempt_id: i64, checks: &[GateCheck]) -> Result<bool, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET checks = ?2
                         WHERE id = ?1 AND (state = 'running' OR state IN ('sent_back', 'held') AND cause = 'audit')",
                        params![attempt_id, checks],
                    )
                    .ctx("store attempt checks")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is no longer running"));
                }
                c.execute(
                    "UPDATE gate SET checks = ?2
                     WHERE id = (SELECT gate_id FROM gate_attempt WHERE id = ?1) AND state IN ('checking', 'sent_back')",
                    params![attempt_id, checks],
                )
                .ctx("mirror attempt checks")?;
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Adds `text` to why an attempt and its entry came back. Returns false, with nothing written, when
    /// a new version of the task is in the gate already.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_reason_add(&self, attempt_id: i64, text: &str) -> Result<bool, StoreError> {
        let text = text.to_owned();
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate SET reason = reason || ?2
                         WHERE id = (SELECT gate_id FROM gate_attempt WHERE id = ?1) AND state = 'sent_back'
                           AND NOT EXISTS (SELECT 1 FROM gate g WHERE g.task_id = gate.task_id AND g.id > gate.id)",
                        params![attempt_id, text],
                    )
                    .ctx("add to why an entry came back")?;
                if n != 1 {
                    return Err(StoreError::Refused("the task is in the gate again"));
                }
                c.execute("UPDATE gate_attempt SET reason = reason || ?2 WHERE id = ?1", params![attempt_id, text])
                    .ctx("add to why an attempt came back")?;
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Stores an attempt's checks, audit counters and timings while it is running, before the
    /// next audit or check starts; mirrors the checks to the gate row. Returns false when the
    /// attempt is no longer running.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn attempt_progress(
        &self,
        attempt_id: i64,
        checks: &[GateCheck],
        audits: u32,
        no_verdicts: u32,
        timings: &AttemptTimings,
    ) -> Result<bool, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        let timings = encode(timings, "attempt timings")?;
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET checks = ?2, audits = ?3, no_verdicts = ?4, timings = ?5
                         WHERE id = ?1 AND state = 'running'",
                        params![attempt_id, checks, audits, no_verdicts, timings],
                    )
                    .ctx("store attempt progress")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is no longer running"));
                }
                c.execute(
                    "UPDATE gate SET checks = ?2
                     WHERE id = (SELECT gate_id FROM gate_attempt WHERE id = ?1) AND state = 'checking'",
                    params![attempt_id, checks],
                )
                .ctx("mirror attempt checks")?;
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Stores only an attempt's audit counters (audits started and no-verdicts seen) while it is
    /// running. Used by the audit loop when it runs concurrently with the check loop, so the two
    /// never overwrite each other's persisted progress.
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_audit_counters(
        &self,
        attempt_id: i64,
        audits: u32,
        no_verdicts: u32,
    ) -> Result<bool, StoreError> {
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET audits = ?2, no_verdicts = ?3 WHERE id = ?1 AND state = 'running'",
                        params![attempt_id, audits, no_verdicts],
                    )
                    .ctx("store attempt audit counters")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is no longer running"));
                }
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Stores an attempt's timings while it is still active (for the landing phase).
    ///
    /// # Errors
    /// The timings cannot be encoded, or the write failed.
    pub async fn attempt_timings(&self, attempt_id: i64, timings: &AttemptTimings) -> Result<bool, StoreError> {
        let timings = encode(timings, "attempt timings")?;
        let result = self
            .db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET timings = ?2 WHERE id = ?1 AND state IN ('running', 'ready', 'landing')",
                        params![attempt_id, timings],
                    )
                    .ctx("store attempt timings")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is no longer active"));
                }
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Marks a running attempt ready: every check, done-test and audit passed. Stores its checks
    /// and counts, mirrors the checks to the gate row, and sets `ready_at`. Returns false when the
    /// attempt is no longer running.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn attempt_ready(
        &self,
        attempt_id: i64,
        checks: &[GateCheck],
        task_tests: Option<TestCounts>,
        sample: Option<TestCounts>,
        main_test: Option<&MainTest>,
        timings: &AttemptTimings,
    ) -> Result<bool, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        let task_tests = task_tests.map(|c| encode(&c, "test counts")).transpose()?;
        let sample = sample.map(|c| encode(&c, "test counts")).transpose()?;
        let main_test = main_test.map(|m| encode(m, "main's done-test")).transpose()?;
        let timings = encode(timings, "attempt timings")?;
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE gate_attempt
                         SET state = 'ready', checks = ?2, task_tests = ?3, sample = ?4, main_test = ?5,
                             timings = ?6, ready_at = ?7
                         WHERE id = ?1 AND state = 'running'",
                        params![attempt_id, checks, task_tests, sample, main_test, timings, now],
                    )
                    .ctx("mark an attempt ready")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is no longer running"));
                }
                c.execute(
                    "UPDATE gate SET checks = ?2
                     WHERE id = (SELECT gate_id FROM gate_attempt WHERE id = ?1) AND state = 'checking'",
                    params![attempt_id, checks],
                )
                .ctx("mirror attempt checks")?;
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Moves a ready attempt to `landing` under the landing lock.
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_landing(&self, attempt_id: i64) -> Result<bool, StoreError> {
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET state = 'landing' WHERE id = ?1 AND state = 'ready'",
                        [attempt_id],
                    )
                    .ctx("mark an attempt landing")?;
                Ok(n == 1)
            })
            .await
    }

    /// Puts a landing attempt back to `ready` (a paused or failed CAS before books).
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_back_to_ready(&self, attempt_id: i64) -> Result<bool, StoreError> {
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET state = 'ready' WHERE id = ?1 AND state = 'landing'",
                        [attempt_id],
                    )
                    .ctx("put an attempt back to ready")?;
                Ok(n == 1)
            })
            .await
    }

    /// Supersedes an active attempt, accumulating its move and failure counters. Returns the
    /// superseded row (with the cumulative counters) or `None` when the attempt was already
    /// terminal.
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_supersede(
        &self,
        attempt_id: i64,
        cause: &str,
        reason: &str,
        moves_delta: u32,
        external_moves_delta: u32,
        failures_delta: u32,
    ) -> Result<Option<GateAttemptRow>, StoreError> {
        let (cause, reason) = (cause.to_owned(), reason.to_owned());
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE gate_attempt
                         SET state = 'superseded', cause = ?2, reason = ?3,
                             moves = moves + ?4, external_moves = external_moves + ?5, failures = failures + ?6,
                             ended_at = ?7
                         WHERE id = ?1 AND state IN ('running', 'ready', 'landing')",
                        params![attempt_id, cause, reason, moves_delta, external_moves_delta, failures_delta, now],
                    )
                    .ctx("supersede a gate attempt")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is already terminal"));
                }
                query_one(
                    c,
                    &format!("SELECT {ATTEMPT_COLS} FROM gate_attempt WHERE id = ?1"),
                    [attempt_id],
                    attempt_from_row,
                    "read a superseded attempt",
                )?
                .ok_or(StoreError::Refused("the attempt disappeared"))
            })
            .await;
        refused_none(result)
    }

    /// Marks an attempt's checkout directory cleaned.
    ///
    /// # Errors
    /// The write failed.
    pub async fn attempt_mark_dir_clean(&self, attempt_id: i64) -> Result<(), StoreError> {
        self.db
            .write(move |c| {
                c.execute("UPDATE gate_attempt SET dir_clean = 1 WHERE id = ?1", [attempt_id])
                    .ctx("mark an attempt directory clean")
                    .map(drop)
            })
            .await
    }

    /// Terminal attempts of `project` whose checkout directory has not been cleaned, whose end is
    /// at least `ended_before_ms` old, whose worker is in `workers` and whose id is not in
    /// `exclude`, oldest first, at most `limit`. Scoped by project (not run) so terminal attempts
    /// of older runs are drained too, and filtered in SQL so rows on offline, removed, excluded
    /// or cleanup-unsupported workers never take the page from cleaner ones.
    ///
    /// # Errors
    /// The data cannot be encoded, or the read failed or a row is corrupt.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_attempts_to_clean(
        &self,
        project: &str,
        workers: &[String],
        exclude: &[i64],
        ended_before_ms: i64,
        limit: u32,
    ) -> Result<Vec<GateAttemptRow>, StoreError> {
        let project = project.to_owned();
        let workers = serde_json::to_string(workers).map_err(|_| StoreError::Encode("the cleanup workers"))?;
        let exclude = serde_json::to_string(exclude).map_err(|_| StoreError::Encode("the cleanup exclusions"))?;
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {ATTEMPT_COLS} FROM gate_attempt
                         WHERE run_id IN (SELECT id FROM runs WHERE project = ?1)
                           AND state IN ('merged', 'sent_back', 'held', 'superseded') AND dir_clean = 0
                           AND ended_at IS NOT NULL AND ended_at <= ?2
                           AND worker_id IN (SELECT value FROM json_each(?3))
                           AND id NOT IN (SELECT value FROM json_each(?4))
                         ORDER BY ended_at, id LIMIT ?5"
                    ),
                    params![project, ended_before_ms, workers, exclude, limit],
                    attempt_from_row,
                    ("prepare attempts to clean", "list attempts to clean"),
                )
            })
            .await
    }

    /// Whether `commit` is a main commit this run itself moved main to: an attempt's candidate or
    /// a batch's head in `landing`/`merged`, or the commit its research documents landed with
    /// ([`Store::research_landed`]). A sibling landing, not an external move.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_owned_commit(&self, run_id: i64, commit: &str) -> Result<bool, StoreError> {
        let commit = commit.to_owned();
        self.db
            .read(move |c| {
                let found: i64 = query_one(
                    c,
                    "SELECT EXISTS (
                         SELECT 1 FROM gate_attempt
                         WHERE run_id = ?1 AND merged_sha = ?2 AND state IN ('landing', 'merged')
                         UNION ALL
                         SELECT 1 FROM gate_batch
                         WHERE run_id = ?1 AND head_sha = ?2 AND state IN ('landing', 'merged')
                         UNION ALL
                         SELECT 1 FROM tasks
                         WHERE run_id = ?1 AND state = 'merged' AND kind = 'research'
                           AND json_extract(data, '$.result.landed') = ?2)",
                    params![run_id, commit],
                    |r| r.get(0),
                    "check a gate-owned commit",
                )?
                .unwrap_or(0);
                Ok(found != 0)
            })
            .await
    }

    /// Ends an attempt merged in one strict transaction: the attempt, gate entry, task, test
    /// sample and main's verdict move together, or nothing does. Every step is conditional; a
    /// mismatch rolls the whole savepoint back and returns `None`. A retry of an attempt whose
    /// entry and gate row are already merged at the same commit is idempotent and adds nothing.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_attempt_merged(
        &self,
        attempt_id: i64,
        gate_id: i64,
        task_id: &str,
        checks: &[GateCheck],
        commit: &str,
        data: &TaskData,
        sample: Option<TestCounts>,
        main: Option<&MainTest>,
    ) -> Result<Option<Vec<String>>, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        let data = encode(data, "task data")?;
        let (task_id, commit) = (task_id.to_owned(), commit.to_owned());
        let main = main.cloned();
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let attempt: Option<(i64, String, Option<String>, Option<String>)> = query_one(
                    c,
                    "SELECT gate_id, state, merged_sha, tree_sha FROM gate_attempt WHERE id = ?1",
                    [attempt_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    "read the attempt being merged",
                )?;
                let Some((attempt_gate, state, attempt_merged, attempt_tree)) = attempt else {
                    return Err(StoreError::Refused("the attempt does not exist"));
                };
                if attempt_gate != gate_id {
                    return Err(StoreError::Refused("the attempt belongs to another entry"));
                }
                if state == "merged" {
                    let gate_commit: Option<Option<String>> = query_one(
                        c,
                        "SELECT commit_sha FROM gate WHERE id = ?1 AND state = 'merged'",
                        [gate_id],
                        |r| r.get(0),
                        "read a merged gate entry",
                    )?;
                    return match gate_commit {
                        Some(Some(sha)) if sha == commit => {
                            crate::claims::deactivate(c, &task_id, now)?;
                            Ok(Vec::new())
                        }
                        _ => Err(StoreError::Refused("the attempt was already merged elsewhere")),
                    };
                }
                let n = c
                    .execute(
                        "UPDATE gate_attempt SET state = 'merged', checks = ?2, reason = '', ended_at = ?3
                         WHERE id = ?1 AND state IN ('ready', 'landing')",
                        params![attempt_id, checks, now],
                    )
                    .ctx("merge a gate attempt")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is not ready to merge"));
                }
                let checks_commit = attempt_merged.as_deref().unwrap_or(commit.as_str());
                let n = c
                    .execute(
                        "UPDATE gate SET state = 'merged', checks = ?2, reason = '', commit_sha = ?3,
                             checks_commit_sha = ?5, checks_tree_sha = ?6,
                             started_at = COALESCE(started_at, ?4), done_at = ?4
                         WHERE id = ?1 AND state IN ('queued', 'checking')",
                        params![gate_id, checks, commit, now, checks_commit, attempt_tree],
                    )
                    .ctx("merge a gate entry")?;
                if n != 1 {
                    return Err(StoreError::Refused("the gate entry moved"));
                }
                let run_id: Option<i64> = query_one(
                    c,
                    "UPDATE tasks SET state = 'merged', data = ?2, updated_at = ?3
                     WHERE id = ?1 AND state = 'gate' RETURNING run_id",
                    params![task_id, data, now],
                    |r| r.get(0),
                    "merge a task",
                )?;
                let Some(run_id) = run_id else {
                    return Err(StoreError::Refused("the task is not in the gate"));
                };
                crate::claims::deactivate(c, &task_id, now)?;
                if let Some(s) = sample {
                    c.execute(
                        "INSERT INTO test_samples (run_id, at, passing, defined) VALUES (?1, ?2, ?3, ?4)",
                        params![run_id, now, s.passed, s.passed.saturating_add(s.failed)],
                    )
                    .ctx("add a test sample")?;
                }
                if let Some(test) = &main {
                    crate::runs::put_main_test(c, run_id, test)?;
                }
                c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(gate_id)]).ctx("drop gate progress")?;
                crate::tasks::refresh_ready(c, run_id)
            })
            .await;
        refused_none(result)
    }

    /// The typed gate failure stored in a task's data (`gate_failure_class`, `gate_cause`) by
    /// its last gate outcome, when present. Lets lifecycle recovery and health read the class
    /// without decoding the whole task packet.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_failure_of_task(&self, task_id: &str) -> Result<Option<(String, String)>, StoreError> {
        let task_id = task_id.to_owned();
        self.db
            .read(move |c| {
                let row: Option<(Option<String>, Option<String>)> = query_one(
                    c,
                    "SELECT json_extract(data, '$.gate_failure_class'), json_extract(data, '$.gate_cause')
                     FROM tasks WHERE id = ?1 AND json_valid(data)",
                    [task_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "read a task's gate failure class",
                )?;
                Ok(row.and_then(|(class, cause)| match (class, cause) {
                    (Some(class), Some(cause)) if !class.is_empty() && !cause.is_empty() => Some((class, cause)),
                    _ => None,
                }))
            })
            .await
    }

    /// Ends an attempt unmerged in one strict transaction: the attempt (`sent_back` or `held`),
    /// the gate entry `sent_back`, and the task (`sent_back` or `paused`) with `gate_reason` in
    /// its data move together, or nothing does. A superseded or otherwise moved attempt writes
    /// nothing and returns false.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_attempt_unmerged(
        &self,
        attempt_id: i64,
        gate_id: i64,
        task_id: &str,
        end: AttemptEnd,
        checks: Option<&[GateCheck]>,
        cause: &str,
        reason: &str,
        data: &TaskData,
    ) -> Result<bool, StoreError> {
        let attempt_state = match end {
            AttemptEnd::SentBack => "sent_back",
            AttemptEnd::Held => "held",
        };
        let task_state = match end {
            AttemptEnd::SentBack => TaskState::SentBack,
            AttemptEnd::Held => TaskState::Paused,
        };
        let checks = checks.map(|c| encode(&c, "gate checks")).transpose()?;
        let data = encode_unmerged_data(data, reason, cause)?;
        let (task_id, cause, reason) = (task_id.to_owned(), cause.to_owned(), reason.to_owned());
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE gate_attempt
                         SET state = ?2, checks = COALESCE(?3, checks), cause = ?4, reason = ?5, ended_at = ?6
                         WHERE id = ?1 AND gate_id = ?7 AND state IN ('running', 'ready')",
                        params![attempt_id, attempt_state, checks, cause, reason, now, gate_id],
                    )
                    .ctx("end a gate attempt unmerged")?;
                if n != 1 {
                    return Err(StoreError::Refused("the attempt is no longer active"));
                }
                let n = c
                    .execute(
                        "UPDATE gate SET state = 'sent_back', checks = COALESCE(?2, checks), reason = ?3,
                             started_at = COALESCE(started_at, ?4), done_at = ?4
                         WHERE id = ?1 AND state IN ('queued', 'checking')",
                        params![gate_id, checks, reason, now],
                    )
                    .ctx("end a gate entry unmerged")?;
                if n != 1 {
                    return Err(StoreError::Refused("the gate entry moved"));
                }
                let n = c
                    .execute(
                        "UPDATE tasks SET state = ?2, data = ?3, updated_at = ?4 WHERE id = ?1 AND state = 'gate'",
                        params![task_id, task_state, data, now],
                    )
                    .ctx("send back or hold a task")?;
                if n != 1 {
                    return Err(StoreError::Refused("the task is no longer in the gate"));
                }
                if matches!(end, AttemptEnd::Held) {
                    crate::claims::deactivate(c, &task_id, now)?;
                }
                c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(gate_id)]).ctx("drop gate progress")?;
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Holds an entry with no active attempt left (a move or failure threshold was reached):
    /// conditionally ends the gate entry `sent_back`, pauses its task with `gate_reason`, and
    /// drops legacy progress. Returns false when the entry or task had already moved.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn gate_hold_entry(
        &self,
        gate_id: i64,
        task_id: &str,
        reason: &str,
        data: &TaskData,
    ) -> Result<bool, StoreError> {
        let data = encode_unmerged_data(data, reason, "hold")?;
        let (task_id, reason) = (task_id.to_owned(), reason.to_owned());
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let entry_task: Option<String> = query_one(
                    c,
                    "SELECT task_id FROM gate WHERE id = ?1",
                    [gate_id],
                    |r| r.get(0),
                    "read a held gate entry",
                )?;
                if entry_task.as_deref() != Some(task_id.as_str()) {
                    return Err(StoreError::Refused("the gate entry belongs to another task"));
                }
                let n = c
                    .execute(
                        "UPDATE gate SET state = 'sent_back', reason = ?2,
                             started_at = COALESCE(started_at, ?3), done_at = ?3
                         WHERE id = ?1 AND state IN ('queued', 'checking')",
                        params![gate_id, reason, now],
                    )
                    .ctx("hold a gate entry")?;
                if n != 1 {
                    return Err(StoreError::Refused("the gate entry moved"));
                }
                let n = c
                    .execute(
                        "UPDATE tasks SET state = 'paused', data = ?2, updated_at = ?3
                         WHERE id = ?1 AND state = 'gate'",
                        params![task_id, data, now],
                    )
                    .ctx("hold a task")?;
                if n != 1 {
                    return Err(StoreError::Refused("the task is not in the gate"));
                }
                crate::claims::deactivate(c, &task_id, now)?;
                c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(gate_id)]).ctx("drop gate progress")?;
                Ok(())
            })
            .await;
        refused_false(result)
    }

    /// Finalizes books for an entry an older controller merged (its gate row `checking` with a
    /// `commit_sha` already on main, no attempt row): the gate entry and task merge, and a
    /// synthetic terminal `merged` attempt row records the recovery for history and metrics.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_attempt_legacy_merged(
        &self,
        gate_id: i64,
        task_id: &str,
        attempt_no: u32,
        checkout_dir: &str,
        gate_branch: &str,
        commit: &str,
        checks: &[GateCheck],
        data: &TaskData,
        sample: Option<TestCounts>,
        main: Option<&MainTest>,
    ) -> Result<Option<Vec<String>>, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        let data = encode(data, "task data")?;
        let (task_id, checkout_dir, gate_branch, commit) =
            (task_id.to_owned(), checkout_dir.to_owned(), gate_branch.to_owned(), commit.to_owned());
        let main = main.cloned();
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let Some((run_id, state)) = query_one(
                    c,
                    "SELECT run_id, state FROM gate WHERE id = ?1",
                    [gate_id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                    "read a legacy gate entry",
                )?
                else {
                    return Err(StoreError::Refused("the gate entry does not exist"));
                };
                if state != "queued" && state != "checking" {
                    return Err(StoreError::Refused("the gate entry is no longer open"));
                }
                let active: i64 = query_one(
                    c,
                    "SELECT EXISTS (SELECT 1 FROM gate_attempt
                                    WHERE gate_id = ?1 AND state IN ('running', 'ready', 'landing'))",
                    [gate_id],
                    |r| r.get(0),
                    "check for an active attempt",
                )?
                .unwrap_or(0);
                if active != 0 {
                    return Err(StoreError::Refused("the entry has an active attempt"));
                }
                let exists: i64 = query_one(
                    c,
                    "SELECT EXISTS (SELECT 1 FROM gate_attempt WHERE gate_id = ?1 AND attempt_no = ?2)",
                    params![gate_id, attempt_no],
                    |r| r.get(0),
                    "check a recovered attempt number",
                )?
                .unwrap_or(0);
                if exists != 0 {
                    return Err(StoreError::Refused("the recovered attempt number is taken"));
                }
                c.execute(
                    "INSERT INTO gate_attempt
                       (gate_id, run_id, task_id, attempt_no, slot, worker_id, checkout_dir, gate_branch, merged_sha,
                        plan_fp, env_tag, state, checks, sample, main_test, cause, reason, timings, dir_clean,
                        created_at, started_at, ready_at, ended_at)
                     VALUES (?1, ?2, ?3, ?4, 0, NULL, ?5, ?6, ?7, '', '', 'merged', ?8, ?9, ?10, '', 'recovered legacy landing',
                             '{}', 1, ?11, ?11, ?11, ?11)",
                    params![
                        gate_id,
                        run_id,
                        task_id,
                        attempt_no,
                        checkout_dir,
                        gate_branch,
                        commit,
                        checks,
                        sample.map(|c| encode(&c, "test counts")).transpose()?,
                        main.as_ref().map(|m| encode(m, "main's done-test")).transpose()?,
                        now
                    ],
                )
                .ctx("record a recovered legacy attempt")?;
                let n = c
                    .execute(
                        "UPDATE gate SET state = 'merged', checks = ?2, reason = '', commit_sha = ?3,
                             checks_commit_sha = ?3,
                             started_at = COALESCE(started_at, ?4), done_at = ?4
                         WHERE id = ?1 AND state IN ('queued', 'checking')",
                        params![gate_id, checks, commit, now],
                    )
                    .ctx("merge a recovered legacy entry")?;
                if n != 1 {
                    return Err(StoreError::Refused("the gate entry moved"));
                }
                let run_id: Option<i64> = query_one(
                    c,
                    "UPDATE tasks SET state = 'merged', data = ?2, updated_at = ?3
                     WHERE id = ?1 AND state = 'gate' RETURNING run_id",
                    params![task_id, data, now],
                    |r| r.get(0),
                    "merge a recovered legacy task",
                )?;
                let Some(run_id) = run_id else {
                    return Err(StoreError::Refused("the task is not in the gate"));
                };
                crate::claims::deactivate(c, &task_id, now)?;
                if let Some(s) = sample {
                    c.execute(
                        "INSERT INTO test_samples (run_id, at, passing, defined) VALUES (?1, ?2, ?3, ?4)",
                        params![run_id, now, s.passed, s.passed.saturating_add(s.failed)],
                    )
                    .ctx("add a test sample")?;
                }
                if let Some(test) = &main {
                    crate::runs::put_main_test(c, run_id, test)?;
                }
                c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(gate_id)]).ctx("drop gate progress")?;
                crate::tasks::refresh_ready(c, run_id)
            })
            .await;
        refused_none(result)
    }

    /// Whether the run's parallel gate kill switch is on (`gate.parallel_off.<run_id>` = "1").
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_parallel_off(&self, run_id: i64) -> Result<bool, StoreError> {
        Ok(self.meta(&format!("gate.parallel_off.{run_id}")).await?.as_deref() == Some("1"))
    }

    /// Turns the run's parallel gate kill switch on or off. While on, the gate claims and drives
    /// one attempt at a time (serial); active attempts finish without being cancelled.
    ///
    /// # Errors
    /// The write failed.
    pub async fn set_gate_parallel_off(&self, run_id: i64, off: bool) -> Result<(), StoreError> {
        let key = format!("gate.parallel_off.{run_id}");
        if off {
            self.set_meta(&key, "1").await
        } else {
            self.db
                .write(move |c| {
                    c.execute("DELETE FROM meta WHERE key = ?1", [key]).ctx("clear parallel gate switch").map(drop)
                })
                .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;
    use crate::{GateState, NewTask, TaskState};

    fn new_task(key: &str) -> NewTask {
        NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData::default(),
        }
    }

    async fn fixture() -> (tempfile::TempDir, Store, i64, i64) {
        let (dir, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![new_task("a"), new_task("b")]).await.unwrap().unwrap();
        let gate = s.gate_enter(run, "T-001").await.unwrap();
        (dir, s, run, gate)
    }

    async fn claim(
        s: &Store,
        gate_id: i64,
        slot: u32,
        worker: &str,
        dir: &str,
        branch: &str,
        fp: &str,
    ) -> Option<GateAttemptRow> {
        let no = s.gate_attempt_next_no(gate_id).await.unwrap();
        s.claim_gate_attempt(gate_id, no, slot, worker, dir, branch, fp, "", AttemptCarry::default()).await.unwrap()
    }

    #[tokio::test]
    async fn claim_is_atomic_unique_and_enforces_one_active_entry_and_slot() {
        let (_d, s, run, gate) = fixture().await;
        let first =
            claim(&s, gate, 0, "w-01", "gate-attempts/p/1.0.a", "gate/T-001.1.0.a", "fp").await.expect("claimed");
        assert_eq!((first.attempt_no, first.slot, first.state), (0, 0, AttemptState::Running));
        assert!(first.started_at.is_some());
        assert_eq!(s.gate_attempt_next_no(gate).await.unwrap(), 1);
        assert!(claim(&s, gate, 1, "w-02", "d", "b", "fp").await.is_none(), "one active attempt per entry");

        let gate2 = s.gate_enter(run, "T-002").await.unwrap();
        assert!(claim(&s, gate2, 0, "w-02", "d", "b", "fp").await.is_none(), "the active slot is taken");
        assert!(claim(&s, gate2, 1, "w-02", "d", "b", "fp").await.is_some());

        // A raw duplicate active insert is refused by the partial unique indexes.
        let raw =
            s.db.write(move |c| {
                c.execute(
                    "INSERT INTO gate_attempt (gate_id, run_id, task_id, attempt_no, slot, checkout_dir, gate_branch,
                                               plan_fp, state, created_at)
                     VALUES (?1, ?2, 'T-001', 77, 0, 'd', 'b', 'fp', 'running', 1)",
                    params![gate, run],
                )
                .ctx("raw duplicate attempt")
                .map(drop)
            })
            .await;
        assert!(raw.is_err(), "one active attempt per gate is enforced in SQL: {raw:?}");
    }

    #[tokio::test]
    async fn claim_refuses_a_non_gate_task_and_a_terminal_entry() {
        let (_d, s, run, gate) = fixture().await;
        let gate2 = s.gate_enter(run, "T-002").await.unwrap();
        s.set_task_state("T-002", TaskState::Ready, None).await.unwrap();
        assert!(claim(&s, gate2, 0, "w-01", "d", "b", "fp").await.is_none(), "task is not in the gate");
        s.gate_update(gate, GateState::Merged, &[], "", Some("abc")).await.unwrap();
        assert!(claim(&s, gate, 0, "w-01", "d", "b", "fp").await.is_none(), "entry is terminal");
    }

    #[tokio::test]
    async fn claim_carries_legacy_progress_and_bumps_past_its_round() {
        let (_d, s, _run, gate) = fixture().await;
        s.set_meta(
            &format!("gate_progress.{gate}"),
            r#"{"round":2,"failures":1,"moves":2,"audits":3,"no_verdicts":1}"#,
        )
        .await
        .unwrap();
        assert_eq!(s.gate_attempt_next_no(gate).await.unwrap(), 3);
        let wrong =
            s.claim_gate_attempt(gate, 2, 0, "w-01", "d", "b", "fp", "", AttemptCarry::default()).await.unwrap();
        assert!(wrong.is_none(), "a mismatched attempt number is refused");
        let row = s
            .claim_gate_attempt(gate, 3, 0, "w-01", "d", "b", "fp", "", AttemptCarry::default())
            .await
            .unwrap()
            .expect("claimed as attempt 3");
        assert_eq!(
            (row.attempt_no, row.failures, row.moves, row.external_moves, row.audits, row.no_verdicts),
            (3, 1, 2, 2, 3, 1)
        );
        assert_eq!(s.gate_progress(gate).await.unwrap(), None, "the legacy progress key is dropped");
        assert_eq!(s.gate_attempt_next_no(gate).await.unwrap(), 4, "never reuses the legacy round");
    }

    #[tokio::test]
    async fn attempt_numbers_are_monotonic_and_superseded_numbers_are_never_reused() {
        let (_d, s, _run, gate) = fixture().await;
        let a0 = claim(&s, gate, 0, "w-01", "d0", "b0", "fp").await.unwrap();
        assert!(s.attempt_supersede(a0.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
        assert!(s.attempt_supersede(a0.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_none());
        let a1 = claim(&s, gate, 0, "w-01", "d1", "b1", "fp").await.unwrap();
        assert_eq!((a0.attempt_no, a1.attempt_no), (0, 1));
        let history = s.gate_attempts(gate).await.unwrap();
        assert_eq!(history.iter().map(|r| r.attempt_no).collect::<Vec<_>>(), [1, 0]);
        assert!(
            s.claim_gate_attempt(gate, 0, 1, "w-02", "d", "b", "fp", "", AttemptCarry::default())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn candidate_is_write_once_and_checks_progress_and_ready_are_conditional() {
        let (_d, s, _run, gate) = fixture().await;
        let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
        assert!(s.attempt_record_candidate(a.id, "base", "head", "commit", "tree").await.unwrap());
        assert!(!s.attempt_record_candidate(a.id, "base2", "head2", "commit2", "tree2").await.unwrap());
        let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
        assert!(s.attempt_checks(a.id, &checks).await.unwrap());
        assert_eq!(s.gate_row(gate).await.unwrap().unwrap().checks, checks, "checks are mirrored to the gate row");
        let timings = AttemptTimings { merge_ms: 5, ..AttemptTimings::default() };
        assert!(s.attempt_progress(a.id, &checks, 2, 1, &timings).await.unwrap());
        let row = s.gate_attempt(a.id).await.unwrap().unwrap();
        assert_eq!((row.audits, row.no_verdicts, row.timings.merge_ms), (2, 1, 5));
        assert!(
            s.attempt_ready(a.id, &checks, Some(TestCounts { passed: 3, failed: 0 }), None, None, &timings)
                .await
                .unwrap()
        );
        assert_eq!(s.gate_attempt(a.id).await.unwrap().unwrap().state, AttemptState::Ready);
        assert!(!s.attempt_checks(a.id, &checks).await.unwrap(), "ready is no longer running");
        assert!(!s.attempt_progress(a.id, &checks, 3, 1, &timings).await.unwrap());
        assert!(!s.attempt_record_candidate(a.id, "x", "y", "z", "t").await.unwrap());
        assert!(s.attempt_landing(a.id).await.unwrap());
        assert!(!s.attempt_landing(a.id).await.unwrap());
        assert!(s.attempt_back_to_ready(a.id).await.unwrap());
        assert!(!s.attempt_back_to_ready(a.id).await.unwrap());
        let failed = s.attempt_supersede(a.id, "worker_gone", "why", 1, 1, 2).await.unwrap().expect("superseded");
        assert_eq!(
            (failed.state, failed.moves, failed.external_moves, failed.failures),
            (AttemptState::Superseded, 1, 1, 2)
        );
        assert!(!s.attempt_landing(a.id).await.unwrap());
    }

    #[tokio::test]
    async fn strict_merged_is_one_transaction_guarded_and_idempotent() {
        let (_d, s, run, gate) = fixture().await;
        let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
        assert!(s.attempt_record_candidate(a.id, "base", "head", "commit", "tree").await.unwrap());
        let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
        let tests = TestCounts { passed: 5, failed: 0 };
        let sample = TestCounts { passed: 7, failed: 0 };
        let main = MainTest {
            commit: "commit".into(),
            passed: true,
            tests: Some(sample),
            detail: String::new(),
            at: 1,
            env: String::new(),
        };
        assert!(
            s.attempt_ready(a.id, &checks, Some(tests), Some(sample), Some(&main), &AttemptTimings::default())
                .await
                .unwrap()
        );
        let data = TaskData { tests: Some(tests), ..TaskData::default() };
        let ready = s
            .gate_attempt_merged(a.id, gate, "T-001", &checks, "commit", &data, Some(sample), Some(&main))
            .await
            .unwrap()
            .expect("merged");
        assert!(ready.is_empty());
        assert_eq!(s.gate_attempt(a.id).await.unwrap().unwrap().state, AttemptState::Merged);
        let row = s.gate_row(gate).await.unwrap().unwrap();
        assert_eq!((row.state, row.commit_sha.as_deref()), (GateState::Merged, Some("commit")));
        let task = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((task.state, task.data.tests), (TaskState::Merged, Some(tests)));
        assert_eq!(s.main_test(run).await.unwrap(), Some(main.clone()));
        assert_eq!(s.test_samples(run).await.unwrap().len(), 1);
        // An idempotent retry adds nothing.
        let again = s
            .gate_attempt_merged(a.id, gate, "T-001", &checks, "commit", &data, Some(sample), Some(&main))
            .await
            .unwrap()
            .expect("idempotent");
        assert!(again.is_empty());
        assert_eq!(s.test_samples(run).await.unwrap().len(), 1, "no second sample");
    }

    #[tokio::test]
    async fn strict_merged_refuses_when_task_or_gate_moved_and_writes_nothing() {
        let (_d, s, run, gate) = fixture().await;
        let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
        assert!(s.attempt_record_candidate(a.id, "base", "head", "commit", "tree").await.unwrap());
        let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
        let sample = TestCounts { passed: 1, failed: 0 };
        let main = MainTest {
            commit: "commit".into(),
            passed: true,
            tests: Some(sample),
            detail: String::new(),
            at: 1,
            env: String::new(),
        };
        assert!(
            s.attempt_ready(a.id, &checks, None, Some(sample), Some(&main), &AttemptTimings::default()).await.unwrap()
        );
        s.set_task_state("T-001", TaskState::Ready, None).await.unwrap();
        let data = TaskData::default();
        assert!(
            s.gate_attempt_merged(a.id, gate, "T-001", &checks, "commit", &data, Some(sample), Some(&main))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(s.gate_attempt(a.id).await.unwrap().unwrap().state, AttemptState::Ready, "rolled back");
        assert_eq!(s.gate_row(gate).await.unwrap().unwrap().state, GateState::Checking);
        assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Ready, "task not overwritten");
        assert!(s.test_samples(run).await.unwrap().is_empty());
        assert_eq!(s.main_test(run).await.unwrap(), None);
    }

    #[tokio::test]
    async fn unmerged_environment_cause_records_the_typed_class_in_task_data() {
        let (_d, s, _run, gate) = fixture().await;
        let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
        let data = TaskData::default();
        assert!(
            s.gate_attempt_unmerged(
                a.id,
                gate,
                "T-001",
                AttemptEnd::SentBack,
                None,
                "env_command_not_found",
                "python: command not found",
                &data,
            )
            .await
            .unwrap()
        );
        let task = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(
            (task.state, task.data.send_backs),
            (TaskState::SentBack, 0),
            "not charged by the store helper caller"
        );
        assert_eq!(
            s.gate_failure_of_task("T-001").await.unwrap(),
            Some(("environment".into(), "env_command_not_found".into()))
        );
        assert_eq!(s.gate_failure_of_task("T-404").await.unwrap(), None, "unknown task has no typed failure");
    }

    #[tokio::test]
    async fn strict_unmerged_is_guarded_and_writes_gate_reason() {
        let (_d, s, run, gate) = fixture().await;
        let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
        let checks = vec![GateCheck { name: "build".into(), state: "fail".into(), ..GateCheck::default() }];
        let data = TaskData { send_backs: 1, ..TaskData::default() };
        assert!(
            s.gate_attempt_unmerged(
                a.id,
                gate,
                "T-001",
                AttemptEnd::SentBack,
                Some(&checks),
                "check",
                "the build failed",
                &data
            )
            .await
            .unwrap()
        );
        let row = s.gate_row(gate).await.unwrap().unwrap();
        assert_eq!((row.state, row.reason.as_str(), &row.checks), (GateState::SentBack, "the build failed", &checks));
        let attempt = s.gate_attempt(a.id).await.unwrap().unwrap();
        assert_eq!(
            (attempt.state, attempt.cause.as_str(), attempt.reason.as_str()),
            (AttemptState::SentBack, "check", "the build failed")
        );
        assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::SentBack);
        let raw: String =
            s.db.read(move |c| {
                crate::query::query_one(
                    c,
                    "SELECT data FROM tasks WHERE id = 'T-001'",
                    [],
                    |r| r.get(0),
                    "read task data",
                )?
                .ok_or(StoreError::Refused("missing task"))
            })
            .await
            .unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value.get("gate_reason").and_then(Value::as_str), Some("the build failed"));
        assert_eq!(value.get("send_backs").and_then(Value::as_u64), Some(1));
        assert_eq!(value.get("gate_cause").and_then(Value::as_str), Some("check"));
        assert_eq!(value.get("gate_failure_class").and_then(Value::as_str), Some("task_code"));
        assert_eq!(s.gate_failure_of_task("T-001").await.unwrap(), Some(("task_code".into(), "check".into())));

        // A superseded attempt can never write books.
        let gate2 = s.gate_enter(run, "T-002").await.unwrap();
        let b = claim(&s, gate2, 0, "w-01", "d", "b", "fp").await.unwrap();
        assert!(s.attempt_supersede(b.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
        assert!(
            !s.gate_attempt_unmerged(
                b.id,
                gate2,
                "T-002",
                AttemptEnd::SentBack,
                None,
                "check",
                "late",
                &TaskData::default()
            )
            .await
            .unwrap()
        );
        assert_eq!(s.gate_row(gate2).await.unwrap().unwrap().state, GateState::Checking);
        assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Gate);

        // A task that moved is not overwritten.
        let gate3 = {
            s.add_tasks(run, vec![new_task("c")]).await.unwrap().unwrap();
            s.gate_enter(run, "T-003").await.unwrap()
        };
        let c = claim(&s, gate3, 1, "w-01", "d", "b", "fp").await.unwrap();
        // An attempt of another entry cannot write books for this gate id.
        assert!(
            !s.gate_attempt_unmerged(
                c.id,
                gate2,
                "T-002",
                AttemptEnd::SentBack,
                None,
                "check",
                "wrong gate",
                &TaskData::default()
            )
            .await
            .unwrap()
        );
        assert_eq!(s.gate_attempt(c.id).await.unwrap().unwrap().state, AttemptState::Running);
        assert_eq!(
            (s.gate_row(gate2).await.unwrap().unwrap().state, s.task("T-002").await.unwrap().unwrap().state),
            (GateState::Checking, TaskState::Gate)
        );
        s.set_task_state("T-003", TaskState::Ready, None).await.unwrap();
        assert!(
            !s.gate_attempt_unmerged(
                c.id,
                gate3,
                "T-003",
                AttemptEnd::Held,
                None,
                "audit_no_verdict",
                "held",
                &TaskData::default()
            )
            .await
            .unwrap()
        );
        assert_eq!(s.gate_attempt(c.id).await.unwrap().unwrap().state, AttemptState::Running);
        assert_eq!(s.gate_row(gate3).await.unwrap().unwrap().state, GateState::Checking);
        assert_eq!(s.task("T-003").await.unwrap().unwrap().state, TaskState::Ready);
    }

    #[tokio::test]
    async fn hold_entry_is_conditional_and_records_the_reason() {
        let (_d, s, _run, gate) = fixture().await;
        assert!(
            !s.gate_hold_entry(gate, "T-002", "wrong task", &TaskData::default()).await.unwrap(),
            "a hold cannot name another task of the entry"
        );
        assert!(s.gate_hold_entry(gate, "T-001", "too many failures", &TaskData::default()).await.unwrap());
        assert_eq!(s.gate_row(gate).await.unwrap().unwrap().reason, "too many failures");
        let task = s.task("T-001").await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Paused);
        assert!(!s.gate_hold_entry(gate, "T-001", "again", &TaskData::default()).await.unwrap());
    }

    #[tokio::test]
    async fn owned_commit_recognizes_only_landing_or_merged_attempts() {
        let (_d, s, _run, gate) = fixture().await;
        let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
        assert!(s.attempt_record_candidate(a.id, "base", "head", "commit", "tree").await.unwrap());
        assert!(!s.gate_owned_commit(a.run_id, "commit").await.unwrap(), "running is not landed");
        assert!(s.attempt_ready(a.id, &[], None, None, None, &AttemptTimings::default()).await.unwrap());
        assert!(!s.gate_owned_commit(a.run_id, "commit").await.unwrap(), "ready is not landed");
        assert!(s.attempt_landing(a.id).await.unwrap());
        assert!(s.gate_owned_commit(a.run_id, "commit").await.unwrap(), "landing is owned");
        assert!(s.attempt_back_to_ready(a.id).await.unwrap());
        assert!(s.attempt_landing(a.id).await.unwrap());
        assert!(
            s.gate_attempt_merged(a.id, gate, "T-001", &[], "commit", &TaskData::default(), None, None)
                .await
                .unwrap()
                .is_some()
        );
        assert!(s.gate_owned_commit(a.run_id, "commit").await.unwrap(), "merged is owned");
        assert!(!s.gate_owned_commit(a.run_id, "other").await.unwrap());
    }

    /// Research documents land in groups, without an attempt. The run moved main itself, so an
    /// attempt that loses main to them lost it to a sibling.
    #[tokio::test]
    async fn owned_commit_recognizes_the_landing_of_research_documents() {
        let (_d, s, run, _gate) = fixture().await;
        let research = NewTask {
            key: "notes".into(),
            cluster: "build".into(),
            title: "notes".into(),
            kind: "research".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData::default(),
        };
        let id = s.add_tasks(run, vec![research]).await.unwrap().unwrap().remove(0);
        let data = TaskData { result: Some(serde_json::json!({"summary": "s"})), ..TaskData::default() };
        assert!(s.claim_task(&id, "researcher-01", data).await.unwrap());
        s.set_task_state(&id, TaskState::Gate, None).await.unwrap();
        assert!(!s.gate_owned_commit(run, "c0ffee").await.unwrap(), "it waits for its landing");
        assert!(s.research_landed(run, &id, "c0ffee").await.unwrap().is_some());
        assert!(s.gate_owned_commit(run, "c0ffee").await.unwrap());
        assert!(!s.gate_owned_commit(run, "other").await.unwrap());
        assert!(!s.gate_owned_commit(run + 1, "c0ffee").await.unwrap(), "another run's landing is not ours");
    }

    #[tokio::test]
    async fn cleanup_lists_only_aged_terminal_rows_of_the_project_on_workers_and_marks_them() {
        let (_d, s, _run, gate) = fixture().await;
        let a = claim(&s, gate, 0, "w-01", "dir0", "b0", "fp").await.unwrap();
        let future = now_ms() + 60_000;
        let workers = ["w-01".to_owned()];
        assert!(
            s.gate_attempts_to_clean("p", &workers, &[], future, 8).await.unwrap().is_empty(),
            "active rows are never cleaned"
        );
        assert!(s.attempt_supersede(a.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
        let ended = s.gate_attempt(a.id).await.unwrap().unwrap().ended_at.expect("ended_at set");
        assert!(
            s.gate_attempts_to_clean("p", &workers, &[], ended.saturating_sub(1), 8).await.unwrap().is_empty(),
            "not yet aged"
        );
        assert!(
            s.gate_attempts_to_clean("p", &["w-02".to_owned()], &[], ended, 8).await.unwrap().is_empty(),
            "rows on another worker do not fill the page"
        );
        assert!(
            s.gate_attempts_to_clean("p", &workers, &[a.id], ended, 8).await.unwrap().is_empty(),
            "a cooled-down row is excluded"
        );
        assert!(
            s.gate_attempts_to_clean("other", &workers, &[], ended, 8).await.unwrap().is_empty(),
            "another project's rows are not returned"
        );
        let aged = s.gate_attempts_to_clean("p", &workers, &[], future, 8).await.unwrap();
        assert_eq!(aged.iter().map(|r| r.id).collect::<Vec<_>>(), [a.id]);

        // A terminal row of an older run of the same project is drained too.
        let older = s.new_run("p").await.unwrap();
        let ids = s.add_tasks(older.id, vec![new_task("b")]).await.unwrap().unwrap();
        let gate2 = s.gate_enter(older.id, &ids[0]).await.unwrap();
        let b = claim(&s, gate2, 0, "w-01", "gate-attempts/p/older", "b-old", "fp").await.unwrap();
        assert!(s.attempt_supersede(b.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
        let both = s.gate_attempts_to_clean("p", &workers, &[], future, 8).await.unwrap();
        assert_eq!(both.iter().map(|r| r.id).collect::<Vec<_>>(), [a.id, b.id], "across runs of the project");

        s.attempt_mark_dir_clean(a.id).await.unwrap();
        s.attempt_mark_dir_clean(b.id).await.unwrap();
        assert!(s.gate_attempts_to_clean("p", &workers, &[], future, 8).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn legacy_recovered_merge_records_a_synthetic_attempt_and_books() {
        let (_d, s, run, gate) = fixture().await;
        assert!(
            s.gate_attempt_legacy_merged(
                gate,
                "T-001",
                2,
                "gate/p",
                "gate/T-001.1.2.old",
                "commit",
                &[],
                &TaskData::default(),
                None,
                None
            )
            .await
            .unwrap()
            .is_some()
        );
        let row = s.gate_row(gate).await.unwrap().unwrap();
        assert_eq!((row.state, row.commit_sha.as_deref()), (GateState::Merged, Some("commit")));
        assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);
        let attempts = s.gate_attempts(gate).await.unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!((attempts[0].attempt_no, attempts[0].state, attempts[0].dir_clean), (2, AttemptState::Merged, true));
        assert!(attempts[0].reason.contains("recovered legacy landing"));
        assert!(
            s.gate_attempt_legacy_merged(
                gate,
                "T-001",
                2,
                "gate/p",
                "b",
                "commit",
                &[],
                &TaskData::default(),
                None,
                None
            )
            .await
            .unwrap()
            .is_none()
        );
        // A legacy merge writes no new verdict when the caller passes none.
        assert_eq!(s.main_test(run).await.unwrap(), None);
    }

    #[tokio::test]
    async fn parallel_off_meta_round_trips() {
        let (_d, s, run, _gate) = fixture().await;
        assert!(!s.gate_parallel_off(run).await.unwrap());
        s.set_gate_parallel_off(run, true).await.unwrap();
        assert!(s.gate_parallel_off(run).await.unwrap());
        s.set_gate_parallel_off(run, false).await.unwrap();
        assert!(!s.gate_parallel_off(run).await.unwrap());
    }

    #[tokio::test]
    async fn open_and_waiting_entries_follow_active_attempts() {
        let (_d, s, run, gate) = fixture().await;
        assert_eq!(s.gate_open_entries(run).await.unwrap().len(), 1);
        assert_eq!(s.gate_waiting_entries(run).await.unwrap().len(), 1);
        let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
        assert_eq!(s.gate_open_entries(run).await.unwrap().len(), 1);
        assert!(s.gate_waiting_entries(run).await.unwrap().is_empty(), "an active attempt is not waiting");
        assert!(s.attempt_supersede(a.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
        assert_eq!(s.gate_waiting_entries(run).await.unwrap().len(), 1, "checking with no active attempt waits again");
    }

    #[tokio::test]
    async fn open_and_waiting_entries_never_walk_the_closed_ones() {
        let (_d, s, _run, _gate) = fixture().await;
        for sql in [open_entries_sql(), WAITING_ENTRIES.to_owned()] {
            let plan: Vec<String> =
                s.db.read(move |c| {
                    query_all(
                        c,
                        &format!("EXPLAIN QUERY PLAN {sql}"),
                        [1],
                        |r| r.get(3),
                        ("prepare a plan", "read a plan"),
                    )
                })
                .await
                .unwrap();
            assert!(plan.iter().any(|l| l.contains("gate_by_run (run_id=? AND state=?)")), "{plan:?}");
        }
    }

    #[tokio::test]
    async fn attempts_that_ended_lately_come_with_their_entry() {
        let (_d, s, run, gate) = fixture().await;
        let entered = s.gate_row(gate).await.unwrap().unwrap().entered_at;
        let old = claim(&s, gate, 0, "w-01", "d0", "b0", "fp").await.unwrap();
        assert!(s.attempt_supersede(old.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
        let ended = s.gate_attempt(old.id).await.unwrap().unwrap().ended_at.unwrap();
        // An attempt that still runs has not ended.
        assert!(claim(&s, gate, 1, "w-01", "d1", "b1", "fp").await.is_some());
        let since = async |at| s.gate_attempts_ended_since(run, at).await.unwrap();
        let found = since(ended).await;
        assert_eq!(found.iter().map(|(a, at)| (a.id, *at)).collect::<Vec<_>>(), [(old.id, entered)]);
        assert!(since(ended + 1).await.is_empty(), "an older one is left out");
        let on = async |worker| s.gate_work_on(worker).await.unwrap();
        assert_eq!((on("w-01").await, on("w-02").await), (1, 0), "the one that ended does not count");
        s.set_run_paused(run, true).await.unwrap();
        assert_eq!(on("w-01").await, 0, "of a run that is paused, none comes to its end");
        s.set_run_paused(run, false).await.unwrap();
        assert_eq!(on("w-01").await, 1);
    }
}
