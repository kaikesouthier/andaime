//! What the overseer changes of the plan: the work that is missing, what goes first, the phase the run is in.

use super::acts::did;
use super::ask::told;
use super::repair::cluster_arg;
use super::{OverseerTool, arg, failed};
use crate::run::done::{RUN_DONE, is_done};
use crate::run::plan::{PlanRequest, TASK_PRIORITIES};
use crate::run::prove::steers;
use crate::run::{RunCtx, RunEvent};
use andaime_agent::HostResult;
use serde_json::Value;

impl OverseerTool {
    /// `replan`.
    pub(super) async fn replan(&self, ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
        if is_done(ctx).await {
            return Err(HostResult::error(format!("Error: {RUN_DONE}; there is nothing to plan.")));
        }
        let how = arg(args, "instructions")?;
        let cluster = cluster_arg(ctx, args)?;
        let what = cluster.as_deref().map_or_else(|| "a re-plan".to_owned(), |c| format!("a re-plan of `{c}`"));
        let reason = format!("The overseer asks for a re-plan: {how}");
        // Where outcomes ask for the work, a re-plan is for upkeep.
        let max_tasks = usize::from(steers(ctx).await);
        let request = PlanRequest { cluster, max_tasks, ..PlanRequest::overseer(reason) };
        let queued = self.ask_planner(request).await?;
        let answer = told(queued, &what)?;
        did(ctx, &format!("asked for {what}"), how).await;
        Ok(answer)
    }

    /// `set_phase`.
    pub(super) async fn set_phase(&self, ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
        let phase = arg(args, "phase")?;
        if !self.shared.phases.iter().any(|p| p == phase) {
            return Err(HostResult::error(format!("Error: `phase` must be one of {}.", self.shared.phases.join(", "))));
        }
        ctx.store.set_run_phase(ctx.run_id, phase).await.map_err(|e| failed(&e))?;
        ctx.emit(RunEvent::Run);
        Ok(HostResult::ok(format!("The run is in phase {phase}.")))
    }
}

/// `set_priority`.
pub(super) async fn set_priority(ctx: &RunCtx, args: &Value) -> Result<HostResult, HostResult> {
    let task = OverseerTool::task(ctx, args).await?;
    let priority = arg(args, "priority")?;
    if !TASK_PRIORITIES.contains(&priority) {
        return Err(HostResult::error(format!("Error: `priority` must be one of {}.", TASK_PRIORITIES.join(", "))));
    }
    ctx.store.set_task_priority(&task.id, priority).await.map_err(|e| failed(&e))?;
    ctx.emit(RunEvent::Task { id: task.id.clone() });
    did(ctx, &format!("gave {} priority {priority}", task.id), "").await;
    Ok(HostResult::ok(format!("{} now has priority {priority}.", task.id)))
}
