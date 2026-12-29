//! Who did what, for those who may read it.

use super::PanelState;
use super::error::ApiError;
use crate::auth::Auth;
use crate::auth::policy::*;
use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize, Default)]
pub(super) struct AuditQuery {
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    before: Option<i64>,
    #[serde(default)]
    limit: u32,
}

pub(super) async fn global_audit(
    State(st): State<PanelState>,
    _: Auth<SystemAuditRead>,
    Query(q): Query<AuditQuery>,
) -> Result<Json<Value>, ApiError> {
    let rows = st
        .store
        .audit_filtered(andaime_store::AuditFilter {
            project_id: q.project.as_deref(),
            actor_user_id: q.actor.as_deref(),
            action: q.action.as_deref(),
            before_id: q.before,
            limit: q.limit,
        })
        .await?;
    Ok(Json(json!(rows)))
}

pub(super) async fn project_audit(
    State(st): State<PanelState>,
    auth: Auth<ProjectAuditRead>,
    Query(q): Query<AuditQuery>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    let rows = st
        .store
        .audit_filtered(andaime_store::AuditFilter {
            project_id: Some(project),
            actor_user_id: q.actor.as_deref(),
            action: q.action.as_deref(),
            before_id: q.before,
            limit: q.limit,
        })
        .await?;
    Ok(Json(json!(rows)))
}
