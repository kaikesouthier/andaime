//! A project's own numbers and what it found, for its page. They answer without a run too: they are
//! files on the project's main.

use super::demo::demo_page;
use crate::auth::{Auth, ProjectRead};
use crate::git::GitError;
use crate::panel::{ApiError, DemoQuery, PanelState};
use crate::run::results::{Ask, FINDINGS, sample};
use axum::Json;
use axum::extract::{Query, State};
use serde_json::{Value, json};

const DEMO_PROGRESS: &str = include_str!("../../../../../panel/demo/progress.json");
const DEMO_FINDINGS: &str = include_str!("../../../../../panel/demo/findings.jsonl");

/// The project's numbers, and how they went from landing to landing.
pub(super) async fn progress(
    State(st): State<PanelState>,
    auth: Auth<ProjectRead>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    if q.demo.is_some() {
        return Ok(demo_page(DEMO_PROGRESS, &Value::Null));
    }
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    let progress = st.overview.results.progress(&st.repos, project).await.map_err(|e| unread(project, &e))?;
    let progress = progress.ok_or(ApiError::NotFound("this project has no docs/progress.json on main"))?;
    Ok(Json(json!(*progress)))
}

/// The project's findings, a page at a time.
pub(super) async fn findings(
    State(st): State<PanelState>,
    auth: Auth<ProjectRead>,
    Query(ask): Query<Ask>,
) -> Result<Json<Value>, ApiError> {
    if ask.demo.is_some() {
        return Ok(Json(json!(sample(&format!("{FINDINGS}/checks.jsonl"), DEMO_FINDINGS, &ask))));
    }
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    let page = st.overview.results.findings(&st.repos, project, ask).await.map_err(|e| unread(project, &e))?;
    Ok(Json(json!(page.ok_or(ApiError::NotFound("this project has no findings in docs/findings on main"))?)))
}

fn unread(project: &str, e: &GitError) -> ApiError {
    tracing::error!(%project, error = %e, "could not read what the project shows of its work");
    ApiError::Internal
}
