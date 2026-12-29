//! The change handlers: the owner's actions on agents, clusters, decisions and tasks, and what they share.

mod agents;
mod decide;
mod lease;
mod retire;
mod tasks;

pub(crate) use self::agents::{CLUSTER_PAUSED, held_by_owner, owner_hold_reason};
pub(super) use self::agents::{
    message_agent, new_agent, pause_agent, pause_cluster, restart_agent, resume_agent, stop_agent,
};
pub(super) use self::decide::decide;
pub(super) use self::lease::{narrow_lease, release_lease};
pub(super) use self::retire::retire;
pub(super) use self::tasks::{add_task, reassign, set_priority, split};
use super::super::done::RUN_DONE;
use super::super::overseer::OWNER;
use super::super::{RunCtx, RunEvent};
use crate::panel::{ApiError, PanelState};
use andaime_store::{Level, NewEvent, TaskState};
use axum::Json;
use serde_json::{Value, json};
use std::collections::HashMap;

pub(super) fn path_id(params: &HashMap<String, String>, what: &'static str) -> Result<String, ApiError> {
    params.get("id").cloned().ok_or(ApiError::NotFound(what))
}

pub(super) fn run_ctx(st: &PanelState, project: &str) -> Result<RunCtx, ApiError> {
    st.projects.run_ctx(project).ok_or_else(|| ApiError::BadRequest("no run is configured".into()))
}

/// Refuses what would start work in a done run (409): new tasks or agents, resuming,
/// restarting or messaging an agent, resuming a cluster, handing a task on or splitting it.
/// Pausing and stopping still work.
pub(super) async fn not_done(ctx: &RunCtx) -> Result<(), ApiError> {
    match ctx.store.run_by_id(ctx.run_id).await? {
        Some(run) if run.is_done() => Err(ApiError::Conflict(RUN_DONE.into())),
        _ => Ok(()),
    }
}

fn ok() -> Json<Value> {
    Json(json!({"ok": true}))
}

/// Records what the owner changed.
async fn record(
    ctx: &RunCtx,
    subject: &str,
    title: String,
    detail: String,
    link: &'static str,
) -> Result<(), ApiError> {
    let kind = if link == "agents" { "agent" } else { "task" };
    ctx.store
        .add_event(NewEvent { level: Level::Info, kind, subject: subject.to_owned(), title, detail, link })
        .await?;
    Ok(())
}

/// The owner's words to the overseer: it reads them as an escalation at its next review.
fn tell_overseer(ctx: &RunCtx, message: String) {
    ctx.emit(RunEvent::Escalation { agent: OWNER.into(), reason: message });
}

/// The run's task, for an owner's action; a replaced task left the graph, as on the Tasks page.
async fn run_task(ctx: &RunCtx, id: &str) -> Result<andaime_store::TaskRow, ApiError> {
    let task = ctx.store.task(id).await?.filter(|t| t.run_id == ctx.run_id && t.state != TaskState::Replaced);
    task.ok_or(ApiError::NotFound("no such task"))
}
