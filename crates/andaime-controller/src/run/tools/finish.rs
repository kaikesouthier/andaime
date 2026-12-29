//! `finish`: the work is committed, looked at, and given to the gate.

mod commit;
mod documents;
mod ending;
mod gate;
mod rules;
mod told;

use super::closing::{End, moved_on};
use super::{keep_status, status_of, status_schema};
use crate::run::host::WorkerLink;
use crate::run::{Caller, ControllerTool, RunCtx};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_store::{Level, NewEvent, StoreError, TaskRow, TaskState};
use async_trait::async_trait;
use ending::Ending;
use serde_json::{Value, json};
use std::sync::Arc;

/// The fields of `finish`: the status block, and how the task ends when not with its work.
fn finish_schema() -> Value {
    let mut schema = status_schema();
    if let Some(fields) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        fields.insert(
            "outcome".into(),
            json!({
                "type": "string",
                "enum": ["done", "already_satisfied", "blocked"],
                "description": "Leave it out when you did the work. `already_satisfied`: main does already what the \
                                task asks and you changed nothing. `blocked`: it cannot be done as it is written"
            }),
        );
        fields.insert(
            "reason".into(),
            json!({
                "type": "string",
                "description": "For those two: what you found, with the files or commands that show it"
            }),
        );
    }
    schema
}

/// `finish`: ends the task. A build task's work is committed and pushed on `task/<id>` and
/// enters the merge gate; a research task is done with its notes, and the documents it wrote go
/// to main (see [`landing`]). A task main satisfies already, or that cannot be done, ends as
/// [`closing`] says.
pub struct FinishTool {
    pub(super) link: Arc<dyn WorkerLink>,
}

impl FinishTool {
    #[must_use]
    pub fn new(link: Arc<dyn WorkerLink>) -> Self {
        Self { link }
    }
}

/// The answer that ends the session.
pub(super) fn finished(content: impl Into<String>) -> HostResult {
    HostResult::ending(content)
}

#[async_trait]
impl ControllerTool for FinishTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "finish".into(),
            description: "End your task, only once its done-test passes in your workspace: your work is then \
                          committed and sent to be merged. When there is nothing to do or it cannot be done, say so \
                          in `outcome`."
                .into(),
            parameters: finish_schema(),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> HostResult {
        match self.finish(ctx, caller, exec_id, args).await {
            Ok(answer) => answer,
            Err(FinishError::NotYours(task)) => {
                tracing::info!(agent = %caller.agent, %task, "finish ended the session of a task that moved on");
                moved_on(ctx, &task).await
            }
            Err(e) => {
                tracing::warn!(agent = %caller.agent, error = %e, "finish failed");
                HostResult::error(format!("Error: the task could not be finished: {e}. Try `finish` again."))
            }
        }
    }
}

/// What stops `finish` that the model cannot fix.
#[derive(Debug, thiserror::Error)]
pub(super) enum FinishError {
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The task was taken off the agent: calling again cannot help.
    #[error("task {0} is not running under you")]
    NotYours(String),
    #[error("{0}")]
    State(String),
}

fn not_yours(task: &str) -> FinishError {
    FinishError::NotYours(task.to_owned())
}

/// How a call of `finish` is over before its last step.
enum Over {
    /// With this answer.
    Told(HostResult),
    Failed(FinishError),
}

impl From<FinishError> for Over {
    fn from(error: FinishError) -> Self {
        Self::Failed(error)
    }
}

impl From<StoreError> for Over {
    fn from(error: StoreError) -> Self {
        Self::Failed(error.into())
    }
}

/// The task stays the agent's own, which hears why.
fn refused(why: impl Into<String>) -> Over {
    Over::Told(HostResult::error(why))
}

/// Goes on when there is nothing to `tell`.
fn unless(tell: Option<HostResult>) -> Result<(), Over> {
    tell.map_or(Ok(()), |answer| Err(Over::Told(answer)))
}

