//! How an attempt ends, before the committer decides what becomes of its task.

use crate::run::gate::GateError;
use andaime_store::{AttemptTimings, GateAttemptRow, GateCheck, MainTest, TestCounts};

/// Everything the runner fixes about one attempt's driver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptPlan {
    pub attempt_id: i64,
    pub gate_id: i64,
    pub task_id: String,
    pub attempt_no: u32,
    pub worker: String,
    pub dir: String,
    pub gate_branch: String,
    pub plan_fp: String,
}

impl AttemptPlan {
    #[must_use]
    pub fn of(attempt: &GateAttemptRow) -> Self {
        Self {
            attempt_id: attempt.id,
            gate_id: attempt.gate_id,
            task_id: attempt.task_id.clone(),
            attempt_no: attempt.attempt_no,
            worker: attempt.worker_id.clone().unwrap_or_default(),
            dir: attempt.checkout_dir.clone(),
            gate_branch: attempt.gate_branch.clone(),
            plan_fp: attempt.plan_fp.clone(),
        }
    }
}

/// How one attempt ended before the committer's decision.
pub enum AttemptOutcome {
    Ready {
        checks: Vec<GateCheck>,
        tests: Option<TestCounts>,
        sample: Option<TestCounts>,
        main_test: Option<MainTest>,
        timings: AttemptTimings,
    },
    /// The merge into the branch `onto` conflicted; conclusive only if that is still at `base`.
    Conflict {
        base: String,
        onto: String,
        files: Vec<String>,
    },
    /// Main moved away from `base` at a checkpoint, and what was checked on it does not count any
    /// more.
    Stale {
        base: String,
        merged: String,
    },
    SentBack {
        checks: Vec<GateCheck>,
        reason: String,
        cause: &'static str,
    },
    Held {
        checks: Vec<GateCheck>,
        reason: String,
        cause: &'static str,
    },
    /// No worker now; the attempt stays active.
    Wait(String),
    WorkerGone(String),
    /// A failure that is not the task's: failures + 1, a new attempt later.
    Infra(GateError),
    /// An audit sent the work back while its checks ran, and the task went back with that at once.
    /// What the checks found since, if one failed.
    Told {
        late: Option<String>,
    },
    /// The attempt row is no longer running or its plan/branch/env moved.
    Superseded {
        cause: &'static str,
        reason: String,
    },
    Paused,
    Stopped,
}

/// How a check ended.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::run::gate) enum Ran {
    Passed,
    /// What its output says of the failure ([`crate::run::gate::failure::failure_report`]).
    Failed(String),
    /// Not the command's doing: the worker could not run it.
    Broken(String),
}

pub(super) fn superseded_not_running() -> AttemptOutcome {
    AttemptOutcome::Superseded { cause: "attempt_not_running", reason: "the attempt is no longer running".to_owned() }
}

pub(in crate::run::gate) fn map_call_error(e: GateError) -> AttemptOutcome {
    match e {
        GateError::Stopped => AttemptOutcome::Stopped,
        GateError::Paused => AttemptOutcome::Paused,
        GateError::WorkerGone(why) => AttemptOutcome::WorkerGone(why),
        GateError::NoWorker => AttemptOutcome::Wait(GateError::NoWorker.to_string()),
        GateError::NoAnswer(secs) => {
            AttemptOutcome::WorkerGone(format!("the gate worker did not answer within {secs} s"))
        }
        GateError::Hub(
            crate::hub::HubError::NoSuchWorker(worker)
            | crate::hub::HubError::Revoked(worker)
            | crate::hub::HubError::NotConnected(worker),
        ) => AttemptOutcome::WorkerGone(format!("the gate worker {worker} cannot host the gate now")),
        e => AttemptOutcome::Infra(e),
    }
}
