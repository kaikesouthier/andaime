//! Gate metrics: process-local counters for one run's gate, and history computed from the
//! durable `gate_attempt` rows.

mod counts;
mod history;
mod slots;

pub use counts::{SendBackCause, SendBackCounts, SkipCounts};
pub use history::{AttemptStats, Percentiles, PhaseTotals, attempt_stats};
pub use slots::SlotTable;

use super::select::SkipReason;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// A point-in-time view of the gate for logs and tests.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GateMetricsSnapshot {
    pub active_attempts: usize,
    /// Effective cap (configured parallelism clamped to eligible workers and the kill switch).
    pub cap: usize,
    /// Configured `gate_parallelism` before clamping.
    pub configured_parallelism: usize,
    pub eligible_workers: usize,
    pub free_slots: usize,
    pub queued: usize,
    pub checking: usize,
    pub ready_to_land: usize,
    pub attempts_started: u64,
    pub attempts_merged: u64,
    pub attempts_superseded: u64,
    pub cas_wins: u64,
    pub cas_losses_sibling: u64,
    pub cas_losses_external: u64,
    pub conflicts_sent_back: u64,
    pub send_backs: SendBackCounts,
    pub holds: u64,
    pub settle_attempts: u64,
    pub audit_started: u64,
    pub audit_no_verdict: u64,
    /// Checks executed on a worker (cached checks excluded).
    pub checks_run: u64,
    /// Check results served from the verified gate cache.
    pub checks_cached: u64,
    /// Baseline checks evaluated (including cached baseline verdicts).
    pub baseline_checks: u64,
    /// Baseline verdicts served from the baseline cache.
    pub baseline_cache_hits: u64,
    /// Baseline checks that failed on main too (pre-existing, never charged to the task).
    pub baseline_failures: u64,
    /// Failure counts by typed class (`task_code`, `environment`, `baseline_red_main`, ...).
    pub failures_by_class: BTreeMap<String, u64>,
    pub batches_started: u64,
    pub batches_landed: u64,
    pub batch_tasks_landed: u64,
    pub batches_failed: u64,
    pub batches_superseded: u64,
    pub configured_batch_size: usize,
    /// The batch size in effect: 1 while the parallel switch is off.
    pub effective_batch_size: usize,
    pub batch_waiting: bool,
    /// What the landing lane did last: `idle`, `waiting` (for room or for research to land) or
    /// `started` (empty before the first tick).
    pub last_batch_decision: String,
    /// Cumulative skip counters (entry-passes, not distinct entries).
    pub skips: SkipCounts,
    /// Entries skipped in the last selection pass (distinct entries blocked then).
    pub blocked_entries: usize,
    /// Why the last selection pass skipped entries (not cumulative).
    pub blocked_now: SkipCounts,
}

/// Process-local gate counters. Lost on restart; [`attempt_stats`] recovers history from the
/// store.
#[derive(Default)]
pub struct GateMetrics {
    attempts_started: AtomicU64,
    attempts_merged: AtomicU64,
    attempts_superseded: AtomicU64,
    cas_wins: AtomicU64,
    cas_losses_sibling: AtomicU64,
    cas_losses_external: AtomicU64,
    conflicts_sent_back: AtomicU64,
    holds: AtomicU64,
    settle_attempts: AtomicU64,
    audit_started: AtomicU64,
    audit_no_verdict: AtomicU64,
    checks_run: AtomicU64,
    checks_cached: AtomicU64,
    baseline_checks: AtomicU64,
    baseline_cache_hits: AtomicU64,
    baseline_failures: AtomicU64,
    failures_by_class: Mutex<BTreeMap<String, u64>>,
    batches_started: AtomicU64,
    batches_landed: AtomicU64,
    batch_tasks_landed: AtomicU64,
    batches_failed: AtomicU64,
    batches_superseded: AtomicU64,
    queued: AtomicUsize,
    checking: AtomicUsize,
    ready_to_land: AtomicUsize,
    configured_parallelism: AtomicUsize,
    eligible_workers: AtomicUsize,
    configured_batch_size: AtomicUsize,
    effective_batch_size: AtomicUsize,
    batch_waiting: AtomicBool,
    last_batch_decision: Mutex<String>,
    blocked_entries: AtomicUsize,
    blocked_now: Mutex<SkipCounts>,
    send_backs: Mutex<SendBackCounts>,
    skips: Mutex<SkipCounts>,
    version: AtomicU64,
}

