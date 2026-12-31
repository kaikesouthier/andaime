//! The run in work: paused, resumed, given another repository.

use super::PanelState;
use super::error::ApiError;
use super::projects::adopt_brief;
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::policy::*;
use crate::auth::{Auth, authorize};
use andaime_store::{AuditOutcome, Level, NewEvent, StoreError};
use axum::Json;
use axum::extract::State;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PauseBody {
    pub(super) paused: bool,
}

pub(super) async fn pause_run(
    State(st): State<PanelState>,
    auth: Auth<RunPause>,
    Json(b): Json<PauseBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    if !b.paused {
        authorize(&auth.principal, Permission::RunResume, Some(&project))?;
    }
    set_run_paused(&st, &project, b.paused).await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        if b.paused { "run.pause" } else { "run.resume" },
        Some(&project),
        &project,
        AuditOutcome::Ok,
        "",
    )
    .await;
    Ok(Json(json!({"ok": true, "paused": b.paused})))
}

/// Pauses or resumes the current run for the owner: the Overview's button and the desk's cards.
/// The pause flag is written under the run's landing lock so a landing and a pause never
/// interleave: either pause is recorded first (no landing follows) or an in-progress landing
/// finishes its books before pause returns.
pub(crate) async fn set_run_paused(st: &PanelState, project: &str, paused: bool) -> Result<(), StoreError> {
    let run = st.store.current_run(project).await?;
    let control = st.projects.gate_control(project);
    crate::run::gate::set_paused_locked(&st.store, control.as_ref(), run.id, paused).await?;
    let state = if paused { andaime_store::ProjectState::Paused } else { andaime_store::ProjectState::Active };
    let _ = st.store.update_project_state(project, state).await;
    st.projects.set_state(project, state);
    if let Some(ctx) = st.projects.run_ctx(project) {
        ctx.emit(crate::run::RunEvent::Run);
    }
    // Agents resumed while the run was paused stayed held/idle with their task; resuming the
    // run carries them on now. A paused run launches nothing.
    if !paused
        && let Some(s) = st.projects.supervisor(project)
        && let Err(e) = s.resume_waiting().await
    {
        tracing::warn!(error = %e, "could not carry on the agents that waited for the run to resume");
    }
    st.store
        .for_run(run.id)
        .add_event(NewEvent {
            level: Level::Info,
            kind: "run",
            subject: project.to_owned(),
            title: if paused { "Run paused by the owner" } else { "Run resumed by the owner" }.into(),
            detail: String::new(),
            link: "",
        })
        .await?;
    if paused && let Err(e) = crate::run::desk::close_cards_for_pause(&st.store, &run).await {
        tracing::warn!(error = %e, project, "could not close the desk cards of the paused run");
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GateParallelBody {
    enabled: bool,
}

/// The live parallel gate kill switch: `enabled = false` turns it off (serializes new work
/// without cancelling active attempts). Turning it back on needs `RunResume`, mirroring pause.
pub(super) async fn set_gate_parallel(
    State(st): State<PanelState>,
    auth: Auth<RunPause>,
    Json(b): Json<GateParallelBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    if b.enabled {
        authorize(&auth.principal, Permission::RunResume, Some(&project))?;
    }
    let run = st.store.current_run(&project).await?;
    st.store.set_gate_parallel_off(run.id, !b.enabled).await?;
    if let Some(ctx) = st.projects.run_ctx(&project) {
        ctx.emit(crate::run::RunEvent::Gate);
    }
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        if b.enabled { "run.gate_parallel_on" } else { "run.gate_parallel_off" },
        Some(&project),
        &project,
        AuditOutcome::Ok,
        &format!("enabled={}", b.enabled),
    )
    .await;
    Ok(Json(json!({"ok": true, "enabled": b.enabled})))
}

#[derive(Deserialize)]
pub(super) struct ImportBody {
    /// A git checkout on the controller's machine, readable by the controller.
    path: String,
}

/// The checkout an import names, if the controller can see one there.
pub(super) fn checkout_at(path: &str) -> Result<std::path::PathBuf, ApiError> {
    let path = std::path::PathBuf::from(path.trim());
    if !path.is_absolute() {
        return Err(ApiError::BadRequest("give the checkout's absolute path on the controller's machine".into()));
    }
    // As a service it has a /tmp of its own and no /home at all: the owner sees the folder there.
    if !path.exists() {
        return Err(ApiError::BadRequest(format!(
            "the controller sees no folder {}. As a service it sees nothing below /home, /root and /tmp: \
             clone the repository to a folder below /var/lib/andaime, as its user (andaime-controller), and give that path",
            path.display()
        )));
    }
    Ok(path)
}

/// Puts a checkout's current commit on the project's empty main: how a project's code gets in.
pub(super) async fn import_repo(
    State(st): State<PanelState>,
    auth: Auth<ProjectImport>,
    Json(b): Json<ImportBody>,
) -> Result<Json<Value>, ApiError> {
    let path = checkout_at(&b.path)?;
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let commit = st.repos.import(&project, &path).await.map_err(|e| ApiError::BadRequest(e.to_string()))?;
    adopt_brief(&st, &project).await?;
    let (title, detail) = (format!("Imported the code of {project}"), format!("main is {commit}"));
    crate::project::record_project_event(&st.store, &project, "repo", title, detail, "tasks").await;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "project.import",
        Some(&project),
        &project,
        AuditOutcome::Ok,
        &format!("commit={commit}"),
    )
    .await;
    Ok(Json(json!({"ok": true, "project": project, "commit": commit})))
}

pub(super) async fn events(State(st): State<PanelState>, _: Auth<SystemEventsRead>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!(st.store.recent_events(100).await?)))
}
