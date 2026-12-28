//! The owner's brief: what it says, a new text for it, and their yes to the list made from it.
//! These answer without a run too: a brief can be read and changed before the project starts.

use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::{Auth, ProjectConfigure, ProjectRead};
use crate::brief;
use crate::panel::{ApiError, PanelState};
use crate::project::{ProjectError, ProjectPatch};
use crate::run::RunEvent;
use crate::run::prove::look::{self, Say};
use andaime_store::AuditOutcome;
use axum::Json;
use axum::extract::State;
use serde::Deserialize;
use serde_json::{Value, json};

/// The brief as it is now, and what is being made of it.
pub(super) async fn read_brief(State(st): State<PanelState>, auth: Auth<ProjectRead>) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let brief = brief::of(&st.store, &project).await?.ok_or(ApiError::NotFound("this project has no brief"))?;
    let looking = match st.projects.run_ctx(&project) {
        Some(ctx) => look::shown(&st.store, &project, ctx.run_id).await?,
        None => None,
    };
    Ok(Json(json!({
        "text": brief.text,
        "version": brief.version,
        "outside": brief.outside,
        "show_first": brief.show_first,
        "looking": looking,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BriefBody {
    text: String,
    /// Whether it stays out of the repository. Left out: as before.
    #[serde(default)]
    outside: Option<bool>,
}

/// Puts a new text in the place of the brief. What rests on the lines that changed is looked at
/// again; the rest stays.
pub(super) async fn replace_brief(
    State(st): State<PanelState>,
    auth: Auth<ProjectConfigure>,
    Json(b): Json<BriefBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let old = brief::of(&st.store, &project).await?;
    let control = st.projects.gate_control(&project);
    let new = brief::replace((&st.store, &st.repos, control.as_ref()), &project, &b.text, b.outside)
        .await
        .map_err(ProjectError::from)?;
    // The goal was the beginning of the brief, unless somebody wrote one.
    let was = old.as_ref().map(|old| brief::goal(&old.text));
    let info = st.projects.info(&project).await?;
    let goal = info.and_then(|info| info.goal).unwrap_or_default();
    if goal.trim().is_empty() || was.is_some_and(|was| was.trim() == goal.trim()) {
        let patch = ProjectPatch { goal_of_brief: Some(brief::goal(&new.text)), ..ProjectPatch::default() };
        st.projects.update_project(&project, patch).await?;
    }
    let actor = AuditActor::from_principal(&auth.principal);
    let detail = format!("version={} bytes={}", new.version, new.text.len());
    record_audit(&st, &actor, "project.brief", Some(&project), &project, AuditOutcome::Ok, &detail).await;
    if let Some(ctx) = st.projects.run_ctx(&project) {
        ctx.emit(RunEvent::Run);
    }
    Ok(Json(json!({"ok": true, "version": new.version, "outside": new.outside})))
}

/// The owner says yes to the list, wherever its card is: all of it is worked on.
pub(super) async fn agree(State(st): State<PanelState>, auth: Auth<ProjectConfigure>) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let ctx = super::handlers::run_ctx(&st, &project)?;
    super::handlers::not_done(&ctx).await?;
    look::said(&ctx, &Say::Agree).await?;
    let actor = AuditActor::from_principal(&auth.principal);
    record_audit(&st, &actor, "project.brief_agree", Some(&project), &project, AuditOutcome::Ok, "").await;
    Ok(Json(json!({"ok": true})))
}
