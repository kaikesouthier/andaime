//! The counts by cause: why tasks were sent back, and why waiting entries were passed over.

use crate::run::gate::select::SkipReason;
use serde::Serialize;

/// How a send-back was caused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SendBackCause {
    Check,
    DoneTest,
    Audit,
    Conflict,
    MaxSendBacks,
    AuditNoVerdict,
    Environment,
    PacketInvalid,
}

impl SendBackCause {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::DoneTest => "done_test",
            Self::Audit => "audit",
            Self::Conflict => "conflict",
            Self::MaxSendBacks => "max_send_backs",
            Self::AuditNoVerdict => "audit_no_verdict",
            Self::Environment => "environment",
            Self::PacketInvalid => "packet_invalid",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SendBackCounts {
    pub check: u64,
    pub done_test: u64,
    pub audit: u64,
    pub conflict: u64,
    pub max_send_backs: u64,
    pub audit_no_verdict: u64,
    /// Environment/toolchain send-backs: never charged to the task's send-back budget.
    pub environment: u64,
    /// Invalid task-packet send-backs (e.g. a placeholder done-test): never charged.
    pub packet_invalid: u64,
}

impl SendBackCounts {
    pub(super) fn bump(&mut self, cause: SendBackCause) {
        match cause {
            SendBackCause::Check => self.check += 1,
            SendBackCause::DoneTest => self.done_test += 1,
            SendBackCause::Audit => self.audit += 1,
            SendBackCause::Conflict => self.conflict += 1,
            SendBackCause::MaxSendBacks => self.max_send_backs += 1,
            SendBackCause::AuditNoVerdict => self.audit_no_verdict += 1,
            SendBackCause::Environment => self.environment += 1,
            SendBackCause::PacketInvalid => self.packet_invalid += 1,
        }
    }
}

/// Cumulative skip counters: entry-passes across the life of the process (one waiting entry
/// skipped on one selection pass increments once), not distinct blocked entries. Use
/// [`super::GateMetricsSnapshot::blocked_now`] / [`super::GateMetricsSnapshot::blocked_entries`] for the last
/// pass and [`super::SlotTable`] for active/free slots. Lost on restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SkipCounts {
    /// Hard conflicts with an occupant (serial files or exclusive scopes).
    pub lease_overlap: u64,
    /// Optimistic write overlap with another active gate attempt only (never a running writer).
    pub lease_overlap_merge_risk: u64,
    pub selected_overlap: u64,
    pub head_of_line: u64,
    pub empty_lease: u64,
    pub retry_backoff: u64,
    pub no_worker: u64,
    pub headroom: u64,
    pub capacity: u64,
    pub one_per_worker: u64,
    pub slots_full: u64,
}

impl SkipCounts {
    pub(super) fn bump(&mut self, reason: SkipReason) {
        let counter = match reason {
            SkipReason::LeaseOverlapInFlight => &mut self.lease_overlap,
            SkipReason::LeaseOverlapInFlightMergeRisk => &mut self.lease_overlap_merge_risk,
            SkipReason::OverlapSelected => &mut self.selected_overlap,
            SkipReason::HeadOfLine => &mut self.head_of_line,
            SkipReason::EmptyLease => &mut self.empty_lease,
            SkipReason::RetryBackoff => &mut self.retry_backoff,
            SkipReason::NoWorker => &mut self.no_worker,
            SkipReason::WorkerHeadroom => &mut self.headroom,
            SkipReason::WorkerCapacity => &mut self.capacity,
            SkipReason::WorkersFull => &mut self.one_per_worker,
            SkipReason::SlotsFull => &mut self.slots_full,
        };
        *counter = counter.saturating_add(1);
    }

    /// Counts one selection pass (each skipped entry is counted once for that pass).
    #[must_use]
    pub fn from_skips(skips: &[(i64, SkipReason)]) -> Self {
        let mut counts = Self::default();
        for (_, reason) in skips {
            counts.bump(*reason);
        }
        counts
    }
}
