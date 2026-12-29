//! Batched gate landing (W4 Phase 2): durable batch and member-entry rows with conditional
//! transitions and one strict transaction that lands every member together.
//!
//! Tree binding (audit P0-08): each member's checks, task done-test and audit ran on its
//! individual merge candidate (`gate_attempt.merged_sha`/`tree_sha`, copied into
//! `gate_batch_entry.attempt_merged_sha`/`attempt_tree_sha`); the batch's configured checks and
//! project done-test run once on the combined tree (`gate_batch.head_sha`/`tree_sha`, recorded in
//! `gate_batch.binding`). A landed member gate row keeps `commit_sha` = the landed batch head and
//! `checks_commit_sha`/`checks_tree_sha` = the exact individual commit/tree its checks covered, so
//! no row implies per-entry checks ever ran on the combined batch tree.
//!
//! Durable step branch (audit P0-09): [`Store::gate_batch_begin_step`] stores the step branch
//! (`branch` with `branch_pending = 1`) before the worker merge call;
//! [`Store::gate_batch_record_step`] advances `step`, `head_sha` and `tree_sha` and clears
//! `branch_pending` only after controller verification. Recovery reuses the stored branch and
//! exec ids when `branch_pending = 1`.
//!
//! A member that cannot be merged leaves the batch, and the others go on
//! ([`Store::gate_batch_leave_out`]): from then on it has no entry in it, and the binding record says
//! why.

mod cleanup;
mod create;
mod land;
mod read;
mod steps;
#[cfg(test)]
mod testkit;

use crate::query::query_one;
use crate::{GateCheck, MainTest, StoreError, TestCounts, UnknownValue, json_column};
use serde::{Deserialize, Serialize};

text_enum! {
    /// Where one gate batch stands.
    pub enum BatchState {
        /// Merging the member task branches into the combined chain.
        Constructing = "constructing",
        /// Running the project's checks and done-test on the combined tree.
        Checking = "checking",
        /// Everything passed; ready for the committer to land.
        Ready = "ready",
        /// The committer holds the landing lock and has started the CAS/books.
        Landing = "landing",
        Merged = "merged",
        Failed = "failed",
        Superseded = "superseded",
    }
}

impl BatchState {
    /// Whether the batch is active (occupies its run's one-active-batch slot).
    #[must_use]
    pub fn is_active(self) -> bool {
        matches!(self, Self::Constructing | Self::Checking | Self::Ready | Self::Landing)
    }

    /// Whether the batch has ended.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

/// How long each phase of a batch took, in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BatchTimings {
    pub merge_ms: u64,
    pub checks_ms: u64,
    pub done_test_ms: u64,
    pub landing_ms: u64,
}

/// One member's explicit tree-binding record (audit P0-08).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BatchMemberBinding {
    pub task_id: String,
    pub gate_id: i64,
    pub attempt_id: i64,
    /// The individual merge commit the member's checks, task done-test and audit covered.
    pub attempt_merged_sha: String,
    /// The individual merge tree those verdicts covered.
    pub attempt_tree_sha: String,
    pub task_tests: Option<TestCounts>,
    pub audits: u32,
}

/// The batch's explicit tree-binding record (audit P0-08): per-entry verdicts bind to each
/// member's attempt commit/tree; the batch's integration checks and project done-test bind to
/// `checks_commit_sha`/`checks_tree_sha` on the combined tree. `mode` is always `"separate"`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BatchBinding {
    pub mode: String,
    pub base_sha: String,
    pub plan_fp: String,
    pub checks_commit_sha: Option<String>,
    pub checks_tree_sha: Option<String>,
    pub main_test_commit: Option<String>,
    pub members: Vec<BatchMemberBinding>,
    /// Who was a member until git could not merge it with what was there.
    pub left_out: Vec<BatchLeftOut>,
    /// Who may take the place of a member that is left out, in this order. They are held for nobody: one
    /// that is in another batch by then takes no place here.
    pub spares: Vec<NewGateBatchEntry>,
}

/// A member that a batch goes on without.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BatchLeftOut {
    pub task_id: String,
    pub gate_id: i64,
    pub attempt_id: i64,
    /// It does not merge with main itself; else with members before it.
    pub with_main: bool,
    /// The tasks of these members.
    pub with: Vec<String>,
    /// The files in conflict. None when its work is there already.
    pub files: Vec<String>,
}

