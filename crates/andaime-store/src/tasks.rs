//! The task graph and the merge gate.
//!
//! A task waits until every task it depends on is merged, then it is ready; an agent claims
//! it; at `finish` it enters the merge gate, which merges it or sends it back to its owner.

mod add;
mod admit;
mod amend;
mod claim;
mod done_test;
mod failure;
mod finish;
mod gate;
mod halt;
mod helper;
mod lease;
mod read;
mod repair;
mod retire;
mod set;
mod shell;
#[cfg(test)]
mod testkit;

pub use add::{BatchOptions, TaskProblem};
pub use admit::AdmissionPolicy;
pub use amend::{AmendProblem, TaskAmend};
pub(crate) use claim::{refresh_ready, release};
pub use done_test::{DoneTestCheck, check_done_test, python_misplaced_block};
pub(crate) use failure::record_failure;
pub use failure::{FailureClass, FailureInfo};
pub use finish::{FinishOutcome, FinishTo};
pub(crate) use gate::{GATE_COLS, gate_from_row};
pub use helper::{HelperLimits, HelperTotals, MAX_HELPER_DEPTH};
pub use lease::{LeaseChange, LeasePatch, LeaseProblem, LeaseRelease};
pub use repair::{RecoveryAction, RecoveryLimits};
pub use retire::RetireProblem;

use crate::{GateState, StoreError, TaskState, json_column};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How a task's declared write files are treated before the gate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseMode {
    /// Legacy behavior: overlapping declared leases serialize tasks before dispatch.
    #[default]
    Serial,
    /// Write intent is optimistic: tasks run in their isolated worktrees and the gate resolves
    /// overlapping edits (auto-merge or conflict send-back).
    Optimistic,
}

/// What a task carries besides its columns.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskData {
    pub description: String,
    pub contract: String,
    /// A shell command that passes when the task is done.
    pub done_test: String,
    /// The file lease: globs of the files it may change.
    pub files: Vec<String>,
    /// Advisory read intent: files the task expects to read. Never blocks writers.
    pub reads: Vec<String>,
    /// How `files` is enforced before dispatch: legacy `serial`, or opt-in `optimistic`.
    pub lease_mode: LeaseMode,
    /// Scopes (globs or `resource:<name>`) that always serialize, even in optimistic mode.
    pub exclusive: Vec<String>,
    /// Files the committed task branch actually changed (the worker's commit report,
    /// cross-checked against the controller's repository when it holds the commit).
    pub actual_files: Vec<String>,
    /// Commit the task branch was based on, recorded at its first checkout (a later fresh
    /// begin on an existing branch returns the branch head, not the base, and does not
    /// overwrite it).
    pub base_sha: String,
    /// Bumped on every lease change for compare-and-set updates.
    pub lease_rev: u64,
    /// The branch its work is on, once claimed (`task/T-012`).
    pub branch: String,
    /// The worker its owner works on.
    pub worker: Option<String>,
    pub send_backs: u32,
    /// How many of the send-backs were merge conflicts (optimistic overlap); bounded separately
    /// by `project.max_conflict_send_backs`, 0 meaning `max_send_backs`.
    pub conflict_send_backs: u32,
    /// How many times an agent claimed it. The setup execs of a claim carry the number, so a
    /// new claim never gets the cached result of an old one.
    pub claims: u32,
    /// Who made it: `master-plan`, `owner`, …
    pub created_by: String,
    /// The owner's last status block.
    pub result: Option<Value>,
    /// The done-test's last counts.
    pub tests: Option<TestCounts>,
    /// The last finish-time preflight of the pushed head, when preflight ran (`[project.gate]
    /// pre_gate`). Never a gate bypass: only an exact cache hit replaces a run.
    pub preflight: Option<Preflight>,
    /// The project's outcome it works on ([`crate::OutcomeRow`]); a task that replaces it works on
    /// the same one.
    pub outcome: Option<String>,
    /// Agents that must not have it: whoever wrote an outcome's test builds nothing for it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_by: Vec<String>,
    /// The piece of work whose branch this one starts from while the merge gate still has it; the
    /// gate takes this one after it.
    pub builds_on: Option<String>,
    /// It builds its share of an outcome while others still make what that needs, so no test can say yet
    /// how far it came, and nobody counts it as a try.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub in_advance: bool,
    /// The piece of work of another builder that this one runs beside, for the same step in another way,
    /// because that one took long. What is on main first counts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub beside: Option<String>,
    /// The step of the outcome, from 1, that such a piece is for: no run on main says which is next.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<u32>,
    /// How many outcomes that worked do not now, and work again once this lands, as it seems. Such a task
    /// goes before all others.
    #[serde(skip_serializing_if = "is_zero")]
    pub mends: u32,
    /// The task that delegated this helper task; `None` for tasks planned or added directly.
    pub parent: Option<String>,
    /// Helper nesting: 0 for a planned/owner task, 1 for a helper of a top-level task, 2 for a
    /// helper of a helper, ...
    pub spawn_depth: u8,
    /// Tasks this task replaces (split/reissue lineage); empty for an original task.
    pub replaces: Vec<String>,
    /// Tasks that replaced this one when it was retired; empty for an original task.
    pub replaced_by: Vec<String>,
    /// The first task of this task's replacement lineage (`None` for an original task).
    pub lineage_root: Option<String>,
    /// How many replacement hops separate this task from its lineage root.
    pub reissue_depth: u32,
    /// Bounded automatic in-place reissues/repair attempts spent on this task.
    pub auto_reissues: u32,
    /// The last classified failure recorded for this task (gate or recovery).
    pub last_failure: Option<FailureInfo>,
    /// What the merge gate sent it back for each time it then held it, the oldest first. It stays when
    /// the task is handed out again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub held_for: Vec<FailureInfo>,
    /// The agents that worked on it before it was held and handed out again: another one is given it,
    /// if there is one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub worked_by: Vec<String>,
    /// When the task was last paused/held (milliseconds since the epoch), when known.
    pub paused_at: Option<i64>,
    /// Set while a Split/Reissue planner request is outstanding for this task: dispatch skips
    /// it and the task is not paused, so it is neither re-dispatched nor held before the
    /// replacement is accepted.
    pub repair_pending: bool,
    /// A paused task whose automatic recovery was escalated once, or that the merge gate held
    /// for the overseer, so a repeated scan leaves it alone instead of handing it out again.
    pub recovery_escalated: bool,
    /// The skills its agent was given, each as `name@version`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    /// The other skills its agents opened themselves, each once, named the same way.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skills_opened: Vec<String>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde asks for it
fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Passed and failed tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCounts {
    pub passed: u32,
    pub failed: u32,
}

/// Who made the tasks that the project's outcomes need ([`TaskData::created_by`]): those that write a
/// test or the list of outcomes, and the pieces of work on the product.
pub const FOR_OUTCOMES: &str = "outcomes";
/// Who made the tasks of a project's first wave: each writes one document that finds something out or
/// plans, and one puts them together. Then each builds one part of that plan.
pub const FOR_PLAN: &str = "first-wave";
/// Who made a task from what the critic found on something finished.
pub const FOR_LOOKS: &str = "critic";
/// Who made a task from what a walk over the finished pages measured.
pub const FOR_PAGES: &str = "pages";

/// One task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskRow {
    pub id: String,
    pub run_id: i64,
    pub seq: i64,
    pub cluster: String,
    pub title: String,
    pub kind: String,
    pub priority: String,
    pub state: TaskState,
    pub owner: Option<String>,
    pub updated_at: i64,
    pub deps: Vec<String>,
    pub data: TaskData,
}

impl TaskRow {
    /// The outcome whose test the task writes. Every other task of an outcome works on the product.
    #[must_use]
    pub fn writes_test(&self) -> Option<&str> {
        self.data.outcome.as_deref().filter(|_| self.kind == "research")
    }

    /// Whether the task reads the owner's brief and writes the list of outcomes.
    #[must_use]
    pub fn writes_list(&self) -> bool {
        self.kind == "research" && self.data.outcome.is_none() && self.data.created_by == FOR_OUTCOMES
    }

    /// Whether the task writes a document of the project's first wave, or the plan that is made of them.
    #[must_use]
    pub fn plans(&self) -> bool {
        self.kind == "research" && self.data.created_by == FOR_PLAN
    }

    /// Whether the task builds one part of the plan, as far as the first slice needs it.
    #[must_use]
    pub fn builds_slice(&self) -> bool {
        self.kind != "research" && self.data.created_by == FOR_PLAN
    }

    /// Whether the machine itself made the task as the next piece of work on an outcome. It sees to it
    /// when nobody gets on with it.
    #[must_use]
    pub fn own_piece(&self) -> bool {
        self.data.outcome.is_some() && self.kind != "research" && self.data.created_by == FOR_OUTCOMES
    }

