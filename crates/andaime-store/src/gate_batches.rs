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

use crate::query::{query_all, query_one};
use crate::{GateCheck, MainTest, Sql, Store, StoreError, TaskData, TestCounts, UnknownValue, json_column, now_ms};
use rusqlite::params;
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

/// Reads whether `entry` may be a member of a batch of the run: the head of its branch, and what its
/// verdicts are bound to.
fn new_member(
    c: &rusqlite::Connection,
    run_id: i64,
    entry: &NewGateBatchEntry,
) -> Result<(String, BatchMemberBinding), StoreError> {
    let gate: Option<(i64, String, String)> = query_one(
        c,
        "SELECT run_id, task_id, state FROM gate WHERE id = ?1",
        [entry.gate_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        "read a batch member's gate entry",
    )?;
    let Some((gate_run, gate_task, gate_state)) = gate else {
        return Err(StoreError::Refused("a batch member's gate entry does not exist"));
    };
    if gate_run != run_id || gate_task != entry.task_id || gate_state != "checking" {
        return Err(StoreError::Refused("a batch member's gate entry is not checking"));
    }
    let elsewhere: i64 = query_one(
        c,
        "SELECT EXISTS (SELECT 1 FROM gate_batch_entry e JOIN gate_batch b ON b.id = e.batch_id
                        WHERE e.gate_id = ?1 AND b.run_id = ?2
                          AND b.state IN ('constructing', 'checking', 'ready', 'landing'))",
        params![entry.gate_id, run_id],
        |r| r.get(0),
        "look for a batch member in another batch",
    )?
    .unwrap_or(0);
    if elsewhere != 0 {
        return Err(StoreError::Refused("a batch member is in another active batch"));
    }
    let task_state: Option<String> = query_one(
        c,
        "SELECT state FROM tasks WHERE id = ?1 AND run_id = ?2",
        params![entry.task_id, run_id],
        |r| r.get(0),
        "read a batch member's task",
    )?;
    if task_state.as_deref() != Some("gate") {
        return Err(StoreError::Refused("a batch member's task is not in the gate"));
    }
    #[allow(clippy::type_complexity)]
    let attempt: Option<(
        i64,
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<TestCounts>,
        u32,
    )> = query_one(
        c,
        "SELECT gate_id, run_id, task_id, state, task_head_sha, merged_sha, tree_sha, task_tests, audits
         FROM gate_attempt WHERE id = ?1",
        [entry.attempt_id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                json_opt(r, 7)?,
                r.get(8)?,
            ))
        },
        "read a batch member's attempt",
    )?;
    let Some((attempt_gate, attempt_run, attempt_task, attempt_state, task_head, merged, tree, task_tests, audits)) =
        attempt
    else {
        return Err(StoreError::Refused("a batch member's attempt does not exist"));
    };
    if attempt_gate != entry.gate_id
        || attempt_run != run_id
        || attempt_task != entry.task_id
        || attempt_state != "ready"
    {
        return Err(StoreError::Refused("a batch member's attempt is not ready"));
    }
    let (Some(task_head), Some(merged), Some(tree)) = (task_head, merged, tree) else {
        return Err(StoreError::Refused("a batch member's attempt has no recorded candidate"));
    };
    if task_head.is_empty() || merged.is_empty() || tree.is_empty() {
        return Err(StoreError::Refused("a batch member's attempt has an empty candidate"));
    }
    let active_attempt: Option<i64> = query_one(
        c,
        "SELECT id FROM gate_attempt WHERE gate_id = ?1 AND state IN ('running', 'ready', 'landing')",
        [entry.gate_id],
        |r| r.get(0),
        "read a batch member's active attempt",
    )?;
    if active_attempt != Some(entry.attempt_id) {
        return Err(StoreError::Refused("a batch member's attempt is not the entry's active attempt"));
    }
    let member = BatchMemberBinding {
        task_id: entry.task_id.clone(),
        gate_id: entry.gate_id,
        attempt_id: entry.attempt_id,
        attempt_merged_sha: merged,
        attempt_tree_sha: tree,
        task_tests,
        audits,
    };
    Ok((task_head, member))
}

/// Adds a member with the rank and the branch head `(rank, head)` to a batch on `base_sha`.
fn insert_member(
    c: &rusqlite::Connection,
    batch_id: i64,
    base_sha: &str,
    (rank, head): &(u32, String),
    bound: &BatchMemberBinding,
) -> Result<(), StoreError> {
    c.execute(
        "INSERT INTO gate_batch_entry
           (batch_id, gate_id, attempt_id, task_id, rank, base_sha, task_head_sha,
            attempt_merged_sha, attempt_tree_sha, task_tests, audits)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            batch_id,
            bound.gate_id,
            bound.attempt_id,
            bound.task_id,
            rank,
            base_sha,
            head,
            bound.attempt_merged_sha,
            bound.attempt_tree_sha,
            bound.task_tests.map(|c| encode(&c, "test counts")).transpose()?,
            bound.audits
        ],
    )
    .ctx("insert a gate batch entry")?;
    Ok(())
}

fn progress_key(gate_id: i64) -> String {
    format!("gate_progress.{gate_id}")
}

