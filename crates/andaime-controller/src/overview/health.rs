//! A run's health, read from the store and the live workers.

mod gate;
mod read;
mod team;

use super::assess::assess;
use super::inputs::{GateSetup, HealthInputs, PassedOver, WorkerCapacity};
use super::issue::{RunHealth, how_long_ms};
use super::pressure::{ProviderPressure, pressure_from_limiters, pressure_from_schedulers};
use crate::run::flow::gate_is_full;
use crate::run::{RunCtx, seats};
use andaime_store::{AgentRow, AgentState, RunRow, Store, StoreError, TaskRow};
use read::Read;
use team::Halts;

/// `n`, as the counts of a run's health are kept.
fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Loads the durable rows and derives the run health at `now`.
///
/// # Errors
/// The store read failed.
pub async fn load_run_health(
    store: &Store,
    run_id: i64,
    setup: GateSetup,
    workers: WorkerCapacity,
    provider: &ProviderPressure,
    now: i64,
) -> Result<RunHealth, StoreError> {
    let run = store.run_by_id(run_id).await?;
    let tasks = store.open_tasks(run_id).await?;
    let agents = store.agents(run_id).await?;
    let rows = RunRows { run_id, run: run.as_ref(), open_tasks: &tasks, agents: &agents };
    run_health(store, rows, setup, workers, provider, now).await
}

/// The rows of a run its health is derived from that a caller may have read already.
#[derive(Clone, Copy)]
pub(super) struct RunRows<'a> {
    pub(super) run_id: i64,
    pub(super) run: Option<&'a RunRow>,
    /// Merged and replaced tasks say nothing about how the run is doing, and are nearly all of
    /// them.
    pub(super) open_tasks: &'a [TaskRow],
    pub(super) agents: &'a [AgentRow],
}

impl RunRows<'_> {
    fn paused(&self) -> bool {
        self.run.is_some_and(|r| r.paused)
    }

    fn done(&self) -> bool {
        self.run.is_some_and(|r| r.done_at.is_some())
    }
}

/// [`load_run_health`] from `rows`, reading only what they do not hold.
pub(super) async fn run_health(
    store: &Store,
    rows: RunRows<'_>,
    setup: GateSetup,
    workers: WorkerCapacity,
    provider: &ProviderPressure,
    now: i64,
) -> Result<RunHealth, StoreError> {
    let read = Read::of(store, rows, now).await?;
    let (tasks, paused) = (rows.open_tasks, rows.paused());
    let team: Vec<&AgentRow> = rows.agents.iter().filter(|a| !a.is_retired()).collect();
    let halts = Halts::of(&team, &rows, &read, provider, now);
    let rates = gate::gate_rates(&read.ended, now);
    let gate_full = gate_is_full(tasks, read.gate_open.len(), &setup.limits);
    let idle_spare = team.iter().filter(|a| a.state == AgentState::Idle && seats::is_spare(a));
    let turns = read.bad_turns();
    let inputs = HealthInputs {
        now,
        paused,
        done: rows.done(),
        steered: read.steered,
        gate: gate::stats(&read, &rates, setup, &workers, now),
        gate_oldest_at: gate::oldest(&read).map(|g| g.entered_at),
        gate_full,
        stuck_checking: gate::stuck_checking(&read, now),
        task_loop: rates.task_loop,
        agents: halts.stats(&team),
        work: team::work(tasks),
        passed_over: PassedOver::of(tasks, &team, gate_full, now),
        spare: count(idle_spare.count()),
        stale_oldest_at: halts.stale_oldest_at,
        idle_with_task_sample: halts.idle_with_task.sample,
        stale_sample: halts.stale.sample,
        orphaned_sample: halts.orphaned.sample,
        ghost_sample: halts.ghosts.sample,
        last_task_change_ms: team::last_change_ms(tasks, now),
        feeder_asks_15m: read.feeder_asks,
        exec_failures_15m: read.exec_failures.iter().fold(0u32, |acc, (_, n)| acc.saturating_add(*n)),
        execs_15m: read.execs,
        bad_turns_15m: turns.all,
        lazy_turns_15m: turns.lazy,
        truncated_turns_15m: turns.truncated,
        standstill: read.standstill,
        idle: read.idle,
        workers,
        provider: provider.clone(),
    };
    Ok(assess(&inputs))
}

/// [`health_now`] from rows a caller already read: only what they do not hold is read.
///
/// # Errors
/// The store read failed.
pub async fn health_with_rows(
    ctx: &RunCtx,
    run: Option<&RunRow>,
    open_tasks: &[TaskRow],
    agents: &[AgentRow],
    now: i64,
) -> Result<RunHealth, StoreError> {
    let workers =
        WorkerCapacity::of(&ctx.hub.live_workers(), &ctx.settings.exclude_workers, ctx.settings.sandbox.is_some());
    let mut provider = pressure_from_schedulers(&ctx.models.schedulers());
    provider.merge(&pressure_from_limiters(&ctx.models.limiter_snapshots(), None));
    provider.apply_telemetry(&ctx.models.limit_telemetry());
    let rows = RunRows { run_id: ctx.run_id, run, open_tasks, agents };
    run_health(&ctx.store, rows, GateSetup::of(&ctx.settings), workers, &provider, now).await
}

/// The live health of a run, with workers and provider pressure read from its context.
///
/// # Errors
/// The store read failed.
pub async fn health_now(ctx: &RunCtx, now: i64) -> Result<RunHealth, StoreError> {
    let run = ctx.store.run_by_id(ctx.run_id).await?;
    let tasks = ctx.store.open_tasks(ctx.run_id).await?;
    let agents = ctx.store.agents(ctx.run_id).await?;
    health_with_rows(ctx, run.as_ref(), &tasks, &agents, now).await
}

/// Whether a status card's words contradict the live run facts. `None` when they do not; `Some`
/// with the facts when a claim such as "graph drained" or "gate backlog cleared" is false.
#[must_use]
pub fn status_contradicts_health(text: &str, health: &RunHealth) -> Option<String> {
    let lower = text.to_lowercase();
    let claims_clear = [
        "drained",
        "cleared",
        "is empty",
        "now empty",
        "queue empty",
        "gate empty",
        "all clear",
        "caught up",
        "no backlog",
        "nothing waiting",
        "no tasks waiting",
        "backlog is gone",
        "queue is gone",
    ]
    .iter()
    .any(|p| lower.contains(p));
    if !claims_clear {
        return None;
    }
    let gate_open = health.gate.queued.saturating_add(health.gate.checking);
    let about_gate = lower.contains("gate") || lower.contains("queue") || lower.contains("backlog");
    if about_gate && gate_open == 0 && health.gate.active_attempts == 0 {
        return None;
    }
    let working = health.agents.working();
    if gate_open == 0 && health.gate.active_attempts == 0 && health.work.open_tasks == 0 && working == 0 {
        return None;
    }
    Some(format!(
        "{} tasks are still open ({} ready, {} running, {} in gate, {} sent back); {} agents working; gate: {} queued, \
         {} checking, {} of {} attempts active, oldest wait {}; today {} merged, {} sent back",
        health.work.open_tasks,
        health.work.ready,
        health.work.running,
        health.work.gate,
        health.work.sent_back,
        working,
        health.gate.queued,
        health.gate.checking,
        health.gate.active_attempts,
        health.gate.cap,
        how_long_ms(health.gate.oldest_wait_ms),
        health.gate.merged_today,
        health.gate.sent_back_today
    ))
}

#[cfg(test)]
#[path = "health_tests.rs"]
mod tests;
