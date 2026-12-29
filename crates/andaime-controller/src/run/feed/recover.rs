//! Tasks that a passing fault paused go back to work, or ask for a repair.

use crate::run::flow::FlowLimits;
use crate::run::plan::{PlanAsk, PlanRequest, held};
use crate::run::{RunCtx, RunEvent};
use andaime_store::{FailureClass, Level, NewEvent, RecoveryAction, now_ms};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

/// Bounded automatic recovery of paused tasks. Deterministic normalization/requeue actions
/// happen in the store; a packet that needs planning skill is marked repair-pending, so that the
/// next look does not ask again (a paused task is not dispatched either way), and sent as a
/// `Reissue` plan request. Returns `false` when the planner channel is closed.
pub(super) async fn recover_paused(ctx: &RunCtx, limits: &FlowLimits, replan: &mpsc::Sender<PlanAsk>) -> bool {
    let now = now_ms();
    let actions = match ctx
        .store
        .recover_paused_tasks(ctx.run_id, &limits.recovery_limits(), now, ctx.settings.lease_policy)
        .await
    {
        Ok(actions) => actions,
        Err(e) => {
            tracing::warn!(error = %e, "could not run paused-task recovery");
            return true;
        }
    };
    for action in actions {
        match action {
            RecoveryAction::Normalized { task, from, to } => tell_normalized(ctx, task, &from, &to).await,
            RecoveryAction::Reissued { task, class, attempts } => {
                tell_requeued(ctx, task, class, (attempts, limits.max_reissues_per_lineage)).await;
            }
            RecoveryAction::NeedsRepair { task, class, reason } => {
                if !ask_for_repair(ctx, replan, &task, class, &reason).await {
                    return false;
                }
            }
            RecoveryAction::Deferred { .. } => {}
            RecoveryAction::Escalated { task, class, reason } => tell_given_up(ctx, &task, class, &reason).await,
        }
    }
    true
}

/// Its done-test was put right, and it is in the queue again.
async fn tell_normalized(ctx: &RunCtx, task: String, from: &str, to: &str) {
    let event = NewEvent {
        level: Level::Note,
        kind: "task",
        subject: task.clone(),
        title: format!("{task} was repaired automatically"),
        detail: format!("Its done-test was normalized from `{from}` to `{to}` and the task was requeued."),
        link: "tasks",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording an automatic task repair failed");
    }
    ctx.emit(RunEvent::Task { id: task });
}

/// It is in the queue again as it was, for the `attempts`th time of at most `most`.
async fn tell_requeued(ctx: &RunCtx, task: String, class: FailureClass, (attempts, most): (u32, u32)) {
    let event = NewEvent {
        level: Level::Note,
        kind: "task",
        subject: task.clone(),
        title: format!("{task} was requeued automatically"),
        detail: format!(
            "A {} failure paused it; it was requeued with its counters reset (automatic attempt {attempts} of \
             {most}).",
            class.as_str()
        ),
        link: "tasks",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording an automatic task reissue failed");
    }
    ctx.emit(RunEvent::Task { id: task });
}

/// Asks the planner to repair `task`, unless the owner holds the planner. Returns `false` when the
/// planner channel is closed.
async fn ask_for_repair(
    ctx: &RunCtx,
    replan: &mpsc::Sender<PlanAsk>,
    task: &str,
    class: FailureClass,
    reason: &str,
) -> bool {
    if held(ctx, &ctx.names.planner(1)).await || !mark_for_repair(ctx, task).await {
        return true;
    }
    let req = repair_request(ctx, task, class, reason).await;
    match replan.try_send(req.into()) {
        Ok(()) => tell_repair_asked(ctx, task, class, reason).await,
        Err(TrySendError::Full(_)) => {
            if let Err(e) = ctx.store.set_task_repair_pending(task, false).await {
                tracing::warn!(task = %task, error = %e, "could not release a task's repair marker");
            }
        }
        Err(TrySendError::Closed(_)) => {
            let _ = ctx.store.set_task_repair_pending(task, false).await;
            return false;
        }
    }
    true
}

/// Marks `task` as waiting for its repair. Returns whether it is marked.
async fn mark_for_repair(ctx: &RunCtx, task: &str) -> bool {
    match ctx.store.set_task_repair_pending(task, true).await {
        Ok(marked) => marked,
        Err(e) => {
            tracing::warn!(task = %task, error = %e, "could not hold a task for automatic repair");
            false
        }
    }
}

/// What the planner is asked to do about `task`.
async fn repair_request(ctx: &RunCtx, task: &str, class: FailureClass, reason: &str) -> PlanRequest {
    let title = match ctx.store.task(task).await {
        Ok(Some(row)) => row.title,
        _ => String::new(),
    };
    let body = format!(
        "The feeder needs a repair for paused task {task} ({title}) after a {} failure: {reason}\nUse \
         `amend_task` to fix its packet in place (done_test/files/deps) or `add_tasks` with \
         \"replaces\": \"{task}\" to split or replace it. Do not pause it first.",
        class.as_str()
    );
    PlanRequest::reissue(&[task], body)
}

/// The planner has the request: it counts as one of the task's automatic attempts.
async fn tell_repair_asked(ctx: &RunCtx, task: &str, class: FailureClass, reason: &str) {
    if let Err(e) = ctx.store.count_auto_reissue(task).await {
        tracing::warn!(task = %task, error = %e, "could not count an automatic repair request");
    }
    let event = NewEvent {
        level: Level::Note,
        kind: "plan",
        subject: ctx.names.planner(1),
        title: format!("The feeder asked to repair {task}"),
        detail: format!("{} failure: {reason}", class.as_str()),
        link: "tasks",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording an automatic repair request failed");
    }
}

/// Nothing more is tried for `task` by itself.
async fn tell_given_up(ctx: &RunCtx, task: &str, class: FailureClass, reason: &str) {
    // The prover gives its own pieces of work up and hands the next one out.
    let own = matches!(ctx.store.task(task).await, Ok(Some(row)) if row.own_piece() || row.builds_slice());
    let next = if own { "The next piece of work follows it" } else { "Repair, reissue or reassign it" };
    let event = NewEvent {
        level: if own { Level::Info } else { Level::Warn },
        kind: "task",
        subject: task.to_owned(),
        title: if own { format!("{task} is given up") } else { format!("Paused task {task} needs repair") },
        detail: format!("Automatic recovery stopped ({}): {reason}. {next}.", class.as_str()),
        link: "tasks",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording a paused-task escalation failed");
    }
}

#[cfg(test)]
#[path = "recover_tests.rs"]
mod tests;
