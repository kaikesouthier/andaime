//! The read handlers: the JSON endpoints for the Agents and Tasks pages, the shared notes and
//! `andaime status`.

use super::NOTES;
use super::demo::{DEMO_AGENTS, DEMO_TASKS, demo_detail, demo_page};
use super::views::{
    AgentsPage, TaskPage, TasksPage, agent_detail, agents_page, status_now, task_detail, tasks_page_at,
};
use crate::auth::{AgentRead, Auth, NoteRead, RunRead, TaskRead};
use crate::panel::{ApiError, DemoQuery, PanelState};
use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

/// The Agents page as JSON, demo or real.
pub(crate) async fn agents_data(st: &PanelState, project: &str, demo: bool) -> Result<Value, ApiError> {
    if demo {
        return Ok(demo_page(DEMO_AGENTS, &AgentsPage::default()).0);
    }
    Ok(json!(agents_page(st, project).await?))
}

/// One agent's detail as JSON, demo or real.
pub(crate) async fn agent_data(st: &PanelState, project: &str, demo: bool, id: &str) -> Result<Value, ApiError> {
    if demo {
        return Ok(demo_detail(DEMO_AGENTS, id, "no such agent")?.0);
    }
    Ok(json!(agent_detail(st, project, id).await?.ok_or(ApiError::NotFound("no such agent"))?))
}

/// The Tasks page as JSON, demo or real.
pub(crate) async fn tasks_data(
    st: &PanelState,
    project: &str,
    demo: bool,
    offset: usize,
    limit: Option<usize>,
) -> Result<Value, ApiError> {
    if demo {
        return Ok(demo_page(DEMO_TASKS, &TasksPage::default()).0);
    }
    let page = TaskPage { offset, limit };
    Ok(json!(tasks_page_at(st, project, page).await?))
}

/// One task's detail as JSON, demo or real.
pub(crate) async fn task_data(st: &PanelState, project: &str, demo: bool, id: &str) -> Result<Value, ApiError> {
    if demo {
        return Ok(demo_detail(DEMO_TASKS, id, "no such task")?.0);
    }
    Ok(json!(task_detail(st, project, id).await?.ok_or(ApiError::NotFound("no such task"))?))
}

/// The shared notes matching `q`, as JSON.
pub(crate) async fn notes_data(st: &PanelState, project: &str, q: &str) -> Result<Value, ApiError> {
    let Some(ctx) = st.projects.run_ctx(project) else { return Ok(json!({"notes": []})) };
    Ok(json!({"notes": ctx.store.notes_matching(ctx.run_id, q, NOTES).await?}))
}

/// What `andaime status` prints, as JSON.
pub(crate) async fn status_data(st: &PanelState, project: &str) -> Result<Value, ApiError> {
    Ok(json!(status_now(st, project).await?))
}

pub(super) async fn agents(
    State(st): State<PanelState>,
    auth: Auth<AgentRead>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    Ok(Json(agents_data(&st, project, q.demo.is_some()).await?))
}

pub(super) async fn agent(
    State(st): State<PanelState>,
    auth: Auth<AgentRead>,
    Path(params): Path<HashMap<String, String>>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    let id = params.get("id").cloned().ok_or(ApiError::NotFound("no such agent"))?;
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    Ok(Json(agent_data(&st, project, q.demo.is_some(), &id).await?))
}

#[derive(Deserialize)]
pub(super) struct TasksQuery {
    demo: Option<String>,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}

pub(super) async fn tasks(
    State(st): State<PanelState>,
    auth: Auth<TaskRead>,
    Query(q): Query<TasksQuery>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    Ok(Json(tasks_data(&st, project, q.demo.is_some(), q.offset, q.limit).await?))
}

pub(super) async fn task(
    State(st): State<PanelState>,
    auth: Auth<TaskRead>,
    Path(params): Path<HashMap<String, String>>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    let id = params.get("id").cloned().ok_or(ApiError::NotFound("no such task"))?;
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    Ok(Json(task_data(&st, project, q.demo.is_some(), &id).await?))
}

#[derive(Deserialize)]
pub(super) struct NotesQuery {
    #[serde(default)]
    q: String,
}

pub(super) async fn notes(
    State(st): State<PanelState>,
    auth: Auth<NoteRead>,
    Query(q): Query<NotesQuery>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    Ok(Json(notes_data(&st, project, &q.q).await?))
}

pub(super) async fn status(State(st): State<PanelState>, auth: Auth<RunRead>) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    Ok(Json(status_data(&st, project).await?))
}
