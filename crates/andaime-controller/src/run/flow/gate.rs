//! The gate's part of the flow: what has to pass it, whether it is full, and how fast it works.

use super::limits::FlowLimits;
use crate::config::MAX_GATE_PARALLELISM;
use andaime_store::{GateRow, GateState, TaskRow, TaskState};
use serde::Serialize;

/// Research ends with notes and merges directly; every other kind passes through the build gate.
#[must_use]
pub fn gate_bound(task: &TaskRow) -> bool {
    task.kind != "research"
}

/// Whether the gate takes no new build work now: as many build tasks run, are in it or were sent
/// back as may, or its queue (`in_gate` entries) is at its limit. Builders then idle by design.
#[must_use]
pub(crate) fn gate_is_full(tasks: &[TaskRow], in_gate: usize, limits: &FlowLimits) -> bool {
    let holds =
        |t: &&TaskRow| gate_bound(t) && matches!(t.state, TaskState::Running | TaskState::Gate | TaskState::SentBack);
    let at = |n: usize, limit: u32| u32::try_from(n).unwrap_or(u32::MAX) >= limit;
    at(tasks.iter().filter(holds).count(), limits.wip_limit()) || at(in_gate, limits.queue_limit())
}

/// The gate's queue, throughput and saturation state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GatePressure {
    pub queued: u32,
    pub checking: u32,
    /// Active gate entries (`queued + checking`).
    pub queue: u32,
    pub queue_limit: u32,
    pub queue_headroom: u32,
    /// Configured gate parallelism.
    pub parallelism: u32,
    /// Effective gate concurrency: `min(parallelism, eligible workers * gate_per_worker)`.
    pub effective_cap: u32,
    /// Gate batch size in effect (`gate_batch_size`; 1 when unbatched).
    pub batch_size: u32,
    /// Build tasks in `Running + Gate + SentBack`.
    pub wip: u32,
    pub wip_limit: u32,
    pub wip_headroom: u32,
    /// Longest wait of an active entry, from `entered_at` to now, in milliseconds.
    pub oldest_wait_ms: i64,
    /// EWMA of recent terminal gate round times (started/entered to done), in milliseconds.
    pub ewma_round_ms: i64,
    /// Estimated wait for the current queue, in milliseconds.
    pub eta_ms: i64,
    pub merged_15m: u32,
    pub merged_60m: u32,
    pub sent_back_60m: u32,
    /// Queue at its limit, WIP at its cap, or ETA past the target wait.
    pub saturated: bool,
    /// Gate has entries but none finishing within the stall threshold.
    pub stalled: bool,
}

pub(super) fn gate_pressure(
    tasks: &[TaskRow],
    gate_rows: &[GateRow],
    limits: &FlowLimits,
    wip: u32,
    now: i64,
) -> GatePressure {
    let parallelism = limits.gate_parallelism.clamp(1, MAX_GATE_PARALLELISM);
    let effective_cap = limits.effective_cap();
    let batch_size = limits.batch_size();
    let queue_limit = limits.queue_limit();
    let wip_limit = limits.wip_limit();
    let mut queued = gate_rows.iter().filter(|g| g.state == GateState::Queued).count();
    let checking = gate_rows.iter().filter(|g| g.state == GateState::Checking).count();
    let mut queue = queued + checking;
    if queue == 0 {
        // A snapshot built with task rows only (tests, or a race before gate rows show up).
        let gate_tasks = tasks.iter().filter(|t| t.state == TaskState::Gate).count();
        if gate_tasks > 0 {
            queued = gate_tasks;
            queue = gate_tasks;
        }
    }
    let active: Vec<&GateRow> =
        gate_rows.iter().filter(|g| matches!(g.state, GateState::Queued | GateState::Checking)).collect();
    let oldest_wait_ms = active.iter().map(|g| now.saturating_sub(g.entered_at).max(0)).max().unwrap_or(0);
    let mut rounds: Vec<(i64, i64, i64)> = gate_rows
        .iter()
        .filter(|g| matches!(g.state, GateState::Merged | GateState::SentBack))
        .filter_map(|g| {
            let done = g.done_at?;
            let start = g.started_at.unwrap_or(g.entered_at);
            Some((done, g.id, done.saturating_sub(start).max(0)))
        })
        .collect();
    rounds.sort_by_key(|(done, id, _)| (*done, *id));
    let mut ewma_round_ms = 0i64;
    for (_, _, dur) in &rounds {
        ewma_round_ms =
            if ewma_round_ms == 0 { *dur } else { (dur.saturating_add(ewma_round_ms.saturating_mul(3))) / 4 };
    }
    let queue_u32 = u32::try_from(queue).unwrap_or(u32::MAX);
    // A round checks up to `effective_cap` batches of `batch_size` entries together.
    let per_round = i64::from(effective_cap).saturating_mul(i64::from(batch_size)).max(1);
    let eta_ms = if ewma_round_ms > 0 && queue > 0 {
        let entries = i64::try_from(queue).unwrap_or(i64::MAX);
        let rounds = entries.saturating_add(per_round - 1) / per_round;
        rounds.saturating_mul(ewma_round_ms)
    } else {
        0
    };
    let mut merged_15m = 0u32;
    let mut merged_60m = 0u32;
    let mut sent_back_60m = 0u32;
    let last_done = rounds.last().map(|(done, _, _)| *done);
    for g in gate_rows {
        let Some(done) = g.done_at else { continue };
        let age = now.saturating_sub(done);
        if g.state == GateState::Merged {
            if age <= 15 * 60_000 {
                merged_15m = merged_15m.saturating_add(1);
            }
            if age <= 60 * 60_000 {
                merged_60m = merged_60m.saturating_add(1);
            }
        } else if g.state == GateState::SentBack && age <= 60 * 60_000 {
            sent_back_60m = sent_back_60m.saturating_add(1);
        }
    }
    let queue_headroom = queue_limit.saturating_sub(queue_u32);
    let wip_headroom = wip_limit.saturating_sub(wip);
    let saturated = queue_u32 >= queue_limit
        || wip >= wip_limit
        || (limits.target_gate_wait_ms > 0 && eta_ms >= limits.target_gate_wait_ms);
    let stalled = queue > 0
        && (oldest_wait_ms >= limits.gate_stall_ms
            || last_done.is_some_and(|d| now.saturating_sub(d) >= limits.gate_stall_ms));
    GatePressure {
        queued: u32::try_from(queued).unwrap_or(u32::MAX),
        checking: u32::try_from(checking).unwrap_or(u32::MAX),
        queue: queue_u32,
        queue_limit,
        queue_headroom,
        parallelism,
        effective_cap,
        batch_size,
        wip,
        wip_limit,
        wip_headroom,
        oldest_wait_ms,
        ewma_round_ms,
        eta_ms,
        merged_15m,
        merged_60m,
        sent_back_60m,
        saturated,
        stalled,
    }
}