impl std::fmt::Debug for GateMetrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GateMetrics").field("version", &self.version()).finish_non_exhaustive()
    }
}

impl GateMetrics {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn touched(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_attempt_started(&self) {
        Self::bump(&self.attempts_started);
        self.touched();
    }

    pub fn record_attempt_merged(&self) {
        Self::bump(&self.attempts_merged);
        self.touched();
    }

    pub fn record_superseded(&self, _main_moved: bool) {
        Self::bump(&self.attempts_superseded);
        self.touched();
    }

    pub fn record_cas_win(&self) {
        Self::bump(&self.cas_wins);
        self.touched();
    }

    pub fn record_cas_loss(&self, sibling: bool) {
        Self::bump(if sibling { &self.cas_losses_sibling } else { &self.cas_losses_external });
        self.touched();
    }

    pub fn record_conflict_sent_back(&self) {
        Self::bump(&self.conflicts_sent_back);
        self.touched();
    }

    pub fn record_send_back(&self, cause: SendBackCause) {
        let mut counts = self.send_backs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        counts.bump(cause);
        drop(counts);
        self.touched();
    }

    pub fn record_hold(&self) {
        Self::bump(&self.holds);
        self.touched();
    }

    /// Counts one settle. It does not change the version: an idle run settles after every event,
    /// and a new version makes the scheduler read and log every gauge again.
    pub fn record_settle_attempt(&self) {
        Self::bump(&self.settle_attempts);
    }

    pub fn record_audit_started(&self) {
        Self::bump(&self.audit_started);
        self.touched();
    }

    pub fn record_audit_no_verdict(&self) {
        Self::bump(&self.audit_no_verdict);
        self.touched();
    }

    /// Records one check job's result: `cached` when the gate cache answered it without a shell.
    pub fn record_check(&self, cached: bool) {
        if cached {
            Self::bump(&self.checks_cached);
        } else {
            Self::bump(&self.checks_run);
        }
        self.touched();
    }

    /// Records one baseline check evaluation: `cached` when a cached baseline verdict answered
    /// it, `red` when the check failed on main too (pre-existing, not the task's fault).
    pub fn record_baseline(&self, cached: bool, red: bool) {
        Self::bump(&self.baseline_checks);
        if cached {
            Self::bump(&self.baseline_cache_hits);
        }
        if red {
            Self::bump(&self.baseline_failures);
        }
        self.touched();
    }

    /// Records one failure by typed class (`task_code`, `environment`, `baseline_red_main`, ...).
    pub fn record_failure_class(&self, class: &str) {
        let mut counts = self.failures_by_class.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *counts.entry(class.to_owned()).or_default() += 1;
        drop(counts);
        self.touched();
    }

    pub fn record_batch_started(&self) {
        Self::bump(&self.batches_started);
        self.touched();
    }

    pub fn record_batch_landed(&self, tasks: usize) {
        Self::bump(&self.batches_landed);
        self.batch_tasks_landed.fetch_add(u64::try_from(tasks).unwrap_or(u64::MAX), Ordering::Relaxed);
        self.touched();
    }

    pub fn record_batch_failed(&self) {
        Self::bump(&self.batches_failed);
        self.touched();
    }

    pub fn record_batch_superseded(&self) {
        Self::bump(&self.batches_superseded);
        self.touched();
    }

    /// Records one selection pass: the per-pass blocked snapshot is replaced and the cumulative
    /// skip counters grow. Deliberately does not bump `version`: skip-heavy idle passes must not
    /// make logs treat every tick as a metric change.
    pub fn record_selection(&self, skips: &[(i64, SkipReason)]) {
        let by_reason = SkipCounts::from_skips(skips);
        self.blocked_entries.store(skips.len(), Ordering::Relaxed);
        *self.blocked_now.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = by_reason;
        let mut total = self.skips.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, reason) in skips {
            total.bump(*reason);
        }
    }

