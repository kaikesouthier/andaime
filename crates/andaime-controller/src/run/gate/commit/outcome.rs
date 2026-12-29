//! What became of a candidate: it landed, main moved, or it cannot land and why.

/// Whether a main move came from a sibling gate landing of this run or from something external.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveKind {
    Sibling,
    External,
}

/// What the committer did with a ready attempt, or with a ready batch.
#[derive(Debug)]
pub enum LandOutcome {
    Merged {
        commit: String,
        ready: Vec<String>,
    },
    Stale {
        new_main: String,
        kind: MoveKind,
    },
    /// The run is paused: it stays ready, nothing moved.
    Paused,
    /// The attempt/task/plan/branch, or the batch or a member of it, changed under the committer;
    /// the caller retries.
    Superseded {
        reason: String,
    },
    /// The CAS raced or the conditional books refused; the caller retries on the next tick.
    Refused {
        reason: String,
    },
}

/// What was to land, or to end, is no longer there as it was, and why.
pub(super) struct Superseded(pub(super) String);

impl From<Superseded> for LandOutcome {
    fn from(Superseded(reason): Superseded) -> Self {
        Self::Superseded { reason }
    }
}

impl From<Superseded> for UnmergedOutcome {
    fn from(Superseded(reason): Superseded) -> Self {
        Self::Superseded { reason }
    }
}

/// Why an attempt ended unmerged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnmergedCause {
    CheckFailed,
    DoneTestFailed,
    AuditSendBack,
    Conflict,
    AuditNoVerdict,
    Hold,
    /// The task's done-test (or a configured check) could not run: command/interpreter missing.
    EnvCommandNotFound,
    /// A Python `-m <module>` runner (pytest, ...) is missing from the worker.
    EnvMissingModule,
    /// Another interpreter/toolchain-level environment fault.
    EnvToolchain,
    /// The task packet itself is invalid (e.g. a placeholder/no-op done-test).
    PacketInvalid,
    /// The task's done-test is not valid shell, so it can never pass.
    PacketSyntax,
}

impl UnmergedCause {
    /// Whether a failure of this cause is the task's and consumes its send-back budget.
    #[must_use]
    pub fn charges_task(self) -> bool {
        matches!(self, Self::CheckFailed | Self::DoneTestFailed | Self::AuditSendBack | Self::Conflict)
    }

    /// The stable cause string stored on the attempt and in task data.
    #[must_use]
    pub fn cause_str(self) -> &'static str {
        match self {
            Self::CheckFailed => "check",
            Self::DoneTestFailed => "done_test",
            Self::AuditSendBack => "audit",
            Self::Conflict => "conflict",
            Self::AuditNoVerdict => "audit_no_verdict",
            Self::Hold => "hold",
            Self::EnvCommandNotFound => "env_command_not_found",
            Self::EnvMissingModule => "env_missing_module",
            Self::EnvToolchain => "env_toolchain",
            Self::PacketInvalid => "packet_invalid_noop_done_test",
            Self::PacketSyntax => "packet_invalid_done_test_syntax",
        }
    }
}

/// Move accounting for one supersession.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MoveDelta {
    pub total: u32,
    pub external: u32,
}

impl MoveDelta {
    pub const NONE: Self = Self { total: 0, external: 0 };

    #[must_use]
    pub fn of(kind: MoveKind) -> Self {
        match kind {
            MoveKind::Sibling => Self { total: 1, external: 0 },
            MoveKind::External => Self { total: 1, external: 1 },
        }
    }
}

/// What `unmerged` wrote.
#[derive(Debug)]
pub enum UnmergedOutcome {
    SentBack { escalated_to: Option<String> },
    Held { escalated: bool },
    Stale { new_main: String, kind: MoveKind },
    Superseded { reason: String },
}
