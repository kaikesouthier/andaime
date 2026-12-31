//! Why a task failed: what kind of failure it was, and how it is written down.

use super::{TaskData, encode};
use crate::query::{query_one, query_value};
use crate::{Sql, Store, StoreError, TaskState, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};

/// A classified task failure. Only [`FailureClass::TaskCode`] (and, separately, a merge
/// conflict) should charge the task's send-back budget; environment, baseline, worker-infra,
/// stale-base and audit-no-verdict faults are machine or infrastructure concerns and should
/// keep the task eligible for normalization, requeue or repair instead of pausing it.
///
/// Expected gate contract (gate files are outside this change's ownership):
/// * classify every failed gate attempt with [`FailureClass::classify`] from its cause/reason
///   and persist it through [`Store::mark_task_failure`];
/// * increment `TaskData::send_backs` only when [`FailureClass::charges_send_back`] is true;
/// * increment `conflict_send_backs` only for [`FailureClass::Conflict`];
/// * never pause for [`FailureClass::Environment`] / [`FailureClass::BaselineRedMain`] /
///   [`FailureClass::WorkerInfra`] unless the failure budget for a task-code fault ran out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    #[default]
    Unknown,
    /// The task's own code, tests or audit findings failed.
    TaskCode,
    /// A packet/toolchain defect: missing command/interpreter/runner (exit 127, `No module named
    /// ...`), malformed or non-runnable done-test.
    Environment,
    /// A configured project check or project test failed identically on the base/main tree.
    BaselineRedMain,
    /// Worker/controller machinery: checkout, merge tooling, lost worker, tool failure.
    WorkerInfra,
    /// An optimistic merge conflict.
    Conflict,
    /// The task branch is stale against a moved main/base.
    StaleBase,
    /// The audit ended without a verdict (lazy/truncated/timeout).
    AuditNoVerdict,
    /// The audit asked for a change (task defect/rework).
    Audit,
    /// The task packet itself is invalid (for example a placeholder done-test).
    PacketInvalid,
}

impl FailureClass {
    /// The stable name stored in events/metrics.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::TaskCode => "task_code",
            Self::Environment => "environment",
            Self::BaselineRedMain => "baseline_red_main",
            Self::WorkerInfra => "worker_infra",
            Self::Conflict => "conflict",
            Self::StaleBase => "stale_base",
            Self::AuditNoVerdict => "audit_no_verdict",
            Self::Audit => "audit",
            Self::PacketInvalid => "packet_invalid",
        }
    }

    /// The class of a stored gate attempt/task cause token, mirroring the controller's gate
    /// failure classification (`run/gate/failure.rs`). Unlike [`Self::classify`], this reads the
    /// stable cause token directly rather than guessing from free text.
    #[must_use]
    pub fn from_gate_cause(cause: &str) -> Self {
        match cause {
            "env_command_not_found" | "env_missing_module" | "env_toolchain" => Self::Environment,
            c if c.starts_with("env_") => Self::Environment,
            "baseline_red_main" | "everybodys_tests" => Self::BaselineRedMain,
            c if c.starts_with("packet_") => Self::PacketInvalid,
            "infra" | "worker_gone" | "worker_fault" | "worker_lost_checkout" | "worker_conflict" => Self::WorkerInfra,
            "conflict" => Self::Conflict,
            "conflict_stale_base_sibling" | "conflict_stale_base_external" => Self::StaleBase,
            c if c.starts_with("main_moved") => Self::StaleBase,
            "below_moved" | "below_fails" => Self::StaleBase,
            "audit" => Self::Audit,
            "audit_no_verdict" | "audit_unavailable" => Self::AuditNoVerdict,
            _ => Self::TaskCode,
        }
    }

    /// Whether this failure should charge the task's ordinary send-back budget.
    #[must_use]
    pub fn charges_send_back(self) -> bool {
        matches!(self, Self::TaskCode | Self::Conflict)
    }

    /// Whether a paused task of this class may be automatically requeued in place once its packet
    /// is valid, bounded by the recovery budget.
    #[must_use]
    pub fn auto_requeueable(self) -> bool {
        matches!(
            self,
            Self::TaskCode
                | Self::Environment
                | Self::Conflict
                | Self::StaleBase
                | Self::AuditNoVerdict
                | Self::Unknown
        )
    }

    /// Classifies a gate attempt's `cause` and `reason` text. Conservative: only clear
    /// environment/baseline/infra/conflict/audit patterns are singled out; everything else that
    /// looks like a failed check or test is [`FailureClass::TaskCode`].
    #[must_use]
    pub fn classify(cause: &str, reason: &str) -> Self {
        let c = cause.trim().to_ascii_lowercase();
        let r = reason.trim().to_ascii_lowercase();
        let both = format!("{c} {r}");
        let has = |needle: &str| both.contains(needle);
        if c == "environment" || (c.starts_with("env") && (c.contains("fault") || c.contains("error"))) {
            return Self::Environment;
        }
        if c == "task_code" || c.contains("task_fault") || c.contains("taskcode") {
            return Self::TaskCode;
        }
        if has("command not found")
            || has("exit code: 127")
            || has("exit status 127")
            || has("exit 127")
            || has("no module named")
            || has("modulenotfounderror")
            || has("missing runner")
            || has("missing toolchain")
            || has("toolchain")
            || has("interpreter not found")
            || has("executable not found")
            || has("not installed")
        {
            return Self::Environment;
        }
        if has("baseline")
            || has("red on main")
            || has("red main")
            || has("baseline-red")
            || has("pre-existing")
            || has("pre existing")
            || has("fails on main")
            || has("failed on main")
            || has("main_test")
        {
            return Self::BaselineRedMain;
        }
        if c.contains("conflict") || r.contains("merge conflict") || r.contains("conflicting") {
            return Self::Conflict;
        }
        if c.contains("stale")
            || r.contains("stale")
            || r.contains("main moved")
            || r.contains("base moved")
            || r.contains("merge-head mismatch")
            || r.contains("merge head mismatch")
            || r.contains("superseded")
        {
            return Self::StaleBase;
        }
        if c.contains("audit") {
            if has("no verdict")
                || has("no_verdict")
                || has("without a verdict")
                || has("timeout")
                || has("timed out")
                || has("lazy")
                || has("truncated")
            {
                return Self::AuditNoVerdict;
            }
            return Self::TaskCode;
        }
        if c.contains("worker")
            || c.contains("infra")
            || has("checkout")
            || has("worker lost")
            || has("worker gone")
            || has("worker failed")
            || has("exec failed")
            || has("could not check out")
            || has("merge machinery")
        {
            return Self::WorkerInfra;
        }
        if c.contains("done_test")
            || c.contains("done-test")
            || c.contains("done test")
            || c.contains("check")
            || c.contains("test")
            || c.contains("failed")
            || c.contains("content")
            || c.contains("lint")
        {
            return Self::TaskCode;
        }
        Self::Unknown
    }
}

