//! A task that goes nowhere is given out again, split, or asked of its planner.

use super::acts::did;
use super::ask::{ANSWER_WAIT, told};
use super::{OverseerTool, arg, failed};
use crate::run::plan::{MAX_TITLE_CHARS, PlanAsk, PlanRequest, Queued, as_written, quote, written_aside};
use crate::run::watch::owner_makes_progress;
use crate::run::{RunCtx, RunEvent};
use andaime_agent::HostResult;
use andaime_store::{StoreError, TaskRow, TaskState};
use serde_json::Value;
use tokio::sync::mpsc;

/// How often the overseer may have one task repaired: what two repairs did not mend, a third
/// does not either.
const MAX_REISSUES: u32 = 2;

impl OverseerTool {
    /// Hands a request to the plan master and waits to hear what became of it: `None` when it
    /// has not taken it in yet.
    pub(super) async fn ask_planner(&self, request: PlanRequest) -> Result<Option<Queued>, HostResult> {
        const GONE: &str = "Error: the plan master is not running.";
        let (ask, answer) = PlanAsk::answered(request);
        self.shared.replan.try_send(ask).map_err(|e| {
            HostResult::error(match e {
                mpsc::error::TrySendError::Full(_) => {
                    "Error: re-plans are already queued; wait for them before asking again."
                }
                mpsc::error::TrySendError::Closed(_) => GONE,
            })
        })?;
        match tokio::time::timeout(ANSWER_WAIT, answer).await {
            Ok(Ok(queued)) => Ok(Some(queued)),
            Ok(Err(_)) => Err(HostResult::error(GONE)),
            Err(_) => Ok(None),
        }
    }

    /// `split_task` and `reissue_task`: asks the plan master to replace a task by smaller ones,
    /// or to repair it. A task its agent moves on is refused. A stuck one is taken off its agent
    /// here and held, or the dispatcher would hand it out again before a planner is free; any
    /// other task stays in the queue until its planner starts.
    pub(super) async fn repair(&self, ctx: &RunCtx, args: &Value, split: bool) -> Result<HostResult, HostResult> {
        let task = Self::task(ctx, args).await?;
        let how = arg(args, "instructions")?;
        let repair = Repair { ctx, task, how, split };
        repair.check_task()?;
        repair.check_helpers().await?;
        repair.check_progress().await?;
        let before = repair.reissued_before().await?;
        let stuck = repair.task.state == TaskState::Running;
        if stuck {
            self.take_off(&repair, args).await?;
        }
        let id = &repair.task.id;
        let queued = match self.ask_planner(repair.request()).await {
            Ok(queued) => queued,
            Err(refused) => {
                if stuck {
                    Self::unhold_repair(ctx, id).await;
                }
                return Err(refused);
            }
        };
        if !split && matches!(queued, None | Some(Queued::Waiting { .. } | Queued::Joined)) {
            // The planner has the request: an error would have the overseer ask once more.
            if let Err(error) = ctx.store.set_meta(&reissues_key(id), &(before + 1).to_string()).await {
                tracing::warn!(task = %id, %error, "could not count a task's repair");
            }
        }
        let what = format!("the {} of {id}", if split { "split" } else { "repair" });
        let answer = told(queued, &what)?;
        did(ctx, &format!("asked for {what}"), how).await;
        Ok(answer)
    }

    /// Takes a stuck task off its agent and holds it for its repair.
    async fn take_off(&self, repair: &Repair<'_>, args: &Value) -> Result<(), HostResult> {
        let ctx = repair.ctx;
        if let Some(owner) = repair.task.owner.as_deref() {
            self.shared.control.release(owner, &repair.task.id).await;
        }
        // Re-read: a session that finished just now put the task in the gate.
        let task = Self::task(ctx, args).await?;
        if is_past(&task) || !ctx.store.set_task_repair_pending(&task.id, true).await.map_err(|e| failed(&e))? {
            return Err(HostResult::error(format!(
                "Error: {} became {} while it was being taken off its agent; it cannot be {} now.",
                task.id,
                task.state,
                repair.done()
            )));
        }
        ctx.emit(RunEvent::Task { id: task.id.clone() });
        Ok(())
    }

    /// Lets a task go on that was held for a repair nobody will do.
    async fn unhold_repair(ctx: &RunCtx, id: &str) {
        if let Err(e) = ctx.store.set_task_repair_pending(id, false).await {
            tracing::warn!(task = %id, error = %e, "could not clear a task's repair marker after a failed request");
        } else {
            ctx.emit(RunEvent::Task { id: id.to_owned() });
        }
    }
}

/// Whether the task is past the point where it could be repaired.
fn is_past(task: &TaskRow) -> bool {
    matches!(task.state, TaskState::Gate | TaskState::Merged | TaskState::Replaced)
}

/// A task the overseer wants split or repaired, and what it says of it.
struct Repair<'a> {
    ctx: &'a RunCtx,
    /// The task as it was when the overseer asked.
    task: TaskRow,
    how: &'a str,
    split: bool,
}

