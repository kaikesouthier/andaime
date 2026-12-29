//! The merge gate's numbers: its queue, how its attempts ended, and what is stuck in it.

use super::count;
use super::read::Read;
use crate::overview::inputs::{GateSetup, GateStats, WorkerCapacity};
use crate::overview::thresholds::{GATE_RATE_WINDOW_MS, NO_PROGRESS_MS};
use andaime_store::{AttemptState, EndedAttempt, GateRow, GateState};
use std::collections::{HashMap, HashSet};

/// How the gate's attempts of the last minutes ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct GateRates {
    pub(super) merges_15m: u32,
    pub(super) send_backs_15m: u32,
    pub(super) holds_15m: u32,
    pub(super) supersedes_15m: u32,
    pub(super) merges_30m: u32,
    /// The task whose attempts ended without a merge most often in the 15 minutes, and how often.
    pub(super) task_loop: Option<(String, u32)>,
}

/// The longest any of [`GateRates`] looks back.
pub(super) const GATE_RATES_LOOK_BACK_MS: i64 = NO_PROGRESS_MS;

/// Counts `attempts` at `now`; those that ended before [`GATE_RATES_LOOK_BACK_MS`] change nothing.
pub(super) fn gate_rates(attempts: &[EndedAttempt], now: i64) -> GateRates {
    let window_15 = now - GATE_RATE_WINDOW_MS;
    let window_30 = now - GATE_RATES_LOOK_BACK_MS;
    let mut rates = GateRates::default();
    let mut loops: HashMap<&str, u32> = HashMap::new();
    for a in attempts {
        if a.state == AttemptState::Merged {
            if a.ended_at >= window_15 {
                rates.merges_15m = rates.merges_15m.saturating_add(1);
            }
            if a.ended_at >= window_30 {
                rates.merges_30m = rates.merges_30m.saturating_add(1);
            }
            continue;
        }
        if a.ended_at < window_15 {
            continue;
        }
        let count = match a.state {
            AttemptState::SentBack => &mut rates.send_backs_15m,
            AttemptState::Held => &mut rates.holds_15m,
            AttemptState::Superseded => &mut rates.supersedes_15m,
            _ => continue,
        };
        *count = count.saturating_add(1);
        let n = loops.entry(a.task_id.as_str()).or_default();
        *n = n.saturating_add(1);
    }
    rates.task_loop = loops.into_iter().max_by_key(|(task, n)| (*n, *task)).map(|(t, n)| (t.to_owned(), n));
    rates
}

/// The entry that waits longest.
pub(super) fn oldest(read: &Read) -> Option<&GateRow> {
    read.gate_open.iter().min_by_key(|g| (g.entered_at, g.id))
}

/// The entry that is checked longest without an attempt that does it, and for how long.
pub(super) fn stuck_checking(read: &Read, now: i64) -> Option<(String, i64)> {
    let active: HashSet<i64> = read.active_attempts.iter().map(|a| a.gate_id).collect();
    let stuck = read.gate_open.iter().filter(|g| g.state == GateState::Checking && !active.contains(&g.id));
    stuck
        .map(|g| (g.task_id.clone(), now.saturating_sub(g.started_at.unwrap_or(g.entered_at)).max(0)))
        .max_by_key(|(_, wait)| *wait)
}

pub(super) fn stats(read: &Read, rates: &GateRates, setup: GateSetup, workers: &WorkerCapacity, now: i64) -> GateStats {
    let entries = |state: GateState| count(read.gate_open.iter().filter(|g| g.state == state).count());
    let (cap, per_worker) = (setup.parallelism.max(1), setup.per_worker.max(1));
    let (merged_today, sent_back_today) = read.today;
    GateStats {
        queued: entries(GateState::Queued),
        checking: entries(GateState::Checking),
        active_attempts: count(read.active_attempts.len()),
        cap,
        // Mirrors the gate scheduler's effective cap: configured parallelism clamped to the
        // what the eligible workers can check (at least one, so an offline fleet is reported as no
        // worker).
        cap_effective: cap.min(workers.eligible.max(1).saturating_mul(per_worker)),
        batch: setup.batch.max(1),
        per_worker,
        oldest_wait_ms: oldest(read).map_or(0, |g| now.saturating_sub(g.entered_at).max(0)),
        merged_today,
        sent_back_today,
        merges_15m: rates.merges_15m,
        send_backs_15m: rates.send_backs_15m,
        holds_15m: rates.holds_15m,
        supersedes_15m: rates.supersedes_15m,
        merges_30m: rates.merges_30m,
        stalled: false,
    }
}