    /// Cumulative skip counter update (kept for callers that record one skip at a time).
    /// Does not update the per-pass snapshot and does not bump `version`.
    pub fn record_skip(&self, _gate_id: i64, reason: SkipReason) {
        let mut skips = self.skips.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        skips.bump(reason);
    }

    pub fn set_gauges(&self, queued: usize, checking: usize, ready_to_land: usize) {
        self.queued.store(queued, Ordering::Relaxed);
        self.checking.store(checking, Ordering::Relaxed);
        self.ready_to_land.store(ready_to_land, Ordering::Relaxed);
    }

    /// Exposes configured versus effective capacity (configured parallelism/batch clamped to the
    /// eligible workers and the kill switch).
    pub fn set_limits(
        &self,
        configured_parallelism: usize,
        eligible_workers: usize,
        configured_batch_size: usize,
        effective_batch_size: usize,
    ) {
        self.configured_parallelism.store(configured_parallelism, Ordering::Relaxed);
        self.eligible_workers.store(eligible_workers, Ordering::Relaxed);
        self.configured_batch_size.store(configured_batch_size, Ordering::Relaxed);
        self.effective_batch_size.store(effective_batch_size, Ordering::Relaxed);
    }

    pub fn set_batch_state(&self, waiting: bool, decision: &str) {
        self.batch_waiting.store(waiting, Ordering::Relaxed);
        *self.last_batch_decision.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = decision.to_owned();
    }

    #[must_use]
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn snapshot(&self, table: &SlotTable) -> GateMetricsSnapshot {
        GateMetricsSnapshot {
            active_attempts: table.active_count(),
            cap: table.cap,
            configured_parallelism: self.configured_parallelism.load(Ordering::Relaxed),
            eligible_workers: self.eligible_workers.load(Ordering::Relaxed),
            free_slots: table.free_slots().len(),
            queued: self.queued.load(Ordering::Relaxed),
            checking: self.checking.load(Ordering::Relaxed),
            ready_to_land: self.ready_to_land.load(Ordering::Relaxed),
            attempts_started: self.attempts_started.load(Ordering::Relaxed),
            attempts_merged: self.attempts_merged.load(Ordering::Relaxed),
            attempts_superseded: self.attempts_superseded.load(Ordering::Relaxed),
            cas_wins: self.cas_wins.load(Ordering::Relaxed),
            cas_losses_sibling: self.cas_losses_sibling.load(Ordering::Relaxed),
            cas_losses_external: self.cas_losses_external.load(Ordering::Relaxed),
            conflicts_sent_back: self.conflicts_sent_back.load(Ordering::Relaxed),
            send_backs: self.send_backs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
            holds: self.holds.load(Ordering::Relaxed),
            settle_attempts: self.settle_attempts.load(Ordering::Relaxed),
            audit_started: self.audit_started.load(Ordering::Relaxed),
            audit_no_verdict: self.audit_no_verdict.load(Ordering::Relaxed),
            checks_run: self.checks_run.load(Ordering::Relaxed),
            checks_cached: self.checks_cached.load(Ordering::Relaxed),
            baseline_checks: self.baseline_checks.load(Ordering::Relaxed),
            baseline_cache_hits: self.baseline_cache_hits.load(Ordering::Relaxed),
            baseline_failures: self.baseline_failures.load(Ordering::Relaxed),
            failures_by_class: self.failures_by_class.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
            batches_started: self.batches_started.load(Ordering::Relaxed),
            batches_landed: self.batches_landed.load(Ordering::Relaxed),
            batch_tasks_landed: self.batch_tasks_landed.load(Ordering::Relaxed),
            batches_failed: self.batches_failed.load(Ordering::Relaxed),
            batches_superseded: self.batches_superseded.load(Ordering::Relaxed),
            configured_batch_size: self.configured_batch_size.load(Ordering::Relaxed),
            effective_batch_size: self.effective_batch_size.load(Ordering::Relaxed),
            batch_waiting: self.batch_waiting.load(Ordering::Relaxed),
            last_batch_decision: self
                .last_batch_decision
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            skips: self.skips.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
            blocked_entries: self.blocked_entries.load(Ordering::Relaxed),
            blocked_now: self.blocked_now.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
        }
    }
}

#[cfg(test)]
#[path = "metrics_tests.rs"]
mod tests;
