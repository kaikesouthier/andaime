//! How a batch ends, and how what went wrong on the way ends it.

use crate::run::gate::GateError;
use crate::run::gate::attempt::{self, AttemptOutcome};
use crate::run::gate::parts::Rest;
use andaime_store::{BatchTimings, GateCheck, MainTest, TestCounts};

/// How one batch ended before the committer's decision.
pub enum BatchOutcome {
    Ready {
        checks: Vec<GateCheck>,
        sample: Option<TestCounts>,
        main_test: Option<MainTest>,
        tree_sha: String,
        timings: BatchTimings,
    },
    /// The only member there was, or was left, does not merge with main.
    Conflict {
        files: Vec<String>,
    },
    /// Integration failure (combined check or project done-test, `red_main` when main fails it by
    /// itself) or an invalidated batch.
    Failed {
        step: Option<usize>,
        reason: String,
        cause: &'static str,
    },
    /// A check failed because of its members, and `rest` is what each part of them has to run of it.
    Parted {
        reason: String,
        rest: Rest,
    },
    /// Main is no longer at the batch base at a checkpoint.
    Stale {
        new_main: String,
    },
    WorkerGone(String),
    Infra(GateError),
    Paused,
    Stopped,
}

/// The batch's own state does not allow it to go on, and `reason` says why.
pub(super) fn invalid(reason: impl Into<String>) -> BatchOutcome {
    BatchOutcome::Failed { step: None, reason: reason.into(), cause: "invalid_state" }
}

/// Something went wrong that is nobody's fault.
pub(super) fn infra(e: impl Into<GateError>) -> BatchOutcome {
    BatchOutcome::Infra(e.into())
}

/// How a check of main that never got a verdict ends the batch that asked for it.
pub(super) fn ended(outcome: AttemptOutcome) -> BatchOutcome {
    match outcome {
        AttemptOutcome::Paused => BatchOutcome::Paused,
        AttemptOutcome::Stopped => BatchOutcome::Stopped,
        AttemptOutcome::WorkerGone(why) => BatchOutcome::WorkerGone(why),
        AttemptOutcome::Infra(e) => BatchOutcome::Infra(e),
        AttemptOutcome::Wait(why) => BatchOutcome::Infra(GateError::Worker(why)),
        _ => BatchOutcome::Infra(GateError::Worker("the check of main ended without a verdict".into())),
    }
}

/// How a call that got no answer ends the batch: as it ends an attempt. Only that no batch waits for a worker.
pub(super) fn map_call_error(e: GateError) -> BatchOutcome {
    match e {
        GateError::NoWorker => BatchOutcome::Infra(e),
        e => ended(attempt::map_call_error(e)),
    }
}