/// A persisted failure record on a task.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FailureInfo {
    pub class: FailureClass,
    /// The gate/controller cause token, e.g. `done_test_failed`, `conflict`, `worker_gone`.
    pub cause: String,
    /// A bounded human-readable reason (the gate reason or log tail summary).
    pub reason: String,
    /// When it was recorded, in milliseconds since the epoch.
    pub at: i64,
    /// The gate attempt id, when the record came from a gate attempt.
    pub attempt_id: Option<i64>,
}

impl FailureInfo {
    /// Builds a failure record, classifying `cause`/`reason` when `class` is `None`.
    #[must_use]
    pub fn now(cause: &str, reason: &str, at: i64, attempt_id: Option<i64>, class: Option<FailureClass>) -> Self {
        Self {
            class: class.unwrap_or_else(|| FailureClass::classify(cause, reason)),
            cause: cause.trim().chars().take(64).collect(),
            reason: reason.trim().chars().take(600).collect(),
            at,
            attempt_id,
        }
    }
}

/// Writes `failure` on a task and, with `pause`, holds an open one: no owner, no claim. Returns
/// whether there is such a task.
pub(crate) fn record_failure(
    c: &rusqlite::Connection,
    id: &str,
    failure: &FailureInfo,
    pause: bool,
) -> Result<bool, StoreError> {
    let row: Option<(TaskState, String)> = query_one(
        c,
        "SELECT state, data FROM tasks WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "read a task for a failure record",
    )?;
    let Some((state, raw)) = row else { return Ok(false) };
    let mut data: TaskData = serde_json::from_str(&raw).map_err(|_| StoreError::Encode("task data"))?;
    data.last_failure = Some(failure.clone());
    data.recovery_escalated = false;
    let held = pause && state.is_open();
    if held {
        data.paused_at = Some(failure.at);
    }
    let now = now_ms();
    c.execute(
        "UPDATE tasks SET state = ?2, owner = CASE WHEN ?3 THEN NULL ELSE owner END, data = ?4,
             updated_at = ?5 WHERE id = ?1",
        params![id, if held { TaskState::Paused } else { state }, held, encode(&data)?, now],
    )
    .ctx("record a task failure")?;
    if held {
        crate::claims::deactivate(c, id, now)?;
    }
    Ok(true)
}

impl Store {
    /// Records a classified failure on a task and optionally pauses it (with `paused_at` and no
    /// owner). This is the data hook gate classification feeds: gate code can call it with the
    /// attempt's cause/reason and then use [`FailureClass::charges_send_back`] to decide whether
    /// the send-back budget is charged. Returns the stored failure record, or `None` when the
    /// task is not in the run.
    ///
    /// # Errors
    /// The data cannot be encoded, or the write failed.
    #[allow(clippy::too_many_arguments)]
    pub async fn mark_task_failure(
        &self,
        run_id: i64,
        id: &str,
        cause: &str,
        reason: &str,
        at: i64,
        attempt_id: Option<i64>,
        pause: bool,
        class: Option<FailureClass>,
    ) -> Result<Option<FailureInfo>, StoreError> {
        let (id, cause, reason) = (id.to_owned(), cause.to_owned(), reason.to_owned());
        self.db
            .write(move |c| {
                let ours: i64 = query_value(
                    c,
                    "SELECT COUNT(*) FROM tasks WHERE id = ?1 AND run_id = ?2",
                    params![id, run_id],
                    |r| r.get(0),
                    "look for a task to record a failure of",
                )?;
                let failure = FailureInfo::now(&cause, &reason, at, attempt_id, class);
                Ok((ours > 0 && record_failure(c, &id, &failure, pause)?).then_some(failure))
            })
            .await
    }
}