/// The open helper children as `T-005 (running), T-006 (gate)`.
pub(super) fn open_children_list(open: &[(String, TaskState)]) -> String {
    open.iter().map(|(id, state)| format!("{id} ({state})")).collect::<Vec<_>>().join(", ")
}

/// What `finish` answers while helper children are open: an error the session continues after.
pub(super) fn finish_barrier_error(task_id: &str, list: &str) -> HostResult {
    HostResult::error(format!(
        "Error: you cannot finish {task_id} while its helper tasks are open: {list}. Keep working on your own \
         task; `finish` works once every helper has merged, and the machine tells you when one finishes."
    ))
}

pub(super) async fn record_barrier_refusal(ctx: &RunCtx, task_id: &str, list: &str) {
    let event = NewEvent {
        level: Level::Info,
        kind: "task",
        subject: task_id.to_owned(),
        title: format!("{task_id} finish refused: helper tasks are open"),
        detail: list.to_owned(),
        link: "tasks",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(task = %task_id, error = %e, "could not record a finish barrier refusal");
    }
}

impl FinishTool {
    async fn finish(
        &self,
        ctx: &RunCtx,
        caller: &Caller,
        exec_id: &str,
        args: &Value,
    ) -> Result<HostResult, FinishError> {
        match self.begin(ctx, caller, exec_id, args).await {
            Ok((ending, end)) => Box::pin(ending.answer(end)).await,
            Err(Over::Told(answer)) => Ok(answer),
            Err(Over::Failed(error)) => Err(error),
        }
    }

    /// What the call asks for, once it is clear that the task is the caller's to end.
    async fn begin<'a>(
        &'a self,
        ctx: &'a RunCtx,
        caller: &'a Caller,
        exec_id: &'a str,
        args: &Value,
    ) -> Result<(Ending<'a>, End), Over> {
        let task = own_task(ctx, caller).await?;
        no_open_helpers(ctx, &task).await?;
        let end = End::of(args).map_err(|problem| refused(format!("Error: {problem}.")))?;
        let status = status_of(args);
        keep_status(ctx, caller, &status).await?;
        Ok((Ending::new(self, ctx, (caller, exec_id), task, status), end))
    }
}

/// The task that `caller` runs and can end.
async fn own_task(ctx: &RunCtx, caller: &Caller) -> Result<TaskRow, Over> {
    let Some(task_id) = caller.task.as_deref() else {
        return Err(FinishError::State("you have no task".into()).into());
    };
    let Some(task) = ctx.store.task(task_id).await? else { return Err(not_yours(task_id).into()) };
    // A repeat after a restart: the first call got this far already.
    if matches!(task.state, TaskState::Gate | TaskState::Merged) && task.owner.as_deref() == Some(&caller.agent) {
        return Err(Over::Told(finished("Finished: the task is already in the merge gate.")));
    }
    if runs_under(&task, caller) { Ok(task) } else { Err(not_yours(task_id).into()) }
}

fn runs_under(task: &TaskRow, caller: &Caller) -> bool {
    task.owner.as_deref() == Some(&caller.agent) && task.state == TaskState::Running
}

/// The parent finish barrier, before any status write or commit exec: no finish while a
/// helper child is open. The store re-checks in the finish transaction.
async fn no_open_helpers(ctx: &RunCtx, task: &TaskRow) -> Result<(), Over> {
    let children = ctx.store.children(ctx.run_id, &task.id).await?;
    let open: Vec<_> = children.into_iter().filter(|c| c.state.is_open()).map(|c| (c.id, c.state)).collect();
    if open.is_empty() {
        return Ok(());
    }
    let list = open_children_list(&open);
    record_barrier_refusal(ctx, &task.id, &list).await;
    Err(Over::Told(finish_barrier_error(&task.id, &list)))
}

#[cfg(test)]
#[path = "finish_tests.rs"]
mod tests;
