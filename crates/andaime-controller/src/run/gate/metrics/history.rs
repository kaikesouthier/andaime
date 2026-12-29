//! The history of a run's gate, computed from its durable `gate_attempt` rows.

use crate::run::gate::failure;
use andaime_store::{AttemptState, Store, StoreError};
use serde::Serialize;
use std::collections::BTreeMap;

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
            let class = failure::class_of(&row.cause).as_str().to_owned();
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
