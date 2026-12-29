//! Invitations: made, listed, taken back and accepted.

mod accept;

pub(super) use accept::accept_invitation;

use super::PanelState;
use super::error::{ApiError, store_bad};
use super::members::{check_member_escalation, ensure_project_exists};
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::policy::*;
use crate::auth::{Auth, Principal, PrincipalExtractor, authorize, check_csrf};
use andaime_store::{AuditOutcome, GlobalRole, InvitationRow, NewInvitation, ProjectRole};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

/// Invitations expire after this long by default.
const INVITATION_TTL_HOURS: f64 = 24.0 * 7.0;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InvitationBody {
    #[serde(default)]
    global_role: Option<GlobalRole>,
    #[serde(default)]
    project_role: Option<ProjectRole>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    target_username: Option<String>,
    #[serde(default)]
    ttl_hours: Option<f64>,
}

fn invitation_ttl(hours: Option<f64>) -> Result<Duration, ApiError> {
    let hours = hours.unwrap_or(INVITATION_TTL_HOURS);
    if !(0.05..=24.0 * 365.0).contains(&hours) {
        return Err(ApiError::BadRequest("ttl_hours must be between 0.05 and 8760".into()));
    }
    Ok(Duration::from_secs_f64(hours * 3600.0))
}

async fn create_invitation_row(
    st: &PanelState,
    actor: &Principal,
    project_id: Option<&str>,
    global_role: Option<GlobalRole>,
    project_role: Option<ProjectRole>,
    body: &InvitationBody,
) -> Result<(InvitationRow, String), ApiError> {
    let ttl = invitation_ttl(body.ttl_hours)?;
    let id = ulid::Ulid::new().to_string().to_ascii_lowercase();
    let secret = hex::encode(andaime_pki::random_bytes::<32>().map_err(|_| ApiError::Internal)?);
    let token_hash = andaime_store::hash_secret(&secret);
    let row = st
        .store
        .create_invitation(NewInvitation {
            id: &id,
            token_hash: &token_hash,
            project_id,
            global_role,
            project_role,
            email: body.email.as_deref(),
            target_username: body.target_username.as_deref(),
            invited_by: &actor.user_id,
            ttl,
        })
        .await
        .map_err(store_bad)?;
    record_audit(
        st,
        &AuditActor::from_principal(actor),
        "invitation.create",
        project_id,
        &row.id,
        AuditOutcome::Ok,
        &format!(
            "global_role={} project_role={}",
            row.global_role.map_or("-", GlobalRole::as_str),
            row.project_role.map_or("-", ProjectRole::as_str)
        ),
    )
    .await;
    Ok((row, secret))
}

pub(super) async fn list_user_invitations(
    State(st): State<PanelState>,
    _: Auth<SystemInvitationsManage>,
) -> Result<Json<Value>, ApiError> {
    let rows: Vec<InvitationRow> =
        st.store.list_invitations(None).await?.into_iter().filter(|i| i.project_id.is_none()).collect();
    Ok(Json(json!(rows)))
}

pub(super) async fn create_user_invitation(
    State(st): State<PanelState>,
    auth: Auth<SystemInvitationsManage>,
    Json(body): Json<InvitationBody>,
) -> Result<Json<Value>, ApiError> {
    if body.project_role.is_some() {
        return Err(ApiError::BadRequest("a user invitation cannot carry a project role".into()));
    }
    let role = body.global_role.unwrap_or(GlobalRole::Member);
    let (row, token) = create_invitation_row(&st, &auth.principal, None, Some(role), None, &body).await?;
    Ok(Json(json!({"invitation": row, "token": token})))
}

pub(super) async fn revoke_invitation(
    State(st): State<PanelState>,
    PrincipalExtractor(principal): PrincipalExtractor,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    check_csrf(&principal, &Method::DELETE, &headers)?;
    let Some(invitation) = st.store.invitation(&id).await? else {
        return Err(ApiError::NotFound("no such invitation"));
    };
    if let Some(project) = &invitation.project_id {
        authorize(&principal, Permission::ProjectMembersInvite, Some(project))?;
    } else {
        authorize(&principal, Permission::SystemInvitationsManage, None)?;
    }
    if !st.store.revoke_invitation(&id).await? {
        return Err(ApiError::NotFound("no such invitation"));
    }
    record_audit(
        &st,
        &AuditActor::from_principal(&principal),
        "invitation.revoke",
        invitation.project_id.as_deref(),
        &id,
        AuditOutcome::Ok,
        "",
    )
    .await;
    Ok(Json(json!({"ok": true})))
}

pub(super) async fn project_invitations(
    State(st): State<PanelState>,
    auth: Auth<ProjectMembersRead>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    let rows = st.store.list_invitations(Some(project)).await?;
    Ok(Json(json!(rows)))
}

pub(super) async fn create_project_invitation(
    State(st): State<PanelState>,
    auth: Auth<ProjectMembersInvite>,
    Json(body): Json<InvitationBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    ensure_project_exists(&st, project).await?;
    if body.global_role.is_some() {
        return Err(ApiError::BadRequest("a project invitation cannot carry a global role".into()));
    }
    let Some(role) = body.project_role else {
        return Err(ApiError::BadRequest("a project role is required".into()));
    };
    check_member_escalation(&auth.principal, None, Some(role))?;
    let (row, token) = create_invitation_row(&st, &auth.principal, Some(project), None, Some(role), &body).await?;
    Ok(Json(json!({"invitation": row, "token": token})))
}