impl Store {
    /// The run's active batches (`constructing`, `checking`, `ready` or `landing`), the oldest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn active_gate_batches(&self, run_id: i64) -> Result<Vec<GateBatchRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {BATCH_COLS} FROM gate_batch
                         WHERE run_id = ?1 AND state IN ('constructing', 'checking', 'ready', 'landing')
                         ORDER BY id"
                    ),
                    [run_id],
                    batch_from_row,
                    ("prepare the active gate batches", "read the active gate batches"),
                )
            })
            .await
    }

    /// The first of [`Store::active_gate_batches`].
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn active_gate_batch(&self, run_id: i64) -> Result<Option<GateBatchRow>, StoreError> {
        Ok(self.active_gate_batches(run_id).await?.into_iter().next())
    }

    /// Whom the run's batches since `since` found at fault, and how many tasks they brought to main. A
    /// batch that fails with one member blames that one; with more, others follow that tell.
    ///
    /// # Errors
    /// The read failed.
    pub async fn gate_batch_faults(&self, run_id: i64, since: i64) -> Result<(u32, u32), StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "SELECT COALESCE(SUM(b.state = 'failed' AND (SELECT COUNT(*) FROM gate_batch_entry e
                                                                 WHERE e.batch_id = b.id) = 1), 0),
                            COALESCE(SUM(CASE WHEN b.state = 'merged' THEN b.step ELSE 0 END), 0)
                     FROM gate_batch b
                     WHERE b.run_id = ?1 AND b.state IN ('merged', 'failed') AND b.created_at >= ?2",
                    params![run_id, since],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "read whom the last gate batches blamed",
                )
            })
            .await
            .map(Option::unwrap_or_default)
    }

    /// When the run last landed anything after `since`, and why its batches failed after that, the newest
    /// first. Without a landing the first is `None`, and all since `since` count.
    ///
    /// # Errors
    /// The read failed.
    pub async fn failed_since_landing(
        &self,
        run_id: i64,
        since: i64,
    ) -> Result<(Option<i64>, Vec<(i64, String)>), StoreError> {
        self.db
            .read(move |c| {
                let landed: Option<i64> = query_one(
                    c,
                    "SELECT MAX(ended_at) FROM gate_attempt WHERE run_id = ?1 AND state = 'merged' AND ended_at >= ?2",
                    params![run_id, since],
                    |r| r.get(0),
                    "read when a run last landed",
                )?
                .flatten();
                let failed = query_all(
                    c,
                    "SELECT ended_at, reason FROM gate_batch
                     WHERE run_id = ?1 AND state = 'failed' AND ended_at > ?2 ORDER BY id DESC LIMIT 60",
                    params![run_id, landed.unwrap_or(since)],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare the read of failed batches", "read why the last batches failed"),
                )?;
                Ok((landed, failed))
            })
            .await
    }

    /// One batch by id.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_batch(&self, id: i64) -> Result<Option<GateBatchRow>, StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {BATCH_COLS} FROM gate_batch WHERE id = ?1"),
                    [id],
                    batch_from_row,
                    "read a gate batch",
                )
            })
            .await
    }

    /// Every batch of the run, oldest first (for history and metrics).
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_batches_for_run(&self, run_id: i64) -> Result<Vec<GateBatchRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {BATCH_COLS} FROM gate_batch WHERE run_id = ?1 ORDER BY id"),
                    [run_id],
                    batch_from_row,
                    ("prepare a run's gate batches", "list a run's gate batches"),
                )
            })
            .await
    }

    /// One batch's member entries, in batch rank order.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn gate_batch_entries(&self, batch_id: i64) -> Result<Vec<GateBatchEntryRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {ENTRY_COLS} FROM gate_batch_entry WHERE batch_id = ?1 ORDER BY rank, gate_id"),
                    [batch_id],
                    entry_from_row,
                    ("prepare batch entries", "list batch entries"),
                )
            })
            .await
    }

    /// Creates one batch of ready member attempts in a single transaction. Every member must be a
    /// `ready`, active attempt of an open gate entry whose task is in the gate, and carry its
    /// recorded candidate commit/tree. The main it was checked on may be older than `base_sha`, the
    /// one the batch is built on: the batch checks them together. The batch checkout
    /// directory is `{dir_prefix}{batch_id}.{ulid}`. A refused batch is `Ok(None)`.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_gate_batch(
        &self,
        run_id: i64,
        base_sha: &str,
        plan_fp: &str,
        worker: &str,
        dir_prefix: &str,
        ulid: &str,
        entries: &[NewGateBatchEntry],
    ) -> Result<Option<GateBatchRow>, StoreError> {
        if entries.is_empty() {
            return Ok(None);
        }
        let base_sha = base_sha.to_owned();
        let plan_fp = plan_fp.to_owned();
        let worker = worker.to_owned();
        let dir_prefix = dir_prefix.to_owned();
        let ulid = ulid.to_owned();
        let entries = entries.to_vec();
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let mut seen_gates = std::collections::HashSet::new();
                let mut seen_attempts = std::collections::HashSet::new();
                let mut seen_tasks = std::collections::HashSet::new();
                let mut members = Vec::with_capacity(entries.len());
                let mut bound = Vec::with_capacity(entries.len());
                for entry in &entries {
                    if !seen_gates.insert(entry.gate_id)
                        || !seen_attempts.insert(entry.attempt_id)
                        || !seen_tasks.insert(entry.task_id.clone())
                    {
                        return Err(StoreError::Refused("a batch member is repeated"));
                    }
                    let (task_head, member) = new_member(c, run_id, entry)?;
                    members.push((entry.rank, task_head));
                    bound.push(member);
                }
                let binding = BatchBinding {
                    mode: "separate".into(),
                    base_sha: base_sha.clone(),
                    plan_fp: plan_fp.clone(),
                    members: bound.clone(),
                    ..BatchBinding::default()
                };
                let binding = encode(&binding, "batch binding")?;
                c.execute(
                    "INSERT INTO gate_batch
                       (run_id, state, base_sha, plan_fp, worker_id, checkout_dir, branch, prev_branch,
                        branch_pending, step, checks, timings, binding, reason, created_at, started_at)
                     VALUES (?1, 'constructing', ?2, ?3, ?4, '', '', '', 0, 0, '[]', '{}', ?5, '', ?6, ?6)",
                    params![run_id, base_sha, plan_fp, worker, binding, now],
                )
                .ctx("insert a gate batch")?;
                let batch_id = c.last_insert_rowid();
                let checkout_dir = format!("{dir_prefix}{batch_id}.{ulid}");
                c.execute("UPDATE gate_batch SET checkout_dir = ?2 WHERE id = ?1", params![batch_id, checkout_dir])
                    .ctx("name a gate batch checkout")?;
                for (member, bound) in members.iter().zip(&bound) {
                    insert_member(c, batch_id, &base_sha, member, bound)?;
                }
                query_one(
                    c,
                    &format!("SELECT {BATCH_COLS} FROM gate_batch WHERE id = ?1"),
                    [batch_id],
                    batch_from_row,
                    "read a created gate batch",
                )?
                .ok_or(StoreError::Refused("the gate batch was not inserted"))
            })
            .await;
        refused_none(result)
    }

    /// Durably records the branch for `step` before the worker's merge call (audit P0-09):
    /// conditional on the batch still constructing at exactly `step` with no pending branch. The
    /// previous step branch is shifted into `prev_branch`.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_batch_begin_step(&self, batch_id: i64, step: u32, branch: &str) -> Result<bool, StoreError> {
        let branch = branch.to_owned();
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_batch SET prev_branch = branch, branch = ?2, branch_pending = 1
                         WHERE id = ?1 AND state = 'constructing' AND step = ?3 AND branch_pending = 0",
                        params![batch_id, branch, step],
                    )
                    .ctx("record a batch step branch")?;
                Ok(n == 1)
            })
            .await
    }

    /// Records a verified merge step: conditional on the batch constructing at `from_step` with
    /// the exact `branch` recorded by [`Store::gate_batch_begin_step`] still pending. Advances
    /// `step` to `from_step + 1`, stores the head/tree and clears `branch_pending`.
    ///
    /// # Errors
    /// The write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_batch_record_step(
        &self,
        batch_id: i64,
        from_step: u32,
        head_sha: &str,
        branch: &str,
        tree_sha: &str,
        worker: &str,
    ) -> Result<bool, StoreError> {
        let (head_sha, branch, tree_sha, worker) =
            (head_sha.to_owned(), branch.to_owned(), tree_sha.to_owned(), worker.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE gate_batch SET step = ?2, head_sha = ?3, tree_sha = ?4, branch = ?5,
                             branch_pending = 0, worker_id = ?6, started_at = COALESCE(started_at, ?7)
                         WHERE id = ?1 AND state = 'constructing' AND step = ?8 AND branch_pending = 1
                           AND branch = ?5",
                        params![
                            batch_id,
                            from_step.saturating_add(1),
                            head_sha,
                            tree_sha,
                            branch,
                            worker,
                            now,
                            from_step
                        ],
                    )
                    .ctx("record a verified batch step")?;
                Ok(n == 1)
            })
            .await
    }

    /// Stores who may take the place of a member of a constructing batch that is left out.
    ///
    /// # Errors
    /// The binding record cannot be read or encoded, or the write failed.
    pub async fn gate_batch_spares(&self, batch_id: i64, spares: &[NewGateBatchEntry]) -> Result<bool, StoreError> {
        let spares = spares.to_vec();
        let write = self.db.write(move |c| {
            let batch = Constructing::read(c, batch_id)?;
            let binding = BatchBinding { spares, ..batch.binding };
            let binding = encode(&binding, "batch binding")?;
            c.execute("UPDATE gate_batch SET binding = ?2 WHERE id = ?1", params![batch_id, binding])
                .ctx("store the spares of a batch")?;
            Ok(())
        });
        Ok(refused_none(write.await)?.is_some())
    }

    /// A constructing batch goes on without the member at `step`, which could not be merged: the first
    /// spare that may still be a member comes in at the end, and the step begins anew with whoever is there
    /// now. False, and nothing changed, when nobody would be left, or the batch is not at this step with
    /// this member.
    ///
    /// # Errors
    /// The binding record cannot be read or encoded, or the write failed.
    pub async fn gate_batch_leave_out(&self, batch_id: i64, step: u32, left: BatchLeftOut) -> Result<bool, StoreError> {
        let write = self.db.write(move |c| {
            let Constructing { run_id, base_sha, step: at, mut binding } = Constructing::read(c, batch_id)?;
            let entries = query_all(
                c,
                &format!("SELECT {ENTRY_COLS} FROM gate_batch_entry WHERE batch_id = ?1 ORDER BY rank, gate_id"),
                [batch_id],
                entry_from_row,
                ("prepare batch entries to part", "list batch entries to part"),
            )?;
            let member = usize::try_from(step).ok().and_then(|step| entries.get(step));
            if at != step || member.is_none_or(|m| m.attempt_id != left.attempt_id) {
                return Err(StoreError::Refused("the batch is not at this member"));
            }
            let mut comes = None;
            while comes.is_none() && !binding.spares.is_empty() {
                match new_member(c, run_id, &binding.spares.remove(0)) {
                    Ok(found) => comes = Some(found),
                    Err(StoreError::Refused(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            if comes.is_none() && entries.len() == 1 {
                return Err(StoreError::Refused("the batch has no other member"));
            }
            c.execute(
                "DELETE FROM gate_batch_entry WHERE batch_id = ?1 AND attempt_id = ?2",
                params![batch_id, left.attempt_id],
            )
            .ctx("leave a member out of a batch")?;
            binding.members.retain(|m| m.attempt_id != left.attempt_id);
            binding.left_out.push(left);
            if let Some((head, member)) = comes {
                // A rank names one member for good, for its merge is known by it.
                let ever = u32::try_from(binding.members.len() + binding.left_out.len()).unwrap_or(u32::MAX);
                let last = entries.last().map_or(0, |e| e.rank.saturating_add(1));
                insert_member(c, batch_id, &base_sha, &(ever.max(last), head), &member)?;
                binding.members.push(member);
            }
            let binding = encode(&binding, "batch binding")?;
            c.execute(
                "UPDATE gate_batch SET binding = ?2, branch_pending = 0,
                     branch = CASE WHEN branch_pending = 1 THEN prev_branch ELSE branch END
                 WHERE id = ?1",
                params![batch_id, binding],
            )
            .ctx("go on with a batch without a member")?;
            Ok(())
        });
        Ok(refused_none(write.await)?.is_some())
    }

    /// Moves a constructing batch whose last step is merged (no pending branch) to `checking`,
    /// storing the queued integration checks.
    ///
    /// # Errors
    /// The checks cannot be encoded, or the write failed.
    pub async fn gate_batch_begin_checks(&self, batch_id: i64, checks: &[GateCheck]) -> Result<bool, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_batch SET state = 'checking', checks = ?2
                         WHERE id = ?1 AND state = 'constructing' AND step > 0 AND branch_pending = 0",
                        params![batch_id, checks],
                    )
                    .ctx("start batch integration checks")?;
                Ok(n == 1)
            })
            .await
    }

    /// Updates the batch's integration checks while it is `checking`.
    ///
    /// # Errors
    /// The checks cannot be encoded, or the write failed.
    pub async fn gate_batch_checks(&self, batch_id: i64, checks: &[GateCheck]) -> Result<bool, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_batch SET checks = ?2 WHERE id = ?1 AND state = 'checking'",
                        params![batch_id, checks],
                    )
                    .ctx("store batch checks")?;
                Ok(n == 1)
            })
            .await
    }

    /// Marks a `checking` batch `ready`: stores its integration checks, final combined tree,
    /// project done-test counts/verdict and timings, and updates the binding record's batch-tree
    /// fields. Returns false when the batch is no longer checking.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn gate_batch_ready(
        &self,
        batch_id: i64,
        checks: &[GateCheck],
        tree_sha: &str,
        sample: Option<TestCounts>,
        main_test: Option<&MainTest>,
        timings: &BatchTimings,
    ) -> Result<bool, StoreError> {
        let checks = encode(&checks, "gate checks")?;
        let tree_sha = tree_sha.to_owned();
        let sample = sample.map(|c| encode(&c, "test counts")).transpose()?;
        let main_test = main_test.map(|m| encode(m, "main's done-test")).transpose()?;
        let timings = encode(timings, "batch timings")?;
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                let row: Option<(Option<String>, String)> = query_one(
                    c,
                    "SELECT head_sha, binding FROM gate_batch WHERE id = ?1 AND state = 'checking'",
                    [batch_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "read the batch being readied",
                )?;
                let Some((head_sha, binding_text)) = row else {
                    return Err(StoreError::Refused("the batch is no longer checking"));
                };
                let mut binding: BatchBinding =
                    serde_json::from_str(&binding_text).map_err(|_| StoreError::Encode("batch binding"))?;
                let verdict_commit: Option<String> =
                    main_test.as_deref().and_then(|t| serde_json::from_str::<MainTest>(t).ok()).map(|m| m.commit);
                binding.checks_commit_sha = head_sha;
                binding.checks_tree_sha = Some(tree_sha.clone());
                binding.main_test_commit = verdict_commit;
                let binding = encode(&binding, "batch binding")?;
                let n = c
                    .execute(
                        "UPDATE gate_batch
                         SET state = 'ready', checks = ?2, tree_sha = ?3, sample = ?4, main_test = ?5,
                             timings = ?6, binding = ?7, ready_at = ?8
                         WHERE id = ?1 AND state = 'checking'",
                        params![batch_id, checks, tree_sha, sample, main_test, timings, binding, now],
                    )
                    .ctx("mark a batch ready")?;
                if n != 1 {
                    return Err(StoreError::Refused("the batch is no longer checking"));
                }
                Ok(())
            })
            .await;
        match result {
            Ok(()) => Ok(true),
            Err(StoreError::Refused(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Supersedes an active batch (invalidated, stale or cancelled): the state becomes
    /// `superseded` and member attempts stay `ready`. Returns false when the
    /// batch was already terminal.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_batch_supersede(&self, batch_id: i64, reason: &str) -> Result<bool, StoreError> {
        let reason = reason.to_owned();
        self.db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE gate_batch SET state = 'superseded', reason = ?2, ended_at = ?3
                         WHERE id = ?1 AND state IN ('constructing', 'checking', 'ready', 'landing')",
                        params![batch_id, reason, now],
                    )
                    .ctx("supersede a gate batch")?;
                Ok(n == 1)
            })
            .await
    }

    /// Fails an active batch; its members stay `ready`. Returns false when the batch was already
    /// terminal.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_batch_fail(&self, batch_id: i64, reason: &str) -> Result<bool, StoreError> {
        let reason = reason.to_owned();
        self.db
            .write(move |c| {
                let now = now_ms();
                let n = c
                    .execute(
                        "UPDATE gate_batch SET state = 'failed', reason = ?2, ended_at = ?3
                         WHERE id = ?1 AND state IN ('constructing', 'checking', 'ready', 'landing')",
                        params![batch_id, reason, now],
                    )
                    .ctx("fail a gate batch")?;
                Ok(n == 1)
            })
            .await
    }

    /// Moves a `ready` batch to `landing` under the landing lock.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_batch_landing(&self, batch_id: i64) -> Result<bool, StoreError> {
        self.db
            .write(move |c| {
                let n = c
                    .execute("UPDATE gate_batch SET state = 'landing' WHERE id = ?1 AND state = 'ready'", [batch_id])
                    .ctx("mark a gate batch landing")?;
                Ok(n == 1)
            })
            .await
    }

    /// Puts a `landing` batch back to `ready` (a failed CAS before books).
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_batch_back_to_ready(&self, batch_id: i64) -> Result<bool, StoreError> {
        self.db
            .write(move |c| {
                let n = c
                    .execute("UPDATE gate_batch SET state = 'ready' WHERE id = ?1 AND state = 'landing'", [batch_id])
                    .ctx("put a gate batch back to ready")?;
                Ok(n == 1)
            })
            .await
    }

    /// Stores a batch's timings while it is active.
    ///
    /// # Errors
    /// The timings cannot be encoded, or the write failed.
    pub async fn gate_batch_timings(&self, batch_id: i64, timings: &BatchTimings) -> Result<bool, StoreError> {
        let timings = encode(timings, "batch timings")?;
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "UPDATE gate_batch SET timings = ?2
                         WHERE id = ?1 AND state IN ('constructing', 'checking', 'ready', 'landing')",
                        params![batch_id, timings],
                    )
                    .ctx("store batch timings")?;
                Ok(n == 1)
            })
            .await
    }

    /// Lands every member of a batch in one strict transaction: each member attempt, gate entry
    /// and task move to `merged` (the gate row keeps the member's individual checks and records
    /// `checks_commit_sha`/`checks_tree_sha` as the member's checked candidate, while
    /// `commit_sha` is the batch head), one test sample and one main verdict are written, and
    /// `refresh_ready` returns the newly ready task ids. A retry of an already merged batch at
    /// the same commit is idempotent and adds nothing; any state mismatch rolls everything back
    /// and returns `Ok(None)`.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    pub async fn gate_batch_merged(
        &self,
        batch_id: i64,
        commit: &str,
        sample: Option<TestCounts>,
        main_test: Option<&MainTest>,
    ) -> Result<Option<Vec<String>>, StoreError> {
        let commit = commit.to_owned();
        let caller_main = main_test.cloned();
        let result = self
            .db
            .write(move |c| {
                let now = now_ms();
                #[allow(clippy::type_complexity)]
                let batch: Option<(
                    i64,
                    String,
                    String,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                )> = query_one(
                    c,
                    "SELECT run_id, state, base_sha, head_sha, tree_sha, sample, main_test
                         FROM gate_batch WHERE id = ?1",
                    [batch_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
                    "read the batch being merged",
                )?;
                let Some((run_id, state, base_sha, head_sha, batch_tree, stored_sample, stored_main)) = batch else {
                    return Err(StoreError::Refused("the gate batch does not exist"));
                };
                if state == "merged" {
                    return match head_sha.as_deref() {
                        Some(head) if head == commit => Ok(Vec::new()),
                        _ => Err(StoreError::Refused("the batch was already merged elsewhere")),
                    };
                }
                if state != "ready" && state != "landing" {
                    return Err(StoreError::Refused("the batch is not ready to merge"));
                }
                if head_sha.as_deref() != Some(commit.as_str()) {
                    return Err(StoreError::Refused("the commit is not the batch head"));
                }
                let entries = query_all(
                    c,
                    &format!("SELECT {ENTRY_COLS} FROM gate_batch_entry WHERE batch_id = ?1 ORDER BY rank, gate_id"),
                    [batch_id],
                    entry_from_row,
                    ("prepare batch entries to merge", "list batch entries to merge"),
                )?;
                if entries.is_empty() {
                    return Err(StoreError::Refused("the batch has no entries"));
                }
                for entry in &entries {
                    if entry.base_sha != base_sha {
                        return Err(StoreError::Refused("a batch member has another base"));
                    }
                    #[allow(clippy::type_complexity)]
                    let attempt: Option<(
                        i64,
                        i64,
                        String,
                        String,
                        Option<String>,
                        Option<String>,
                        Option<String>,
                        String,
                        Option<TestCounts>,
                    )> = query_one(
                        c,
                        "SELECT gate_id, run_id, task_id, state, task_head_sha, merged_sha, tree_sha, checks, task_tests
                         FROM gate_attempt WHERE id = ?1",
                        [entry.attempt_id],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                                r.get(6)?,
                                r.get(7)?,
                                json_opt(r, 8)?,
                            ))
                        },
                        "read a batch member attempt",
                    )?;
                    let Some((
                        attempt_gate,
                        attempt_run,
                        attempt_task,
                        attempt_state,
                        task_head,
                        merged_sha,
                        tree_sha,
                        checks,
                        task_tests,
                    )) = attempt
                    else {
                        return Err(StoreError::Refused("a batch member attempt does not exist"));
                    };
                    if attempt_gate != entry.gate_id
                        || attempt_run != run_id
                        || attempt_task != entry.task_id
                        || !matches!(attempt_state.as_str(), "ready" | "landing")
                    {
                        return Err(StoreError::Refused("a batch member attempt is not ready to merge"));
                    }
                    if task_head.as_deref() != Some(entry.task_head_sha.as_str()) {
                        return Err(StoreError::Refused("a batch member candidate moved"));
                    }
                    if entry.attempt_merged_sha.is_empty()
                        || entry.attempt_tree_sha.is_empty()
                        || merged_sha.as_deref() != Some(entry.attempt_merged_sha.as_str())
                        || tree_sha.as_deref() != Some(entry.attempt_tree_sha.as_str())
                    {
                        return Err(StoreError::Refused("a batch member's verdict tree binding changed"));
                    }
                    let gate: Option<(String, String)> = query_one(
                        c,
                        "SELECT state, task_id FROM gate WHERE id = ?1",
                        [entry.gate_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                        "read a batch member gate entry",
                    )?;
                    let Some((gate_state, gate_task)) = gate else {
                        return Err(StoreError::Refused("a batch member gate entry does not exist"));
                    };
                    if gate_state != "queued" && gate_state != "checking" || gate_task != entry.task_id {
                        return Err(StoreError::Refused("a batch member gate entry moved"));
                    }
                    let task: Option<(String, String)> = query_one(
                        c,
                        "SELECT state, data FROM tasks WHERE id = ?1 AND run_id = ?2",
                        params![entry.task_id, run_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                        "read a batch member task",
                    )?;
                    let Some((task_state, data)) = task else {
                        return Err(StoreError::Refused("a batch member task does not exist"));
                    };
                    if task_state != "gate" {
                        return Err(StoreError::Refused("a batch member task is not in the gate"));
                    }
                    let mut data: TaskData =
                        serde_json::from_str(&data).map_err(|_| StoreError::Encode("task data"))?;
                    if let Some(tests) = task_tests.or(entry.task_tests) {
                        data.tests = Some(tests);
                    }
                    let data = serde_json::to_string(&data).map_err(|_| StoreError::Encode("task data"))?;
                    let n = c
                        .execute(
                            "UPDATE gate_attempt SET state = 'merged', reason = '', ended_at = ?2
                             WHERE id = ?1 AND state IN ('ready', 'landing')",
                            params![entry.attempt_id, now],
                        )
                        .ctx("merge a batch member attempt")?;
                    if n != 1 {
                        return Err(StoreError::Refused("a batch member attempt was not ready"));
                    }
                    let n = c
                        .execute(
                            "UPDATE gate SET state = 'merged', checks = ?2, reason = '', commit_sha = ?3,
                                 checks_commit_sha = ?4, checks_tree_sha = ?5,
                                 started_at = COALESCE(started_at, ?6), done_at = ?6
                             WHERE id = ?1 AND state IN ('queued', 'checking')",
                            params![
                                entry.gate_id,
                                checks,
                                commit,
                                entry.attempt_merged_sha,
                                entry.attempt_tree_sha,
                                now
                            ],
                        )
                        .ctx("merge a batch member gate entry")?;
                    if n != 1 {
                        return Err(StoreError::Refused("a batch member gate entry moved"));
                    }
                    let n = c
                        .execute(
                            "UPDATE tasks SET state = 'merged', data = ?2, updated_at = ?3
                             WHERE id = ?1 AND state = 'gate'",
                            params![entry.task_id, data, now],
                        )
                        .ctx("merge a batch member task")?;
                    if n != 1 {
                        return Err(StoreError::Refused("a batch member task moved"));
                    }
                    crate::claims::deactivate(c, &entry.task_id, now)?;
                    c.execute("DELETE FROM meta WHERE key = ?1", [progress_key(entry.gate_id)])
                        .ctx("drop gate progress")?;
                }
                // Effective sample/verdict: the caller's, else the batch row's recorded values;
                // the main verdict is written only when bound to the exact head commit.
                let stored_sample: Option<TestCounts> =
                    stored_sample.as_deref().and_then(|text| serde_json::from_str(text).ok());
                let effective_sample = sample.or(stored_sample);
                let mut verdict: Option<MainTest> = caller_main.filter(|m| m.commit == commit);
                if verdict.is_none()
                    && let Some(text) = stored_main
                    && let Ok(m) = serde_json::from_str::<MainTest>(&text)
                    && m.commit == commit
                {
                    verdict = Some(m);
                }
                let sample_text = effective_sample.map(|s| encode(&s, "test counts")).transpose()?;
                let main_text = verdict.as_ref().map(|m| encode(m, "main's done-test")).transpose()?;
                let binding_text: String = query_one(
                    c,
                    "SELECT binding FROM gate_batch WHERE id = ?1",
                    [batch_id],
                    |r| r.get(0),
                    "read the batch binding",
                )?
                .ok_or(StoreError::Refused("the batch disappeared"))?;
                let mut binding: BatchBinding =
                    serde_json::from_str(&binding_text).map_err(|_| StoreError::Encode("batch binding"))?;
                binding.checks_commit_sha = Some(commit.clone());
                binding.checks_tree_sha = batch_tree;
                binding.main_test_commit = verdict.as_ref().map(|m| m.commit.clone());
                let binding = encode(&binding, "batch binding")?;
                let n = c
                    .execute(
                        "UPDATE gate_batch SET state = 'merged', sample = ?2, main_test = ?3, binding = ?5,
                             ended_at = ?4
                         WHERE id = ?1 AND state IN ('ready', 'landing')",
                        params![batch_id, sample_text, main_text, now, binding],
                    )
                    .ctx("merge a gate batch")?;
                if n != 1 {
                    return Err(StoreError::Refused("the gate batch moved"));
                }
                if let Some(s) = effective_sample {
                    c.execute(
                        "INSERT INTO test_samples (run_id, at, passing, defined) VALUES (?1, ?2, ?3, ?4)",
                        params![run_id, now, s.passed, s.passed.saturating_add(s.failed)],
                    )
                    .ctx("add a batch test sample")?;
                }
                if let Some(test) = &verdict {
                    crate::runs::put_main_test(c, run_id, test)?;
                }
                crate::tasks::refresh_ready(c, run_id)
            })
            .await;
        refused_none(result)
    }

    /// Terminal batches of `project` whose checkout directory has not been cleaned, whose end is
    /// at least `ended_before_ms` old, whose worker is in `workers` and whose id is not in
    /// `exclude`, oldest first, at most `limit`. Active batches are never listed.
    ///
    /// # Errors
    /// The data cannot be encoded, or the read failed or a row is corrupt.
    pub async fn gate_batches_to_clean(
        &self,
        project: &str,
        workers: &[String],
        exclude: &[i64],
        ended_before_ms: i64,
        limit: u32,
    ) -> Result<Vec<GateBatchRow>, StoreError> {
        let project = project.to_owned();
        let workers = serde_json::to_string(workers).map_err(|_| StoreError::Encode("the cleanup workers"))?;
        let exclude = serde_json::to_string(exclude).map_err(|_| StoreError::Encode("the cleanup exclusions"))?;
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {BATCH_COLS} FROM gate_batch
                         WHERE run_id IN (SELECT id FROM runs WHERE project = ?1)
                           AND state IN ('merged', 'failed', 'superseded') AND dir_clean = 0
                           AND ended_at IS NOT NULL AND ended_at <= ?2
                           AND worker_id IN (SELECT value FROM json_each(?3))
                           AND id NOT IN (SELECT value FROM json_each(?4))
                         ORDER BY ended_at, id LIMIT ?5"
                    ),
                    params![project, ended_before_ms, workers, exclude, limit],
                    batch_from_row,
                    ("prepare batches to clean", "list batches to clean"),
                )
            })
            .await
    }

    /// Marks a batch's checkout directory cleaned.
    ///
    /// # Errors
    /// The write failed.
    pub async fn gate_batch_mark_dir_clean(&self, batch_id: i64) -> Result<(), StoreError> {
        self.db
            .write(move |c| {
                c.execute("UPDATE gate_batch SET dir_clean = 1 WHERE id = ?1", [batch_id])
                    .ctx("mark a batch directory clean")
                    .map(drop)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;
    use crate::{AttemptCarry, AttemptState, GateState, NewTask, TaskState};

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

    async fn fixture(n: usize) -> (tempfile::TempDir, Store, i64, Vec<i64>) {
        let (dir, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        let tasks: Vec<NewTask> = (0..n).map(|i| new_task(&format!("t{i}"))).collect();
        s.add_tasks(run, tasks).await.unwrap().unwrap();
        let mut gates = Vec::new();
        for i in 0..n {
            gates.push(s.gate_enter(run, &format!("T-00{}", i + 1)).await.unwrap());
        }
        (dir, s, run, gates)
    }

    #[allow(clippy::too_many_arguments)]
    async fn ready_attempt(
        s: &Store,
        gate_id: i64,
        task_id: &str,
        slot: u32,
        worker: &str,
        base: &str,
        head: &str,
        merged: &str,
        tree: &str,
        checks: &[GateCheck],
        tests: Option<TestCounts>,
        audits: u32,
    ) -> crate::GateAttemptRow {
        let no = s.gate_attempt_next_no(gate_id).await.unwrap();
        let dir = format!("gate-attempts/p/{gate_id}.{no}.x");
        let branch = format!("gate/{task_id}.{gate_id}.{no}.x");
        let attempt = s
            .claim_gate_attempt(gate_id, no, slot, worker, &dir, &branch, "fp", "", AttemptCarry::default())
            .await
            .unwrap()
            .expect("claimed");
        assert!(s.attempt_record_candidate(attempt.id, base, head, merged, tree).await.unwrap());
        if audits > 0 {
            assert!(
                s.attempt_progress(attempt.id, checks, audits, 0, &BatchTimings::default().into_attempt())
                    .await
                    .unwrap()
            );
        }
        assert!(
            s.attempt_ready(attempt.id, checks, tests, None, None, &BatchTimings::default().into_attempt())
                .await
                .unwrap()
        );
        s.gate_attempt(attempt.id).await.unwrap().unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    async fn make_batch(s: &Store, run_id: i64, gates: &[i64], attempts: &[crate::GateAttemptRow]) -> GateBatchRow {
        let entries: Vec<NewGateBatchEntry> = gates
            .iter()
            .zip(attempts)
            .enumerate()
            .map(|(i, (gate, attempt))| NewGateBatchEntry {
                gate_id: *gate,
                attempt_id: attempt.id,
                task_id: attempt.task_id.clone(),
                rank: u32::try_from(i).unwrap(),
            })
            .collect();
        s.create_gate_batch(run_id, "base", "fp", "w-01", "gate-batches/p/", "ulid", &entries)
            .await
            .unwrap()
            .expect("a batch")
    }

    fn pass_check(name: &str) -> GateCheck {
        GateCheck { name: name.into(), state: "pass".into(), ..GateCheck::default() }
    }

    #[tokio::test]
    async fn one_active_batch_per_run_is_enforced_and_creation_copies_binding() {
        let (_d, s, run, gates) = fixture(2).await;
        let a = ready_attempt(
            &s,
            gates[0],
            "T-001",
            0,
            "w-01",
            "base",
            "head1",
            "merged1",
            "tree1",
            &[pass_check("build")],
            Some(TestCounts { passed: 2, failed: 0 }),
            1,
        )
        .await;
        let b = ready_attempt(
            &s,
            gates[1],
            "T-002",
            1,
            "w-02",
            "base",
            "head2",
            "merged2",
            "tree2",
            &[pass_check("build")],
            None,
            2,
        )
        .await;
        let entries = vec![
            NewGateBatchEntry { gate_id: gates[0], attempt_id: a.id, task_id: "T-001".into(), rank: 0 },
            NewGateBatchEntry { gate_id: gates[1], attempt_id: b.id, task_id: "T-002".into(), rank: 1 },
        ];
        let batch = s
            .create_gate_batch(run, "base", "fp", "w-01", "gate-batches/p/", "ulid", &entries)
            .await
            .unwrap()
            .expect("batch");
        assert_eq!(batch.state, BatchState::Constructing);
        assert_eq!(batch.checkout_dir, format!("gate-batches/p/{}.ulid", batch.id));
        assert_eq!(batch.branch, "");
        assert!(!batch.branch_pending);
        assert_eq!((batch.step, batch.base_sha.as_str()), (0, "base"));
        assert_eq!(batch.binding.mode, "separate");
        assert_eq!(batch.binding.members.len(), 2);
        assert_eq!(batch.binding.members[0].attempt_tree_sha, "tree1");
        assert_eq!(batch.binding.members[1].attempt_merged_sha, "merged2");
        assert_eq!(batch.binding.members[0].task_tests, Some(TestCounts { passed: 2, failed: 0 }));
        assert_eq!(batch.binding.members[1].audits, 2);
        let got = s.gate_batch_entries(batch.id).await.unwrap();
        assert_eq!(got.iter().map(|e| e.rank).collect::<Vec<_>>(), [0, 1]);
        assert_eq!((got[0].attempt_merged_sha.as_str(), got[0].attempt_tree_sha.as_str()), ("merged1", "tree1"));
        assert_eq!(got[0].task_head_sha, "head1");
        assert_eq!(s.active_gate_batch(run).await.unwrap().unwrap().id, batch.id);

        // Nobody is in two active batches.
        assert!(
            s.create_gate_batch(run, "base", "fp", "w-02", "gate-batches/p/", "x", &entries).await.unwrap().is_none()
        );
    }

    /// What passed on an older main stays passed: the batch merges it onto its own base and checks
    /// that. Only what is ready may join.
    #[tokio::test]
    async fn members_keep_the_base_they_passed_on_and_must_be_ready() {
        let (_d, s, run, gates) = fixture(2).await;
        let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
        let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "older", "h2", "m2", "t2", &[], None, 0).await;
        let entries = vec![
            NewGateBatchEntry { gate_id: gates[0], attempt_id: a.id, task_id: "T-001".into(), rank: 0 },
            NewGateBatchEntry { gate_id: gates[1], attempt_id: b.id, task_id: "T-002".into(), rank: 1 },
        ];
        let create = async |entries| {
            s.create_gate_batch(run, "main", "fp", "w-01", "gate-batches/p/", "x", entries).await.unwrap()
        };
        let batch = create(&entries).await.expect("neither was built on the batch's base");
        assert_eq!(batch.base_sha, "main");
        let base = async |id| s.gate_attempt(id).await.unwrap().unwrap().base_sha;
        assert_eq!((base(a.id).await.as_deref(), base(b.id).await.as_deref()), (Some("base"), Some("older")));
        assert!(s.gate_batch_supersede(batch.id, "again").await.unwrap());
        assert!(s.attempt_supersede(b.id, "main_moved_sibling", "moved", 1, 0, 0).await.unwrap().is_some());
        assert!(create(&entries).await.is_none(), "one of them ended");
    }

    /// Five ready members of one run, by their gate entry.
    async fn five(s: &Store, gates: &[i64]) -> Vec<crate::GateAttemptRow> {
        let mut attempts = Vec::new();
        for (i, gate) in gates.iter().enumerate() {
            let (task, slot) = (format!("T-00{}", i + 1), u32::try_from(i).unwrap());
            let [head, merged, tree] = ["h", "m", "t"].map(|what| format!("{what}{}", i + 1));
            let ready = ready_attempt(s, *gate, &task, slot, "w-01", "base", &head, &merged, &tree, &[], None, 0);
            attempts.push(ready.await);
        }
        attempts
    }

    fn left(attempt: &crate::GateAttemptRow, with: &[&str]) -> BatchLeftOut {
        BatchLeftOut {
            task_id: attempt.task_id.clone(),
            gate_id: attempt.gate_id,
            attempt_id: attempt.id,
            with_main: with.is_empty(),
            with: with.iter().map(|task| (*task).to_owned()).collect(),
            files: vec!["app.py".into()],
        }
    }

    #[tokio::test]
    async fn a_member_that_does_not_fit_leaves_and_a_spare_takes_its_place() {
        let (_d, s, run, gates) = fixture(5).await;
        let all = five(&s, &gates).await;
        let batch = make_batch(&s, run, &gates[..2], &all[..2]).await;
        let spare = |i: usize| NewGateBatchEntry {
            gate_id: gates[i],
            attempt_id: all[i].id,
            task_id: all[i].task_id.clone(),
            rank: 0,
        };
        assert!(s.gate_batch_spares(batch.id, &[spare(2), spare(3), spare(4)]).await.unwrap());
        // The spares are held for nobody: another batch has the first one by now.
        let other = make_batch(&s, run, &gates[2..3], &all[2..3]).await;

        assert!(s.gate_batch_begin_step(batch.id, 0, "gate/b.1.0.x").await.unwrap());
        assert!(!s.gate_batch_leave_out(batch.id, 0, left(&all[1], &[])).await.unwrap(), "it is not at this step");
        assert!(s.gate_batch_record_step(batch.id, 0, "c1", "gate/b.1.0.x", "t1", "w-01").await.unwrap());
        assert!(s.gate_batch_begin_step(batch.id, 1, "gate/b.1.1.x").await.unwrap());
        assert!(s.gate_batch_leave_out(batch.id, 1, left(&all[1], &["T-001"])).await.unwrap());
        assert!(!s.gate_batch_leave_out(batch.id, 1, left(&all[1], &["T-001"])).await.unwrap(), "it is gone");
        let members = async || {
            let entries = s.gate_batch_entries(batch.id).await.unwrap();
            entries.into_iter().map(|e| (e.task_id, e.rank)).collect::<Vec<_>>()
        };
        assert_eq!(members().await, [("T-001".to_owned(), 0), ("T-004".to_owned(), 2)]);
        let row = s.gate_batch(batch.id).await.unwrap().unwrap();
        assert_eq!(
            (row.step, row.branch.as_str(), row.branch_pending),
            (1, "gate/b.1.0.x", false),
            "the step begins anew"
        );
        assert_eq!(row.binding.members.iter().map(|m| m.attempt_id).collect::<Vec<_>>(), [all[0].id, all[3].id]);
        assert_eq!(row.binding.left_out, [left(&all[1], &["T-001"])]);

        // It is free for another batch, and it is not in this one twice.
        let next = make_batch(&s, run, &gates[1..2], &all[1..2]).await;
        assert!(s.gate_batch_begin_step(batch.id, 1, "gate/b.1.1.y").await.unwrap());
        assert!(s.gate_batch_leave_out(batch.id, 1, left(&all[3], &["T-001"])).await.unwrap());
        assert_eq!(members().await, [("T-001".to_owned(), 0), ("T-005".to_owned(), 3)], "no rank names two");
        // Without another spare the batch goes on with who is left, as long as somebody is.
        assert!(s.gate_batch_leave_out(batch.id, 1, left(&all[4], &["T-001"])).await.unwrap());
        assert_eq!(members().await, [("T-001".to_owned(), 0)]);
        assert!(!s.gate_batch_leave_out(next.id, 0, left(&all[1], &[])).await.unwrap(), "nobody would be left");
        assert_eq!(s.gate_batch_entries(next.id).await.unwrap().len(), 1);

        // Once it is checked nobody comes or goes, and it lands with those that are in it.
        assert!(s.gate_batch_begin_checks(batch.id, &[]).await.unwrap());
        assert!(!s.gate_batch_leave_out(batch.id, 1, left(&all[0], &[])).await.unwrap());
        assert!(!s.gate_batch_spares(batch.id, &[spare(3)]).await.unwrap());
        assert!(s.gate_batch_ready(batch.id, &[], "t1", None, None, &BatchTimings::default()).await.unwrap());
        assert!(s.gate_batch_merged(batch.id, "c1", None, None).await.unwrap().is_some());
        let state = async |i: usize| s.gate_attempt(all[i].id).await.unwrap().unwrap().state;
        assert_eq!((state(0).await, state(3).await), (crate::AttemptState::Merged, crate::AttemptState::Ready));
        let row = s.gate_batch(batch.id).await.unwrap().unwrap();
        assert_eq!(row.binding.left_out.len(), 3, "who left stays on record");
        assert_eq!(
            s.active_gate_batches(run).await.unwrap().iter().map(|b| b.id).collect::<Vec<_>>(),
            [other.id, next.id]
        );
    }

    #[tokio::test]
    async fn step_branch_is_durable_conditional_and_before_record() {
        let (_d, s, run, gates) = fixture(2).await;
        let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
        let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
        let batch = make_batch(&s, run, &gates, &[a.clone(), b.clone()]).await;

        // Recording a step before its branch is durably stored is refused.
        assert!(!s.gate_batch_record_step(batch.id, 0, "m1", "gate/b.1.0.x", "t1", "w-01").await.unwrap());
        // Wrong step or wrong branch is refused by begin_step.
        assert!(!s.gate_batch_begin_step(batch.id, 1, "gate/b.1.0.x").await.unwrap());
        assert!(s.gate_batch_begin_step(batch.id, 0, "gate/b.1.0.x").await.unwrap());
        let row = s.gate_batch(batch.id).await.unwrap().unwrap();
        assert_eq!((row.branch.as_str(), row.branch_pending, row.step), ("gate/b.1.0.x", true, 0));
        // The pending branch cannot be replaced by a different branch.
        assert!(!s.gate_batch_begin_step(batch.id, 0, "gate/b.1.0.y").await.unwrap());
        // Record with a different branch/step fails; the right one advances the step and clears pending.
        assert!(!s.gate_batch_record_step(batch.id, 0, "m1", "gate/b.1.0.y", "t1", "w-01").await.unwrap());
        assert!(!s.gate_batch_record_step(batch.id, 1, "m1", "gate/b.1.0.x", "t1", "w-01").await.unwrap());
        assert!(s.gate_batch_record_step(batch.id, 0, "m1", "gate/b.1.0.x", "t1", "w-01").await.unwrap());
        let row = s.gate_batch(batch.id).await.unwrap().unwrap();
        assert_eq!(
            (row.step, row.head_sha.as_deref(), row.tree_sha.as_deref(), row.branch_pending),
            (1, Some("m1"), Some("t1"), false)
        );
        // The next step begins a fresh branch and records the next commit.
        assert!(s.gate_batch_begin_step(batch.id, 1, "gate/b.1.1.y").await.unwrap());
        assert!(s.gate_batch_record_step(batch.id, 1, "m2", "gate/b.1.1.y", "t2", "w-01").await.unwrap());
        let row = s.gate_batch(batch.id).await.unwrap().unwrap();
        assert_eq!((row.step, row.head_sha.as_deref(), row.branch.as_str()), (2, Some("m2"), "gate/b.1.1.y"));
        // Checks begin only when no step is pending; checks/ready are conditional.
        assert!(s.gate_batch_begin_checks(batch.id, &[pass_check("build")]).await.unwrap());
        let row = s.gate_batch(batch.id).await.unwrap().unwrap();
        assert_eq!((row.state, row.step), (BatchState::Checking, 2));
        assert!(!s.gate_batch_begin_checks(batch.id, &[]).await.unwrap(), "checks start only once");
        assert!(s.gate_batch_checks(batch.id, &[pass_check("build")]).await.unwrap());
        let timings = BatchTimings { merge_ms: 7, ..BatchTimings::default() };
        assert!(s.gate_batch_ready(batch.id, &[pass_check("build")], "t2", None, None, &timings).await.unwrap());
        let ready = s.gate_batch(batch.id).await.unwrap().unwrap();
        assert_eq!(
            (ready.state, ready.tree_sha.as_deref(), ready.timings.merge_ms),
            (BatchState::Ready, Some("t2"), 7)
        );
        assert_eq!(ready.binding.checks_commit_sha.as_deref(), Some("m2"));
        assert_eq!(ready.binding.checks_tree_sha.as_deref(), Some("t2"));
        assert!(!s.gate_batch_checks(batch.id, &[]).await.unwrap(), "not checking anymore");
        assert!(!s.gate_batch_ready(batch.id, &[], "t2", None, None, &timings).await.unwrap());
        // Landing transition and back-to-ready are conditional.
        assert!(s.gate_batch_landing(batch.id).await.unwrap());
        assert!(!s.gate_batch_landing(batch.id).await.unwrap());
        assert!(s.gate_batch_back_to_ready(batch.id).await.unwrap());
        assert!(!s.gate_batch_back_to_ready(batch.id).await.unwrap());
    }

    trait ToAttempt {
        fn into_attempt(self) -> crate::AttemptTimings;
    }
    impl ToAttempt for BatchTimings {
        fn into_attempt(self) -> crate::AttemptTimings {
            crate::AttemptTimings {
                merge_ms: self.merge_ms,
                checks_ms: self.checks_ms,
                done_test_ms: self.done_test_ms,
                audit_ms: 0,
                landing_ms: self.landing_ms,
            }
        }
    }

    #[tokio::test]
    async fn gate_batch_merged_marks_all_entries_atomically_and_is_idempotent() {
        let (_d, s, run, gates) = fixture(2).await;
        let a = ready_attempt(
            &s,
            gates[0],
            "T-001",
            0,
            "w-01",
            "base",
            "h1",
            "m1",
            "tree1",
            &[pass_check("build")],
            Some(TestCounts { passed: 3, failed: 0 }),
            1,
        )
        .await;
        let b = ready_attempt(
            &s,
            gates[1],
            "T-002",
            1,
            "w-02",
            "base",
            "h2",
            "m2",
            "tree2",
            &[pass_check("build")],
            None,
            1,
        )
        .await;
        // T-003 waits on T-001: it becomes ready when the batch lands.
        let dep = NewTask {
            key: "dep".into(),
            cluster: "build".into(),
            title: "dep".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: vec!["T-001".into()],
            data: TaskData::default(),
        };
        s.add_tasks(run, vec![dep]).await.unwrap().unwrap();
        let batch = make_batch(&s, run, &gates, &[a.clone(), b.clone()]).await;
        assert!(s.gate_batch_begin_step(batch.id, 0, "gate/b.x.0.a").await.unwrap());
        assert!(s.gate_batch_record_step(batch.id, 0, "m1", "gate/b.x.0.a", "tree1", "w-01").await.unwrap());
        assert!(s.gate_batch_begin_step(batch.id, 1, "gate/b.x.1.b").await.unwrap());
        assert!(s.gate_batch_record_step(batch.id, 1, "m2", "gate/b.x.1.b", "tree2", "w-01").await.unwrap());
        assert!(s.gate_batch_begin_checks(batch.id, &[pass_check("build")]).await.unwrap());
        let timings = BatchTimings { merge_ms: 4, checks_ms: 5, done_test_ms: 6, landing_ms: 0 };
        let sample = TestCounts { passed: 5, failed: 0 };
        let wrong_verdict = MainTest {
            commit: "another".into(),
            passed: true,
            tests: Some(sample),
            detail: String::new(),
            at: 1,
            env: String::new(),
        };
        assert!(
            s.gate_batch_ready(batch.id, &[pass_check("build")], "tree2", Some(sample), Some(&wrong_verdict), &timings)
                .await
                .unwrap()
        );
        // A main verdict for another commit is never written.
        let ready =
            s.gate_batch_merged(batch.id, "m2", Some(sample), Some(&wrong_verdict)).await.unwrap().expect("merged");
        assert_eq!(ready, vec!["T-003".to_owned()], "the dependent task became ready in the merge transaction");
        assert_eq!(s.gate_batch(batch.id).await.unwrap().unwrap().state, BatchState::Merged);
        assert_eq!(s.main_test(run).await.unwrap(), None, "a verdict for another commit is dropped");
        assert_eq!(s.gate_batch(batch.id).await.unwrap().unwrap().state, BatchState::Merged);

        for (gate, task, attempt, merged, tree) in
            [(&gates[0], "T-001", &a, "m1", "tree1"), (&gates[1], "T-002", &b, "m2", "tree2")]
        {
            let attempt_row = s.gate_attempt(attempt.id).await.unwrap().unwrap();
            assert_eq!(
                (attempt_row.state, attempt_row.merged_sha.as_deref(), attempt_row.tree_sha.as_deref()),
                (AttemptState::Merged, Some(merged), Some(tree)),
                "the attempt keeps its individually checked candidate"
            );
            let gate_row = s.gate_row(*gate).await.unwrap().unwrap();
            assert_eq!(gate_row.state, GateState::Merged);
            assert_eq!(gate_row.commit_sha.as_deref(), Some("m2"), "the gate row records the batch head");
            assert_eq!(gate_row.checks_commit_sha.as_deref(), Some(merged), "verdict commit binding kept");
            assert_eq!(gate_row.checks_tree_sha.as_deref(), Some(tree), "verdict tree binding kept");
            assert_eq!(gate_row.checks, vec![pass_check("build")], "per-entry checks stay on the gate row");
            let task_row = s.task(task).await.unwrap().unwrap();
            assert_eq!(task_row.state, TaskState::Merged);
        }
        assert_eq!(
            s.task("T-001").await.unwrap().unwrap().data.tests,
            Some(TestCounts { passed: 3, failed: 0 }),
            "each task keeps its own done-test counts"
        );
        assert_eq!(s.task("T-002").await.unwrap().unwrap().data.tests, None);
        let samples = s.test_samples(run).await.unwrap();
        assert_eq!(samples.len(), 1, "one batch landing writes one test sample: {samples:?}");
        assert_eq!((samples[0].passing, samples[0].defined), (5, 5));

        // Idempotent retry at the same commit adds nothing.
        let good = MainTest {
            commit: "m2".into(),
            passed: true,
            tests: Some(sample),
            detail: String::new(),
            at: 1,
            env: String::new(),
        };
        let replay = s.gate_batch_merged(batch.id, "m2", Some(sample), Some(&good)).await.unwrap();
        assert_eq!(replay, Some(Vec::new()));
        assert_eq!(s.test_samples(run).await.unwrap().len(), 1, "no duplicate test sample");
        assert_eq!(s.main_test(run).await.unwrap(), None, "an idempotent retry never writes a late verdict");
        // Merging at another commit is refused.
        assert!(s.gate_batch_merged(batch.id, "other", None, None).await.unwrap().is_none());

        // Verdict bound to the head is written on a fresh batch.
        let (_d2, s2, run2, gates2) = fixture(2).await;
        let a2 = ready_attempt(&s2, gates2[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
        let b2 = ready_attempt(&s2, gates2[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
        let batch2 = make_batch(&s2, run2, &gates2, &[a2, b2]).await;
        assert!(s2.gate_batch_begin_step(batch2.id, 0, "gate/b.y.0.a").await.unwrap());
        assert!(s2.gate_batch_record_step(batch2.id, 0, "m1", "gate/b.y.0.a", "t1", "w-01").await.unwrap());
        assert!(s2.gate_batch_begin_step(batch2.id, 1, "gate/b.y.1.b").await.unwrap());
        assert!(s2.gate_batch_record_step(batch2.id, 1, "m2", "gate/b.y.1.b", "t2", "w-01").await.unwrap());
        assert!(s2.gate_batch_begin_checks(batch2.id, &[]).await.unwrap());
        assert!(s2.gate_batch_ready(batch2.id, &[], "t2", Some(sample), Some(&good), &timings).await.unwrap());
        assert!(s2.gate_batch_merged(batch2.id, "m2", Some(sample), Some(&good)).await.unwrap().is_some());
        assert_eq!(s2.main_test(run2).await.unwrap(), Some(good));
    }

    #[tokio::test]
    async fn gate_batch_merged_refuses_and_rolls_back_if_any_member_state_changed() {
        let (_d, s, run, gates) = fixture(2).await;
        let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
        let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
        let batch = make_batch(&s, run, &gates, &[a.clone(), b.clone()]).await;
        assert!(s.gate_batch_begin_step(batch.id, 0, "gate/b.z.0.a").await.unwrap());
        assert!(s.gate_batch_record_step(batch.id, 0, "m1", "gate/b.z.0.a", "t1", "w-01").await.unwrap());
        assert!(s.gate_batch_begin_step(batch.id, 1, "gate/b.z.1.b").await.unwrap());
        assert!(s.gate_batch_record_step(batch.id, 1, "m2", "gate/b.z.1.b", "t2", "w-01").await.unwrap());
        assert!(s.gate_batch_begin_checks(batch.id, &[]).await.unwrap());
        assert!(
            s.gate_batch_ready(
                batch.id,
                &[],
                "t2",
                Some(TestCounts { passed: 1, failed: 0 }),
                None,
                &BatchTimings::default()
            )
            .await
            .unwrap()
        );
        // The second member's task moves before the store merge: the whole merge rolls back.
        s.set_task_state("T-002", TaskState::Paused, None).await.unwrap();
        assert!(s.gate_batch_merged(batch.id, "m2", None, None).await.unwrap().is_none());
        let batch_row = s.gate_batch(batch.id).await.unwrap().unwrap();
        assert_eq!(batch_row.state, BatchState::Ready, "the batch stays ready after a refused merge");
        for attempt in [&a, &b] {
            assert_eq!(s.gate_attempt(attempt.id).await.unwrap().unwrap().state, AttemptState::Ready);
        }
        assert_eq!(s.gate_row(gates[0]).await.unwrap().unwrap().state, GateState::Checking);
        assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Gate);
        assert_eq!(s.test_samples(run).await.unwrap().len(), 0);
        assert_eq!(s.main_test(run).await.unwrap(), None);

        // A changed binding (attempt tree moved) also refuses the whole merge.
        s.set_task_state("T-002", TaskState::Gate, None).await.unwrap();
        s.db.write({
            let attempt_id = a.id;
            move |c| {
                c.execute("UPDATE gate_attempt SET tree_sha = 'drifted' WHERE id = ?1", [attempt_id])
                    .ctx("drift attempt tree")
                    .map(drop)
            }
        })
        .await
        .unwrap();
        assert!(s.gate_batch_merged(batch.id, "m2", None, None).await.unwrap().is_none());
        assert_eq!(s.gate_batch(batch.id).await.unwrap().unwrap().state, BatchState::Ready);
        assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Gate);
    }

    #[tokio::test]
    async fn a_failed_batch_leaves_its_members_ready_for_the_next() {
        let (_d, s, run, gates) = fixture(2).await;
        let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
        let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
        let batch = make_batch(&s, run, &gates, &[a.clone(), b.clone()]).await;
        assert!(s.gate_batch_fail(batch.id, "the combined check failed").await.unwrap());
        let failed = s.gate_batch(batch.id).await.unwrap().unwrap();
        assert_eq!((failed.state, failed.reason.as_str()), (BatchState::Failed, "the combined check failed"));
        let at = failed.ended_at.unwrap();
        let why = (at, "the combined check failed".to_owned());
        assert_eq!(s.failed_since_landing(run, 0).await.unwrap(), (None, vec![why]));
        assert_eq!(s.failed_since_landing(run, at).await.unwrap(), (None, vec![]), "it failed before");
        assert!(!s.gate_batch_fail(batch.id, "again").await.unwrap(), "terminal batches are not failed twice");
        assert!(!s.gate_batch_supersede(batch.id, "again").await.unwrap());
        for id in [a.id, b.id] {
            assert_eq!(s.gate_attempt(id).await.unwrap().unwrap().state, AttemptState::Ready);
        }
        assert_ne!(make_batch(&s, run, &gates[..1], &[a]).await.id, batch.id, "one of them alone");
    }

    /// Batches are checked beside one another, on the same main too, and nobody is in two of them. Those
    /// that end tell how many of the changes were at fault.
    #[tokio::test]
    async fn batches_run_beside_one_another_and_count_their_faults() {
        let (_d, s, run, gates) = fixture(2).await;
        let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
        let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
        let first = make_batch(&s, run, &gates[..1], std::slice::from_ref(&a)).await;
        let member = |a: &crate::GateAttemptRow| {
            vec![NewGateBatchEntry { gate_id: a.gate_id, attempt_id: a.id, task_id: a.task_id.clone(), rank: 0 }]
        };
        let create = async |a: &crate::GateAttemptRow| {
            s.create_gate_batch(run, "base", "plan", "w-01", "gate-batches/demo/", "ulid", &member(a)).await.unwrap()
        };
        assert!(create(&a).await.is_none(), "nobody in two of them");
        let second = create(&b).await.unwrap();
        let ids: Vec<i64> = s.active_gate_batches(run).await.unwrap().iter().map(|b| b.id).collect();
        assert_eq!(ids, [first.id, second.id]);

        assert!(s.gate_batch_fail(first.id, "the combined check failed").await.unwrap());
        assert_eq!(s.gate_batch_faults(run, 0).await.unwrap(), (1, 0), "it was alone");
        assert!(s.gate_batch_supersede(second.id, "over").await.unwrap());
        let both = make_batch(&s, run, &gates, &[a, b]).await;
        assert!(s.gate_batch_fail(both.id, "the combined check failed").await.unwrap());
        assert_eq!(s.gate_batch_faults(run, 0).await.unwrap(), (1, 0), "one of two, and nobody knows which");
        assert_eq!(s.gate_batch_faults(run, crate::now_ms() + 1_000).await.unwrap(), (0, 0));
    }

    #[tokio::test]
    async fn gate_batch_supersede_frees_the_active_slot_and_keeps_attempts_ready() {
        let (_d, s, run, gates) = fixture(2).await;
        let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
        let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
        let batch = make_batch(&s, run, &gates, &[a.clone(), b.clone()]).await;
        assert!(s.gate_batch_supersede(batch.id, "main moved externally").await.unwrap());
        let row = s.gate_batch(batch.id).await.unwrap().unwrap();
        assert_eq!((row.state, row.reason.as_str()), (BatchState::Superseded, "main moved externally"));
        assert_eq!(s.active_gate_batch(run).await.unwrap(), None);
        for attempt in [&a, &b] {
            let now = s.gate_attempt(attempt.id).await.unwrap().unwrap();
            assert_eq!(now.state, AttemptState::Ready);
        }
        // A new batch may be created once the old one is terminal.
        let again = make_batch(&s, run, &gates, &[a, b]).await;
        assert_ne!(again.id, batch.id);
        assert_eq!(s.active_gate_batch(run).await.unwrap().unwrap().id, again.id);
    }

    #[tokio::test]
    async fn gate_owned_commit_recognizes_batch_landing_and_merged_heads() {
        let (_d, s, run, gates) = fixture(2).await;
        let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
        let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
        let batch = make_batch(&s, run, &gates, &[a, b]).await;
        assert!(s.gate_batch_begin_step(batch.id, 0, "gate/b.o.0.a").await.unwrap());
        assert!(s.gate_batch_record_step(batch.id, 0, "m1", "gate/b.o.0.a", "t1", "w-01").await.unwrap());
        assert!(s.gate_batch_begin_step(batch.id, 1, "gate/b.o.1.b").await.unwrap());
        assert!(s.gate_batch_record_step(batch.id, 1, "m2", "gate/b.o.1.b", "t2", "w-01").await.unwrap());
        assert!(s.gate_batch_begin_checks(batch.id, &[]).await.unwrap());
        assert!(s.gate_batch_ready(batch.id, &[], "t2", None, None, &BatchTimings::default()).await.unwrap());
        assert!(!s.gate_owned_commit(run, "m2").await.unwrap(), "a ready batch has not moved main");
        assert!(s.gate_batch_landing(batch.id).await.unwrap());
        assert!(s.gate_owned_commit(run, "m2").await.unwrap(), "a landing batch head is owned");
        assert!(s.gate_batch_merged(batch.id, "m2", None, None).await.unwrap().is_some());
        assert!(s.gate_owned_commit(run, "m2").await.unwrap(), "a merged batch head is owned");
        assert!(!s.gate_owned_commit(run, "other").await.unwrap());
    }

    #[tokio::test]
    async fn batches_to_clean_lists_only_aged_terminal_rows_and_marks_them() {
        let (_d, s, run, gates) = fixture(3).await;
        let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
        let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
        let c = ready_attempt(&s, gates[2], "T-003", 2, "w-03", "base", "h3", "m3", "t3", &[], None, 0).await;
        let failed = make_batch(&s, run, &gates[..2], &[a, b]).await;
        assert!(s.gate_batch_fail(failed.id, "failed").await.unwrap());
        let active = make_batch(&s, run, &[gates[2]], &[c]).await;
        let rows = s.gate_batches_to_clean("p", &["w-01".into()], &[], i64::MAX, 8).await.unwrap();
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), [failed.id]);
        assert!(s.gate_batches_to_clean("p", &["w-02".into()], &[], i64::MAX, 8).await.unwrap().is_empty());
        assert!(s.gate_batches_to_clean("p", &["w-01".into()], &[failed.id], i64::MAX, 8).await.unwrap().is_empty());
        assert!(s.gate_batches_to_clean("p", &["w-01".into()], &[], 0, 8).await.unwrap().is_empty(), "aged cutoff");
        s.gate_batch_mark_dir_clean(failed.id).await.unwrap();
        assert!(s.gate_batches_to_clean("p", &["w-01".into()], &[], i64::MAX, 8).await.unwrap().is_empty());
        assert_eq!(s.gate_batch(active.id).await.unwrap().unwrap().state, BatchState::Constructing);
    }
}
