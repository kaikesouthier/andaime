//! What is written down while an attempt runs, so that a restart goes on from there.

use super::step::GateStep;
use super::verdict::set;
use super::{AttemptOutcome, superseded_not_running};
use crate::git::MAIN;
use crate::run::gate::below;
use crate::run::gate::below::Ground;
use andaime_store::{AttemptTimings, GateCheck, Level, NewEvent, TaskRow};

/// Records a gate event (best effort, like the gate always did).
pub(in crate::run::gate) async fn record_gate_event(
    ctx: &crate::run::RunCtx,
    level: Level,
    task: &str,
    title: String,
    detail: String,
) {
    let event = NewEvent { level, kind: "gate", subject: task.to_owned(), title, detail, link: "tasks" };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "could not record a gate event");
    }
}

/// Goes on while what is found out on `base` helps the task to land. Main itself always does. With
/// a landing lane ([`super::pooled`]) so does a main of before, and the work this one builds on (see
/// [`below`]): the lane checks what passed once more, together, on the main of that moment.
pub(super) async fn base_counts(
    ctx: &crate::run::RunCtx,
    task: &TaskRow,
    base: &str,
    merged: &str,
) -> Result<(), AttemptOutcome> {
    let stale = || AttemptOutcome::Stale { base: base.to_owned(), merged: merged.to_owned() };
    let main = ctx.repos.rev(&ctx.settings.project, MAIN).await.map_err(|e| AttemptOutcome::Infra(e.into()))?;
    if main.as_deref() == Some(base) {
        return Ok(());
    }
    if !crate::run::gate::pooled(ctx).await {
        return Err(stale());
    }
    match below::ground(ctx, task, base).await.map_err(AttemptOutcome::Infra)? {
        Ground::Main | Ground::Lower(_) => Ok(()),
        Ground::Gone => {
            Err(below::moved(task).map_or_else(stale, |(cause, reason)| AttemptOutcome::Superseded { cause, reason }))
        }
    }
}

/// Persists only an attempt's checks (and mirrors them to the gate row) while it is running,
/// so the concurrent check and audit loops never overwrite each other's progress.
pub(super) async fn persist_checks(
    ctx: &crate::run::RunCtx,
    attempt_id: i64,
    checks: &[GateCheck],
) -> Result<(), AttemptOutcome> {
    match ctx.store.attempt_checks(attempt_id, checks).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(superseded_not_running()),
        Err(e) => Err(AttemptOutcome::Infra(e.into())),
    }
}

/// Persists checks, audit counters and timings together at phase boundaries and terminal paths.
pub(super) async fn persist_progress(
    ctx: &crate::run::RunCtx,
    attempt_id: i64,
    checks: &[GateCheck],
    audits: u32,
    no_verdicts: u32,
    timings: &AttemptTimings,
) -> Result<(), AttemptOutcome> {
    match ctx.store.attempt_progress(attempt_id, checks, audits, no_verdicts, timings).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(superseded_not_running()),
        Err(e) => Err(AttemptOutcome::Infra(e.into())),
    }
}

/// Sets a step's displayed check state, mirroring a configured check that doubles as the task
/// done-test into the separate `done-test` entry.
pub(super) fn set_step_check(
    checks: &mut [GateCheck],
    step: &GateStep,
    state: &str,
    detail: String,
    cached: bool,
    duration_ms: Option<u64>,
) {
    set(checks, step.check_index, state, detail.clone(), cached, duration_ms);
    if let Some(i) = step.done_check_index {
        set(checks, i, state, detail, cached, duration_ms);
    }
}
