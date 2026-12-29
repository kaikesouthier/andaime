//! The owner's edits of a task's lease: fewer files, or some of them given back.

use super::{not_done, ok, path_id, record, run_ctx, run_task};
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::{Auth, TaskLease};
use crate::panel::{ApiError, PanelState};
use crate::run::lease_tools::record_lease_change;
use crate::run::supervisor::Supervisor;
use andaime_store::{AuditOutcome, LeasePatch, LeaseProblem, LeaseRelease};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

/// Maps a refused lease edit to the API status: stale revision or wrong state is a conflict,
/// an absent task is 404, everything else is a bad request.
fn lease_problem(problem: &LeaseProblem) -> ApiError {
    match problem {
        LeaseProblem::StaleRev { .. } | LeaseProblem::State { .. } => ApiError::Conflict(problem.to_string()),
        LeaseProblem::NotFound(_) => ApiError::NotFound("no such task"),
        _ => ApiError::BadRequest(problem.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::run::api) struct NarrowLeaseBody {
    lease_rev: u64,
    #[serde(default)]
    files: Option<Vec<String>>,
    #[serde(default)]
    exclusive: Option<Vec<String>>,
    #[serde(default)]
    reads: Option<Vec<String>>,
    #[serde(default)]
    reason: String,
}

/// Narrows a task's lease monotonically through the owner's API.
pub(in crate::run::api) async fn narrow_lease(
    State(st): State<PanelState>,
    auth: Auth<TaskLease>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<NarrowLeaseBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such task")?;
    let ctx = run_ctx(&st, &project)?;
    not_done(&ctx).await?;
    let task = run_task(&ctx, &id).await?;
    // Serialize with the dispatcher like a reassign.
    let supervisor = st.projects.supervisor(&ctx.settings.project);
    let gate = supervisor.as_ref().map(Supervisor::lease_gate);
    let _holding = match &gate {
        Some(gate) => Some(gate.lock().await),
        None => None,
    };
    let patch = LeasePatch { files: b.files, exclusive: b.exclusive, reads: b.reads };
    let change = ctx
        .store
        .narrow_lease(ctx.run_id, &task.id, b.lease_rev, &patch, ctx.settings.lease_policy)
        .await?
        .map_err(|e| lease_problem(&e))?;
    let reason = crate::run::lease_tools::bounded_reason(&b.reason);
    let actor = auth.principal.username.clone();
    record_lease_change(&ctx, &task.id, b.lease_rev, &change, "narrowed", &actor, &reason).await?;
    record(&ctx, &task.id, format!("The owner narrowed {}'s lease", task.id), reason, "tasks").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "task.lease.narrow",
        Some(ctx.settings.project.as_str()),
        &task.id,
        AuditOutcome::Ok,
        &format!("lease_rev {} -> {}", b.lease_rev, change.lease_rev),
    )
    .await;
    Ok(ok())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::run::api) struct ReleaseLeaseBody {
    lease_rev: u64,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    exclusive: Vec<String>,
    #[serde(default)]
    reads: Vec<String>,
    #[serde(default)]
    reason: String,
}

/// Releases scopes from a task's lease through the owner's API.
pub(in crate::run::api) async fn release_lease(
    State(st): State<PanelState>,
    auth: Auth<TaskLease>,
    Path(params): Path<HashMap<String, String>>,
    Json(b): Json<ReleaseLeaseBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let id = path_id(&params, "no such task")?;
    let ctx = run_ctx(&st, &project)?;
    not_done(&ctx).await?;
    let task = run_task(&ctx, &id).await?;
    let supervisor = st.projects.supervisor(&ctx.settings.project);
    let gate = supervisor.as_ref().map(Supervisor::lease_gate);
    let _holding = match &gate {
        Some(gate) => Some(gate.lock().await),
        None => None,
    };
    let release = LeaseRelease { files: b.files, exclusive: b.exclusive, reads: b.reads };
    let change = ctx
        .store
        .release_lease(ctx.run_id, &task.id, b.lease_rev, &release, ctx.settings.lease_policy)
        .await?
        .map_err(|e| lease_problem(&e))?;
    let reason = crate::run::lease_tools::bounded_reason(&b.reason);
    let actor = auth.principal.username.clone();
    record_lease_change(&ctx, &task.id, b.lease_rev, &change, "released", &actor, &reason).await?;
    record(&ctx, &task.id, format!("The owner released {}'s lease scopes", task.id), reason, "tasks").await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "task.lease.release",
        Some(ctx.settings.project.as_str()),
        &task.id,
        AuditOutcome::Ok,
        &format!("lease_rev {} -> {}", b.lease_rev, change.lease_rev),
    )
    .await;
    Ok(ok())
}