/// One durable gate batch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GateBatchRow {
    pub id: i64,
    pub run_id: i64,
    pub state: BatchState,
    pub base_sha: String,
    pub head_sha: Option<String>,
    pub tree_sha: Option<String>,
    pub plan_fp: String,
    pub worker_id: Option<String>,
    pub checkout_dir: String,
    /// The step branch recorded before the merge call when `branch_pending`; the last recorded
    /// step branch otherwise.
    pub branch: String,
    /// The step branch before `branch` (`into` for the pending/next step when it is not step 0).
    pub prev_branch: String,
    pub branch_pending: bool,
    /// Next step index / number of merged tasks.
    pub step: u32,
    pub checks: Vec<GateCheck>,
    pub sample: Option<TestCounts>,
    pub main_test: Option<MainTest>,
    pub timings: BatchTimings,
    pub binding: BatchBinding,
    pub reason: String,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub ready_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub dir_clean: bool,
}

/// One member of a batch: its gate entry, active attempt and exact checked candidate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateBatchEntryRow {
    pub batch_id: i64,
    pub gate_id: i64,
    pub attempt_id: i64,
    pub task_id: String,
    pub rank: u32,
    pub base_sha: String,
    pub task_head_sha: String,
    pub attempt_merged_sha: String,
    pub attempt_tree_sha: String,
    pub task_tests: Option<TestCounts>,
    pub audits: u32,
}

/// What the controller asks the store to put in a new batch. The store reads the attempt, gate
/// and task rows itself and copies the exact binding fields from them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewGateBatchEntry {
    pub gate_id: i64,
    pub attempt_id: i64,
    pub task_id: String,
    pub rank: u32,
}

const BATCH_COLS: &str = "id, run_id, state, base_sha, head_sha, tree_sha, plan_fp, worker_id, checkout_dir, branch, \
     prev_branch, branch_pending, step, checks, sample, main_test, timings, binding, reason, created_at, started_at, \
     ready_at, ended_at, dir_clean";

const ENTRY_COLS: &str = "batch_id, gate_id, attempt_id, task_id, rank, base_sha, task_head_sha, attempt_merged_sha, \
     attempt_tree_sha, task_tests, audits";

fn encode<T: Serialize>(value: &T, what: &'static str) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|_| StoreError::Encode(what))
}

fn json_opt<T: serde::de::DeserializeOwned>(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<T>> {
    let text: Option<String> = r.get(idx)?;
    match text {
        None => Ok(None),
        Some(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e))),
    }
}

fn batch_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<GateBatchRow> {
    let state: String = r.get(2)?;
    let state = state
        .parse::<BatchState>()
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e)))?;
    Ok(GateBatchRow {
        id: r.get(0)?,
        run_id: r.get(1)?,
        state,
        base_sha: r.get(3)?,
        head_sha: r.get(4)?,
        tree_sha: r.get(5)?,
        plan_fp: r.get(6)?,
        worker_id: r.get(7)?,
        checkout_dir: r.get(8)?,
        branch: r.get(9)?,
        prev_branch: r.get(10)?,
        branch_pending: r.get::<_, bool>(11)?,
        step: r.get(12)?,
        checks: json_column(r, 13)?,
        sample: json_opt(r, 14)?,
        main_test: json_opt(r, 15)?,
        timings: json_column(r, 16)?,
        binding: json_column(r, 17)?,
        reason: r.get(18)?,
        created_at: r.get(19)?,
        started_at: r.get(20)?,
        ready_at: r.get(21)?,
        ended_at: r.get(22)?,
        dir_clean: r.get::<_, bool>(23)?,
    })
}

fn entry_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<GateBatchEntryRow> {
    Ok(GateBatchEntryRow {
        batch_id: r.get(0)?,
        gate_id: r.get(1)?,
        attempt_id: r.get(2)?,
        task_id: r.get(3)?,
        rank: r.get(4)?,
        base_sha: r.get(5)?,
        task_head_sha: r.get(6)?,
        attempt_merged_sha: r.get(7)?,
        attempt_tree_sha: r.get(8)?,
        task_tests: json_opt(r, 9)?,
        audits: r.get(10)?,
    })
}

fn refused_none<T>(result: Result<T, StoreError>) -> Result<Option<T>, StoreError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(StoreError::Refused(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// What is known of a batch whose members are still being merged.
struct Constructing {
    run_id: i64,
    base_sha: String,
    step: u32,
    binding: BatchBinding,
}

impl Constructing {
    /// Refused when the batch is not constructing any more.
    fn read(c: &rusqlite::Connection, batch_id: i64) -> Result<Self, StoreError> {
        let row: Option<(i64, String, u32, String)> = query_one(
            c,
            "SELECT run_id, base_sha, step, binding FROM gate_batch WHERE id = ?1 AND state = 'constructing'",
            [batch_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            "read a constructing batch",
        )?;
        let Some((run_id, base_sha, step, binding)) = row else {
            return Err(StoreError::Refused("the batch is no longer constructing"));
        };
        let binding = serde_json::from_str(&binding).map_err(|_| StoreError::Encode("batch binding"))?;
        Ok(Self { run_id, base_sha, step, binding })
    }
}