impl Repair<'_> {
    /// What would be done with the task, for a refusal.
    fn done(&self) -> &'static str {
        if self.split { "split" } else { "reissued" }
    }

    /// Refuses a task that cannot be repaired for what it is or where it stands.
    fn check_task(&self) -> Result<(), HostResult> {
        let (task, done) = (&self.task, self.done());
        if let Some(what) = written_aside(task) {
            return Err(HostResult::error(format!(
                "Error: {} writes {what}. It cannot be {done}: when it ends without that, the \
                 machine gives it to another agent by itself. If its agent goes nowhere, tell it so with \
                 `message_agent`, or retire the task.",
                task.id
            )));
        }
        if is_past(task) {
            return Err(HostResult::error(format!(
                "Error: {} is {}; a task in the merge gate, merged or replaced cannot be {done}.",
                task.id, task.state
            )));
        }
        if self.split && as_written::stays(self.ctx, task) {
            return Err(HostResult::error(format!(
                "Error: {} cannot be split: {}. That is a matter for a card on the owner's desk.",
                task.id,
                as_written::told(&[task.id.as_str()])
            )));
        }
        Ok(())
    }

    /// Refuses a task whose helper tasks are open.
    async fn check_helpers(&self) -> Result<(), HostResult> {
        let (ctx, task) = (self.ctx, &self.task);
        let children = ctx.store.children(ctx.run_id, &task.id).await.map_err(|e| failed(&e))?;
        let open: Vec<String> =
            children.iter().filter(|c| c.state.is_open()).map(|c| format!("{} ({})", c.id, c.state)).collect();
        if open.is_empty() {
            return Ok(());
        }
        Err(HostResult::error(format!(
            "Error: {} has open helper tasks ({}); wait for them to merge, or have the helper {} instead.",
            task.id,
            open.join(", "),
            self.done()
        )))
    }

    /// Refuses a task that its agent moves on.
    async fn check_progress(&self) -> Result<(), HostResult> {
        let (task, done) = (&self.task, self.done());
        if !owner_makes_progress(self.ctx, task).await.map_err(|e| failed(&e))? {
            return Ok(());
        }
        let owner = task.owner.as_deref().unwrap_or("its agent");
        Err(HostResult::error(format!(
            "Error: {owner} makes progress on {}, and that work would be lost if it were {done} now. Tell \
             {owner} what to change with `message_agent`.",
            task.id
        )))
    }

    /// How often the task was reissued already, not counted for a split; refused after [`MAX_REISSUES`].
    async fn reissued_before(&self) -> Result<u32, HostResult> {
        let id = &self.task.id;
        let repairs = if self.split { 0 } else { reissues(self.ctx, id).await.map_err(|e| failed(&e))? };
        if repairs >= MAX_REISSUES {
            return Err(HostResult::error(format!(
                "Error: {id} was reissued {repairs} times already; once more will not mend it. Retire it if it is not \
                 needed, split it, or ask the owner if it waits on one of the owner's matters."
            )));
        }
        Ok(repairs)
    }

    /// What the plan master is asked for.
    fn request(&self) -> PlanRequest {
        let Self { task, how, .. } = self;
        let (id, title) = (&task.id, quote(&task.title, MAX_TITLE_CHARS));
        let place = match task.state {
            TaskState::Paused => "is paused, and nobody works on it",
            _ => "is not paused and keeps its place",
        };
        if self.split {
            PlanRequest::split(
                id,
                format!(
                    "The overseer splits {id} {title} into smaller tasks: {how}\nIt {place} until your batch is \
                     accepted. Add the tasks that together do its work in one `add_tasks` call \
                     with \"replaces\": \"{id}\": it is then retired, and the tasks that waited on it wait on yours."
                ),
            )
        } else {
            PlanRequest::reissue(
                &[id.as_str()],
                format!(
                    "The overseer asks to repair or reissue {id} {title}: {how}\nThe task {place} until the repair is \
                     accepted. Use `amend_task` to fix its packet in place, or `add_tasks` with \
                     \"replaces\": \"{id}\" to replace it when its packet or scope needs splitting."
                ),
            )
        }
    }
}

/// Where the overseer's reissues of a task are counted.
fn reissues_key(task: &str) -> String {
    format!("overseer_reissues.{task}")
}

async fn reissues(ctx: &RunCtx, task: &str) -> Result<u32, StoreError> {
    Ok(ctx.store.meta(&reissues_key(task)).await?.and_then(|n| n.parse().ok()).unwrap_or(0))
}

/// The optional `cluster` argument: one of the run's clusters.
pub(super) fn cluster_arg(ctx: &RunCtx, args: &Value) -> Result<Option<String>, HostResult> {
    let Some(id) = args.get("cluster").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let clusters = &ctx.settings.clusters;
    if clusters.iter().any(|c| c.id == id) {
        return Ok(Some(id.to_owned()));
    }
    let ids: Vec<&str> = clusters.iter().map(|c| c.id.as_str()).collect();
    Err(HostResult::error(format!("Error: there is no such cluster; the clusters are {}.", ids.join(", "))))
}

#[cfg(test)]
#[path = "repair_tests.rs"]
mod tests;
