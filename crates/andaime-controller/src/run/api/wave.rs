//! The first wave of a project over the API: how far it is, and the owner's wish to have one for a
//! project that was begun without.

use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::{Auth, ProjectConfigure, ProjectRead};
use crate::panel::{ApiError, PanelState};
use crate::run::prove::wave;
use andaime_store::AuditOutcome;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use serde::Deserialize;
use serde_json::{Value, json};

/// Every document of the wave and how it stands. It answers without a run too.
pub(super) async fn read_wave(State(st): State<PanelState>, auth: Auth<ProjectRead>) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let wave = wave::whole(&st.store, &project).await?.ok_or(ApiError::NotFound("this project has no first wave"))?;
    Ok(Json(json!(wave)))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WaveBody {
    /// Though the project is being built already, or has a plan.
    anyway: bool,
}

/// Begins the wave. The first documents are handed out at the prover's next look, within seconds.
pub(super) async fn begin_wave(
    State(st): State<PanelState>,
    auth: Auth<ProjectConfigure>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let body = if body.is_empty() {
        WaveBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|why| ApiError::BadRequest(format!("the body is not right: {why}")))?
    };
    let ctx = super::handlers::run_ctx(&st, &project)?;
    super::handlers::not_done(&ctx).await?;
    let wave = wave::start(&ctx, body.anyway).await?.map_err(ApiError::Conflict)?;
    let actor = AuditActor::from_principal(&auth.principal);
    let detail = format!("anyway={}", body.anyway);
    record_audit(&st, &actor, "project.wave", Some(&project), &project, AuditOutcome::Ok, &detail).await;
    Ok(Json(json!(wave)))
}
