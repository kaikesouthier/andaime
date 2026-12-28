//! Gate metrics: process-local counters for one run's gate, and history computed from the
//! durable `gate_attempt` rows.

use super::select::SkipReason;
use andaime_store::{AttemptState, Store, StoreError};
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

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
    fn bump(&mut self, cause: SendBackCause) {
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
/// [`GateMetricsSnapshot::blocked_now`] / [`GateMetricsSnapshot::blocked_entries`] for the last
/// pass and [`SlotTable`] for active/free slots. Lost on restart.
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
    fn bump(&mut self, reason: SkipReason) {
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

/// Which slots of a run are held by active attempts.
///
/// `active_attempts` is the real count of active rows (even when a stored slot is outside the
/// configured cap or beyond the `used` array); `free_slots` lists slots inside `0..cap` that no
/// active attempt holds and never exceeds the remaining room (`cap - active`).
#[derive(Clone, Copy, Debug, Default)]
pub struct SlotTable {
    pub used: [bool; 8],
    pub cap: usize,
    active: usize,
    out_of_cap: usize,
}

impl SlotTable {
    #[must_use]
    pub fn from_active(active: &[andaime_store::GateAttemptRow], cap: usize) -> Self {
        let mut used = [false; 8];
        let cap_slots = cap.min(8);
        let mut out_of_cap = 0usize;
        for attempt in active {
            match usize::try_from(attempt.slot).ok().filter(|slot| *slot < cap_slots) {
                Some(slot) => {
                    if let Some(used) = used.get_mut(slot) {
                        *used = true;
                    }
                }
                None => out_of_cap += 1,
            }
        }
        Self { used, cap, active: active.len(), out_of_cap }
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        self.active
    }

    /// Active attempts whose stored slot lies outside the configured cap or the 8-slot table.
    #[must_use]
    pub fn out_of_cap_count(&self) -> usize {
        self.out_of_cap
    }

    #[must_use]
    pub fn used_count(&self) -> usize {
        self.used.iter().filter(|u| **u).count()
    }

    #[must_use]
    pub fn free_slots(&self) -> Vec<u32> {
        let room = self.cap.saturating_sub(self.active);
        let mut slots: Vec<u32> = (0..self.cap.min(8))
            .filter(|s| !self.used.get(*s).copied().unwrap_or(false))
            .filter_map(|s| u32::try_from(s).ok())
            .collect();
        slots.truncate(room.min(slots.len()));
        slots
    }
}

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Percentiles {
    pub p50: u64,
    pub p95: u64,
    pub max: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PhaseTotals {
    pub merge_ms: u64,
    pub checks_ms: u64,
    pub done_test_ms: u64,
    pub audit_ms: u64,
    pub landing_ms: u64,
}

/// History computed from the store, per run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AttemptStats {
    pub queue_wait_ms: Percentiles,
    /// How long ready attempts waited between `ready_at` and their end (batch/landing hold).
    pub ready_wait_ms: Percentiles,
    pub attempt_ms: Percentiles,
    pub phase_ms: PhaseTotals,
    pub stale_rounds: u64,
    pub send_backs_by_cause: Vec<(String, u64)>,
    /// All non-empty attempt causes grouped by typed failure class.
    pub failure_classes: Vec<(String, u64)>,
    pub holds: u64,
    pub merged: u64,
}

fn percentiles(mut values: Vec<u64>) -> Percentiles {
    values.sort_unstable();
    if values.is_empty() {
        return Percentiles::default();
    }
    let at = |num: usize, den: usize| {
        let n = values.len();
        let rank = (n.saturating_mul(num).saturating_add(den - 1)) / den;
        let idx = rank.saturating_sub(1).min(n - 1);
        values.get(idx).copied().unwrap_or(0)
    };
    Percentiles { p50: at(50, 100), p95: at(95, 100), max: values.last().copied().unwrap_or(0) }
}

/// How far back [`attempt_stats`] looks. A long run has thousands of attempts, and the old ones
/// say nothing about how the gate does now.
const STATS_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// Computes per-run gate attempt statistics from the durable rows of the attempts that ended in
/// the last 24 hours.
///
/// # Errors
/// The store read failed.
pub async fn attempt_stats(store: &Store, run_id: i64) -> Result<AttemptStats, StoreError> {
    let since = andaime_store::now_ms().saturating_sub(STATS_WINDOW_MS);
    let rows = store.gate_attempts_ended_since(run_id, since).await?;
    let mut waits = Vec::new();
    let mut ready_waits = Vec::new();
    let mut durations = Vec::new();
    let mut seen_gate = std::collections::HashSet::new();
    let mut phase = PhaseTotals::default();
    let mut stale_rounds = 0u64;
    let mut causes: BTreeMap<String, u64> = BTreeMap::new();
    let mut classes: BTreeMap<String, u64> = BTreeMap::new();
    let mut holds = 0u64;
    let mut merged = 0u64;
    for (row, entered_at) in &rows {
        if let Some(started) = row.started_at {
            if seen_gate.insert(row.gate_id) {
                waits.push(u64::try_from(started.saturating_sub(*entered_at)).unwrap_or(0));
            }
            if let Some(end) = row.ended_at.or(row.ready_at) {
                durations.push(u64::try_from(end.saturating_sub(started)).unwrap_or(0));
            }
        }
        if let (Some(ready), Some(ended)) = (row.ready_at, row.ended_at) {
            ready_waits.push(u64::try_from(ended.saturating_sub(ready)).unwrap_or(0));
        }
        phase.merge_ms = phase.merge_ms.saturating_add(row.timings.merge_ms);
        phase.checks_ms = phase.checks_ms.saturating_add(row.timings.checks_ms);
        phase.done_test_ms = phase.done_test_ms.saturating_add(row.timings.done_test_ms);
        phase.audit_ms = phase.audit_ms.saturating_add(row.timings.audit_ms);
        phase.landing_ms = phase.landing_ms.saturating_add(row.timings.landing_ms);
        if row.state == AttemptState::Superseded && (row.moves > 0 || row.cause.starts_with("main_moved")) {
            stale_rounds += 1;
        }
        if matches!(row.state, AttemptState::SentBack | AttemptState::Held) {
            let cause = if row.cause.is_empty() { "unknown".to_owned() } else { row.cause.clone() };
            *causes.entry(cause).or_default() += 1;
        }
        if !row.cause.is_empty() {
            let class = super::failure::class_of(&row.cause).as_str().to_owned();
            *classes.entry(class).or_default() += 1;
        }
        if row.state == AttemptState::Held {
            holds += 1;
        }
        if row.state == AttemptState::Merged {
            merged += 1;
        }
    }
    Ok(AttemptStats {
        queue_wait_ms: percentiles(waits),
        ready_wait_ms: percentiles(ready_waits),
        attempt_ms: percentiles(durations),
        phase_ms: phase,
        stale_rounds,
        send_backs_by_cause: causes.into_iter().collect(),
        failure_classes: classes.into_iter().collect(),
        holds,
        merged,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_store::{AttemptTimings, GateAttemptRow};

    fn attempt(slot: u32) -> GateAttemptRow {
        GateAttemptRow {
            id: 1,
            gate_id: 1,
            run_id: 1,
            task_id: "T-001".into(),
            attempt_no: 0,
            slot,
            worker_id: Some("w-01".into()),
            checkout_dir: "gate-attempts/demo/x".into(),
            gate_branch: "gate/T-001.1.0.x".into(),
            base_sha: None,
            task_head_sha: None,
            merged_sha: None,
            tree_sha: None,
            plan_fp: "fp".into(),
            env_tag: String::new(),
            state: AttemptState::Running,
            checks: Vec::new(),
            task_tests: None,
            sample: None,
            main_test: None,
            audits: 0,
            no_verdicts: 0,
            failures: 0,
            moves: 0,
            external_moves: 0,
            cause: String::new(),
            reason: String::new(),
            timings: AttemptTimings::default(),
            dir_clean: false,
            created_at: 0,
            started_at: None,
            ready_at: None,
            ended_at: None,
        }
    }

    #[test]
    fn slot_table_reports_actual_active_count_and_clamped_free_slots() {
        let empty = SlotTable::from_active(&[], 2);
        assert_eq!(empty.active_count(), 0);
        assert_eq!(empty.free_slots(), [0, 1]);

        let one = SlotTable::from_active(&[attempt(0)], 2);
        assert_eq!((one.active_count(), one.used_count()), (1, 1));
        assert_eq!(one.free_slots(), [1]);

        // A slot outside the configured cap still counts as an active attempt, but occupies no
        // free slot inside 0..cap and does not make free_slots exceed the remaining room.
        let outside = SlotTable::from_active(&[attempt(5)], 2);
        assert_eq!(outside.active_count(), 1, "active_attempts is the real active row count");
        assert_eq!(outside.used_count(), 0, "no slot inside 0..cap is marked used");
        assert_eq!(outside.out_of_cap_count(), 1);
        assert_eq!(outside.free_slots(), [0], "room is cap - active, not the raw unused slots");

        // More active rows than cap: zero free slots and no panic, even with slots >= 8.
        let over = SlotTable::from_active(&[attempt(0), attempt(1), attempt(9)], 2);
        assert_eq!((over.active_count(), over.out_of_cap_count()), (3, 1));
        assert!(over.free_slots().is_empty());

        let zero = SlotTable::from_active(&[attempt(0)], 0);
        assert_eq!(zero.active_count(), 1);
        assert!(zero.free_slots().is_empty());
    }

    /// A quiet run settles again and again; that alone must not fill the log with metrics.
    #[test]
    fn a_settle_attempt_is_counted_but_is_no_news() {
        let metrics = GateMetrics::new();
        let before = metrics.version();
        metrics.record_settle_attempt();
        assert_eq!(metrics.version(), before);
        assert_eq!(metrics.snapshot(&SlotTable::default()).settle_attempts, 1);
    }

    #[test]
    fn typed_failure_and_baseline_metrics_are_exposed() {
        let metrics = GateMetrics::new();
        metrics.record_check(true);
        metrics.record_check(false);
        metrics.record_baseline(true, false);
        metrics.record_baseline(false, true);
        metrics.record_failure_class("environment");
        metrics.record_failure_class("environment");
        metrics.record_failure_class("baseline_red_main");
        metrics.record_send_back(SendBackCause::Environment);
        metrics.record_send_back(SendBackCause::PacketInvalid);
        let snapshot = metrics.snapshot(&SlotTable::default());
        assert_eq!((snapshot.checks_cached, snapshot.checks_run), (1, 1));
        assert_eq!((snapshot.baseline_checks, snapshot.baseline_cache_hits, snapshot.baseline_failures), (2, 1, 1));
        assert_eq!(snapshot.failures_by_class.get("environment").copied(), Some(2));
        assert_eq!(snapshot.failures_by_class.get("baseline_red_main").copied(), Some(1));
        assert_eq!((snapshot.send_backs.environment, snapshot.send_backs.packet_invalid), (1, 1));
    }

    #[test]
    fn skip_counts_separate_hard_and_merge_risk_and_snapshot_each_pass() {
        let metrics = GateMetrics::new();
        let version = metrics.version();
        let first = [
            (1, SkipReason::LeaseOverlapInFlight),
            (2, SkipReason::LeaseOverlapInFlightMergeRisk),
            (3, SkipReason::LeaseOverlapInFlightMergeRisk),
            (4, SkipReason::HeadOfLine),
        ];
        metrics.record_selection(&first);
        assert_eq!(metrics.version(), version, "recording a selection does not bump the log version");
        let snapshot = metrics.snapshot(&SlotTable::default());
        assert_eq!(snapshot.blocked_entries, 4);
        assert_eq!(
            (
                snapshot.blocked_now.lease_overlap,
                snapshot.blocked_now.lease_overlap_merge_risk,
                snapshot.blocked_now.head_of_line
            ),
            (1, 2, 1)
        );
        assert_eq!(snapshot.skips, snapshot.blocked_now, "cumulative and last-pass agree on the first pass");

        // A later pass replaces blocked_now but accumulates skips.
        metrics.record_selection(&[(5, SkipReason::NoWorker)]);
        let snapshot = metrics.snapshot(&SlotTable::default());
        assert_eq!(snapshot.blocked_entries, 1);
        assert_eq!((snapshot.blocked_now.lease_overlap, snapshot.blocked_now.no_worker), (0, 1));
        assert_eq!(
            (snapshot.skips.lease_overlap, snapshot.skips.lease_overlap_merge_risk, snapshot.skips.no_worker),
            (1, 2, 1)
        );

        // Limits and batch state are exposed separately from configured values.
        metrics.set_limits(4, 3, 4, 3);
        metrics.set_batch_state(true, "waiting");
        let snapshot = metrics.snapshot(&SlotTable::from_active(&[], 3));
        assert_eq!((snapshot.configured_parallelism, snapshot.eligible_workers, snapshot.cap), (4, 3, 3));
        assert_eq!((snapshot.configured_batch_size, snapshot.effective_batch_size), (4, 3));
        assert!(snapshot.batch_waiting);
        assert_eq!(snapshot.last_batch_decision, "waiting");
    }
}
