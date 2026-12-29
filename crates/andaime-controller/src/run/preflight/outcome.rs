//! How a preflight ends, and what it says of each check until then.

use super::site::OUT_OF_TIME;
use crate::run::repo::first_line;
use andaime_store::{CheckCacheEntry, GateCheck, Preflight, PreflightState, TestCounts, now_ms};

/// How one preflight ended.
pub(crate) enum Outcome {
    Passed { preflight: Preflight, writes: Vec<CheckCacheEntry>, tests: Option<TestCounts> },
    Failed { preflight: Preflight, error: String },
    Unknown { preflight: Preflight, tests: Option<TestCounts> },
}

impl Outcome {
    pub(crate) fn state(&self) -> &'static str {
        match self {
            Self::Passed { .. } => "passed",
            Self::Failed { .. } => "failed",
            Self::Unknown { .. } => "unknown",
        }
    }

    pub(crate) fn preflight(&self) -> &Preflight {
        match self {
            Self::Passed { preflight, .. } | Self::Failed { preflight, .. } | Self::Unknown { preflight, .. } => {
                preflight
            }
        }
    }
}

/// Why a preflight ends before everything has run.
pub(super) enum Stop {
    /// Nobody can tell whether the work is right, and why. The gate looks again.
    Unknown(String),
    /// The work fails a check: in one line, and as its writer is told.
    Failed { detail: String, error: String },
}

/// A step that could not be made says nothing about the work.
impl From<String> for Stop {
    fn from(why: String) -> Self {
        Self::Unknown(why)
    }
}

/// What came of a preflight so far.
pub(super) struct Progress {
    pub(super) preflight: Preflight,
    pub(super) checks: Vec<GateCheck>,
    /// The passes that the gate may take over, once all of the preflight passed.
    pub(super) writes: Vec<CheckCacheEntry>,
    /// What the task's done-test counted.
    pub(super) tests: Option<TestCounts>,
}

impl Progress {
    /// Nothing yet, for the commit `sha`.
    pub(super) fn of(sha: &str) -> Self {
        let preflight = Preflight { head: sha.to_owned(), at: now_ms(), ..Preflight::default() };
        Self { preflight, checks: Vec::new(), writes: Vec::new(), tests: None }
    }

    /// The budget ran out before the check at `i`: neither it nor those after it have run.
    pub(super) fn out_of_time(&mut self, i: usize) -> Stop {
        for check in self.checks.iter_mut().skip(i) {
            check.state = "queued".into();
            check.detail = OUT_OF_TIME.into();
        }
        Stop::Unknown(OUT_OF_TIME.to_owned())
    }

    /// The preflight as it is recorded.
    fn ended(self, state: PreflightState, detail: String) -> (Preflight, Vec<CheckCacheEntry>, Option<TestCounts>) {
        let Self { preflight, checks, writes, tests } = self;
        (Preflight { state, checks, detail, at: now_ms(), ..preflight }, writes, tests)
    }

    pub(super) fn unknown(self, why: impl Into<String>) -> Outcome {
        let (preflight, _, tests) = self.ended(PreflightState::Unknown, first_line(&why.into()));
        Outcome::Unknown { preflight, tests }
    }

    pub(super) fn failed(self, detail: String, error: String) -> Outcome {
        let (preflight, ..) = self.ended(PreflightState::Failed, detail);
        Outcome::Failed { preflight, error }
    }

    /// Everything ran and nothing is the writer's fault. What main fails as well is no pass.
    pub(super) fn passed(self) -> Outcome {
        if !self.preflight.on_base.is_empty() {
            let detail = format!("main fails `{}` as well", self.preflight.on_base.join("`, `"));
            return self.unknown(detail);
        }
        let (preflight, writes, tests) = self.ended(PreflightState::Passed, String::new());
        Outcome::Passed { preflight, writes, tests }
    }
}