    /// Whether the task is one part of a piece of work on an outcome that was split. The overseer decides about it when
    /// it is stuck, and the machine sees to it when nothing comes of that.
    #[must_use]
    pub fn part_of_piece(&self) -> bool {
        self.data.outcome.is_some() && self.kind != "research" && !self.data.replaces.is_empty()
    }

    /// Whether the machine made the task from what it saw on something finished. It may be mistaken, so
    /// whoever works on it may end it by saying why nothing is to be done.
    #[must_use]
    pub fn suggested(&self) -> bool {
        [FOR_LOOKS, FOR_PAGES].contains(&self.data.created_by.as_str())
    }

    /// Whether the task writes a test or the list of outcomes: nothing of it gets into the product.
    #[must_use]
    pub fn aside(&self) -> bool {
        self.writes_test().is_some() || self.writes_list()
    }
}

/// A task to add. `deps` name tasks by id, or by the `key` of another task in the same batch.
#[derive(Clone, Debug, Default)]
pub struct NewTask {
    /// A name for this task within its batch, so others in the batch can depend on it.
    pub key: String,
    pub cluster: String,
    pub title: String,
    pub kind: String,
    pub priority: String,
    pub deps: Vec<String>,
    pub data: TaskData,
}

/// One gate check: its name and state, plus optional cache/shard data stored for later slices.
/// The state stays one of `"pass"`, `"fail"`, `"running"`, `"queued"`, `"skipped"`; none of the
/// new fields appears in the panel's DTOs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateCheck {
    pub name: String,
    pub state: String,
    #[serde(default)]
    pub detail: String,
    /// The pass came from the gate cache; no shell command ran.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
    /// For a sharded check: per-shard outcomes aggregated under this parent name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shards: Vec<GateCheck>,
    /// Measured wall time of the job(s), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// What passed at the first try, and on what kind of machine, as a tag. Whoever asks whether the
    /// same files pass the same command there has the answer ([`Store::passed_in_the_gate`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ran: String,
}

/// How a task's last finish-time preflight ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightState {
    #[default]
    Disabled,
    Passed,
    Failed,
    Unknown,
}

/// A finish-time preflight of the task's pushed head on a clean checkout, before the merge gate.
/// Its pass is advisory: only exact gate cache entries replace gate runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preflight {
    /// The pushed task branch head commit the preflight checked.
    pub head: String,
    /// The controller's merge-base of main and `head`; empty when they share no history.
    pub base: String,
    /// The controller's tree OID of `head`.
    pub tree: String,
    pub state: PreflightState,
    pub checks: Vec<GateCheck>,
    /// A short one-line summary (bounded).
    pub detail: String,
    /// The checks that fail on `base` as well: main was broken before this task.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub on_base: Vec<String>,
    pub at: i64,
}

/// One attempt to merge a task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GateRow {
    pub id: i64,
    pub run_id: i64,
    pub task_id: String,
    pub entered_at: i64,
    pub started_at: Option<i64>,
    pub done_at: Option<i64>,
    pub state: GateState,
    pub checks: Vec<GateCheck>,
    pub reason: String,
    /// The commit that landed the task (for a batch landing, the combined batch head).
    pub commit_sha: Option<String>,
    /// The exact commit the row's checks, audit and task done-test covered (the attempt's
    /// individual merge candidate; differs from `commit_sha` after a batch landing).
    pub checks_commit_sha: Option<String>,
    /// The exact tree those checks covered (the attempt's individual merge tree).
    pub checks_tree_sha: Option<String>,
}

pub(crate) const TASK_COLS: &str = "id, run_id, seq, cluster, title, kind, priority, state, owner, updated_at, data";

pub(crate) fn task_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRow> {
    Ok(TaskRow {
        id: r.get(0)?,
        run_id: r.get(1)?,
        seq: r.get(2)?,
        cluster: r.get(3)?,
        title: r.get(4)?,
        kind: r.get(5)?,
        priority: r.get(6)?,
        state: r.get(7)?,
        owner: r.get(8)?,
        updated_at: r.get(9)?,
        deps: Vec::new(),
        data: json_column(r, 10)?,
    })
}

fn encode(data: &TaskData) -> Result<String, StoreError> {
    serde_json::to_string(data).map_err(|_| StoreError::Encode("task data"))
}

#[cfg(test)]
mod tests;
