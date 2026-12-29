//! Durable gate attempts (W4 Phase 1): one row per try of a gate entry, with conditional
//! transitions, an append-only history, and the strict terminal books that only an active attempt
//! can write.

mod claim;
mod cleanup;
mod end;
mod legacy;
mod progress;
mod read;
#[cfg(test)]
mod testkit;

pub use end::AttemptEnd;
pub(crate) use end::encode_unmerged_data;

use crate::{GateCheck, MainTest, Sql, Store, StoreError, TestCounts, UnknownValue, json_column};
use serde::{Deserialize, Serialize};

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

impl Store {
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
mod tests;
