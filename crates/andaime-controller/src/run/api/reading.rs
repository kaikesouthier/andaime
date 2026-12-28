//! What a project's pages of the web came to: the record of the limit it reads under, and the owner's word
//! that a site may be asked again.

use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::{Auth, ProjectConfigure, ProjectRead};
use crate::panel::{ApiError, PanelState};
use crate::reading::{MAX_EVERY_SECS, Reader, Record};
use andaime_proto::Host;
use andaime_store::AuditOutcome;
use axum::Json;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

fn reader(st: &PanelState, project: &str) -> Result<Arc<Reader>, ApiError> {
    let reader = st.hub.services().and_then(|s| s.reading().of(project).map(Arc::clone));
    reader.ok_or(ApiError::NotFound("this project reads the web under no limit"))
}

/// The sites and what became of the requests for them, of all projects of the limit together.
pub(super) async fn read_record(
    State(st): State<PanelState>,
    auth: Auth<ProjectRead>,
) -> Result<Json<Record>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    Ok(Json(reader(&st, &project)?.record()))
}

/// Every request that went out, one a line.
pub(super) async fn read_requests(State(st): State<PanelState>, auth: Auth<ProjectRead>) -> Result<Response, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let requests = reader(&st, &project)?.requests().await.map_err(|e| {
        tracing::error!(%project, error = %e, "the requests that went out could not be read");
        ApiError::Internal
    })?;
    Ok(([(CONTENT_TYPE, "text/tab-separated-values; charset=utf-8")], requests).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReleaseBody {
    /// The site; left out: every site that is left alone.
    #[serde(default)]
    host: Option<String>,
    /// From now on at most one request to it in so many seconds. Left out: as before.
    #[serde(default)]
    every_secs: Option<u32>,
}

/// A site that refused may be asked again.
pub(super) async fn release_site(
    State(st): State<PanelState>,
    auth: Auth<ProjectConfigure>,
    Json(b): Json<ReleaseBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let reader = reader(&st, &project)?;
    let bad = |why: String| Err(ApiError::BadRequest(why));
    if b.every_secs.is_some_and(|secs| !(1..=MAX_EVERY_SECS).contains(&secs)) {
        return bad(format!("every_secs must be between 1 and {MAX_EVERY_SECS}"));
    }
    let host = match b.host.as_deref().map(Host::parse) {
        Some(None) => return bad("host must be the name of a site, such as docs.example.org".to_owned()),
        Some(Some(host)) => Some(host.to_string()),
        None => None,
    };
    let released = reader.release(host.as_deref(), b.every_secs).await;
    if let Some(host) = host.filter(|_| released.again.is_empty()) {
        return bad(if released.closed.is_empty() {
            format!("{host} was not asked for anything yet")
        } else {
            format!("{host} refused, and that is final here (`refusals_are_final`): it is not asked again")
        });
    }
    let actor = AuditActor::from_principal(&auth.principal);
    let detail = format!("sites={} every_secs={:?}", released.again.join(","), b.every_secs);
    record_audit(&st, &actor, "project.reading_release", Some(&project), &project, AuditOutcome::Ok, &detail).await;
    Ok(Json(json!({"ok": true, "released": released.again, "closed": released.closed})))
}
