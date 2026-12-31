//! Failure classification for gate attempts: typed causes that separate task-code failures from
//! environment/toolchain, baseline-red-main, packet and infrastructure faults, plus conservative
//! checks for a done-test that is a no-op/placeholder or not valid shell. Also what the owner of
//! a failed command gets to read of its output ([`failure_report`]).
//!
//! The classification only changes attribution and budgets: it never lets an attempt merge or
//! skips a check on a passing path.

mod environment;
mod noop;
mod report;
mod unreadable;

pub use environment::{EnvFault, classify_env_failure};
pub(super) use environment::{could_not_run, ran_out_of_time, waited_in_vain};
pub use noop::noop_done_test;
pub(super) use report::{BEFORE, NAMES, clip, failure_report, first_failing_line, how_it_ended};
pub(super) use unreadable::{python_syntax_fault, shell_syntax_fault, unreadable_done_test};

use super::below;

/// The class of a gate failure. Recorded in task data (`gate_failure_class`), in metrics and in
/// gate events so lifecycle recovery can decide whether to send a task back, retry the entry, or
/// repair the task packet/environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FailureClass {
    /// A real task-code/test/check/audit failure of the merged tree.
    TaskCode,
    /// A missing command, interpreter, module or other toolchain fault (packet/environment).
    Environment,
    /// The configured project check fails identically on the base main tree.
    BaselineRedMain,
    /// Worker, checkout, merge machinery or other infrastructure fault.
    WorkerInfra,
    /// A merge conflict on the task branch.
    Conflict,
    /// Main moved or the attempt's base is stale.
    StaleBase,
    /// The audit asked for a change (task defect/rework).
    AuditSendBack,
    /// The audit ended without a verdict.
    AuditNoVerdict,
    /// The task packet itself is invalid (for example a placeholder done-test).
    PacketInvalid,
}

impl FailureClass {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TaskCode => "task_code",
            Self::Environment => "environment",
            Self::BaselineRedMain => "baseline_red_main",
            Self::WorkerInfra => "worker_infra",
            Self::Conflict => "conflict",
            Self::StaleBase => "stale_base",
            Self::AuditSendBack => "audit",
            Self::AuditNoVerdict => "audit_no_verdict",
            Self::PacketInvalid => "packet_invalid",
        }
    }

    /// The class of a stored attempt/task cause string.
    #[must_use]
    pub fn from_cause(cause: &str) -> Self {
        match cause {
            "env_command_not_found" | "env_missing_module" | "env_toolchain" => Self::Environment,
            c if c.starts_with("env_") => Self::Environment,
            // Tests that fail with everybody's work are the project's own as much as a red main is.
            "baseline_red_main" | "everybodys_tests" => Self::BaselineRedMain,
            c if c.starts_with("packet_") => Self::PacketInvalid,
            "infra" | "worker_gone" | "worker_fault" | "worker_lost_checkout" | "worker_conflict" => Self::WorkerInfra,
            "conflict" => Self::Conflict,
            "conflict_stale_base_sibling" | "conflict_stale_base_external" => Self::StaleBase,
            c if c.starts_with("main_moved") => Self::StaleBase,
            below::MOVED | below::FAILS => Self::StaleBase,
            "audit" => Self::AuditSendBack,
            "audit_no_verdict" | "audit_unavailable" => Self::AuditNoVerdict,
            _ => Self::TaskCode,
        }
    }

    /// Whether a failure of this class consumes the task's send-back/hold budget. Environment,
    /// baseline, worker-infra and packet faults never charge the task.
    #[must_use]
    pub fn charges_task(self) -> bool {
        matches!(self, Self::TaskCode | Self::Conflict | Self::AuditSendBack)
    }
}

/// The class of a bare cause string.
#[must_use]
pub fn class_of(cause: &str) -> FailureClass {
    FailureClass::from_cause(cause)
}

/// Whether a superseded attempt with `cause` is a non-task gate fault whose retries are bounded:
/// each such fault extends the entry's consecutive failure streak, and at [`super::HOLD_AFTER`]
/// the entry is held for the overseer without ever charging the task's send-back budget. Every
/// worker/infrastructure and environment (`env_*`) fault counts, as do an unavailable audit model
/// and tests that fail with everybody's work. `baseline_red_main` is not counted here: it keeps
/// waiting on main with its own backoff and escalates after [`super::BASELINE_TELL_AFTER`] tries,
/// and is never held or blamed as a task fault. Task faults, packet faults, stale bases and
/// state changes that clear on the next attempt (`plan_changed`, `task_branch_changed`,
/// `worker_conflict`) are not counted either.
#[must_use]
pub fn bounds_retries(cause: &str) -> bool {
    matches!(
        cause,
        "infra"
            | "env_command_not_found"
            | "env_missing_module"
            | "env_toolchain"
            | "env_changed"
            | "worker_fault"
            | "worker_lost_checkout"
            | "worker_gone"
            | "audit_unavailable"
            | "everybodys_tests"
    ) || (cause.starts_with("env_") && class_of(cause) == FailureClass::Environment)
}

/// The stable task-data cause string for a send-back.
#[must_use]
pub fn cause_of(outcome: &str) -> &'static str {
    match outcome {
        "env_command_not_found" => "env_command_not_found",
        "env_missing_module" => "env_missing_module",
        "env_toolchain" => "env_toolchain",
        "packet_noop_done_test" => "packet_invalid_noop_done_test",
        "packet_done_test_syntax" => "packet_invalid_done_test_syntax",
        "baseline_red_main" => "baseline_red_main",
        _ => "task_code",
    }
}

#[cfg(test)]
#[path = "failure_tests.rs"]
mod tests;
