//! The people who may sign in, and their sessions.

use super::PanelState;
use super::error::{ApiError, store_bad};
use super::views::user_json;
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::password::validate_password;
use crate::auth::policy::*;
use crate::auth::{Auth, password};
use andaime_store::{AuditOutcome, GlobalRole, NewUser, UserPatch};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) async fn list_users(
    State(st): State<PanelState>,
    _: Auth<SystemUsersRead>,
) -> Result<Json<Value>, ApiError> {
    let users = st.store.list_users().await?;
    Ok(Json(json!(users.iter().map(user_json).collect::<Vec<_>>())))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateUserBody {
    username: String,
    display_name: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    global_role: Option<GlobalRole>,
}

pub(super) async fn create_user(
    State(st): State<PanelState>,
    auth: Auth<SystemUsersManage>,
    Json(body): Json<CreateUserBody>,
) -> Result<Json<Value>, ApiError> {
    let role = body.global_role.unwrap_or(GlobalRole::Member);
    let hashed = match body.password.as_deref() {
        Some(pw) => {
            validate_password(&body.username, pw).map_err(ApiError::BadRequest)?;
            Some(password::hash_password(pw).await?)
        }
        None => None,
    };
    let id = ulid::Ulid::new().to_string().to_ascii_lowercase();
    let display_name = body.display_name.trim();
    if display_name.is_empty() {
        return Err(ApiError::BadRequest("a display name is required".into()));
    }
    let user = st
        .store
        .create_user(NewUser {
            id: &id,
            username: &body.username,
            display_name,
            email: body.email.as_deref(),
            global_role: role,
            metadata: "{}",
        })
        .await
        .map_err(store_bad)?;
    if let Some(hashed) = hashed
        && !st.store.set_password_hash(&user.id, &hashed.phc, hashed.algorithm, &hashed.params).await?
    {
        return Err(ApiError::Internal);
    }
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "user.create",
        None,
        &user.id,
        AuditOutcome::Ok,
        &format!("role={}", user.global_role),
    )
    .await;
    Ok(Json(json!({"ok": true, "user": user_json(&user)})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateUserBody {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    global_role: Option<GlobalRole>,
}

pub(super) async fn update_user(
    State(st): State<PanelState>,
    auth: Auth<SystemUsersManage>,
    Path(id): Path<String>,
    Json(body): Json<UpdateUserBody>,
) -> Result<Json<Value>, ApiError> {
    if id == auth.principal.user_id && body.global_role.is_some_and(|r| r != auth.principal.global_role) {
        return Err(ApiError::Forbidden("you cannot change your own global role"));
    }
    let display_name = body.display_name.as_deref().map(str::trim);
    if display_name.is_some_and(str::is_empty) {
        return Err(ApiError::BadRequest("a display name is required".into()));
    }
    let updated = st
        .store
        .update_user(
            &id,
            UserPatch {
                display_name,
                email: body.email.as_deref(),
                global_role: body.global_role,
                status: None,
                metadata: None,
            },
        )
        .await
        .map_err(store_bad)?
        .ok_or(ApiError::NotFound("no such user"))?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "user.update",
        None,
        &updated.id,
        AuditOutcome::Ok,
        &format!("role={}", updated.global_role),
    )
    .await;
    Ok(Json(json!({"ok": true, "user": user_json(&updated)})))
}

pub(super) async fn disable_user(
    State(st): State<PanelState>,
    auth: Auth<SystemUsersManage>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if id == auth.principal.user_id {
        return Err(ApiError::Forbidden("you cannot disable yourself"));
    }
    let disabled = st.store.disable_user(&id).await.map_err(store_bad)?;
    if !disabled {
        return Err(ApiError::NotFound("no such user"));
    }
    let revoked = st.store.revoke_user_sessions(&id).await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "user.disable",
        None,
        &id,
        AuditOutcome::Ok,
        &format!("sessions_revoked={revoked}"),
    )
    .await;
    Ok(Json(json!({"ok": true})))
}

pub(super) async fn enable_user(
    State(st): State<PanelState>,
    auth: Auth<SystemUsersManage>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !st.store.enable_user(&id).await.map_err(store_bad)? {
        return Err(ApiError::NotFound("no such user"));
    }
    record_audit(&st, &AuditActor::from_principal(&auth.principal), "user.enable", None, &id, AuditOutcome::Ok, "")
        .await;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResetPasswordBody {
    password: String,
}

pub(super) async fn reset_user_password(
    State(st): State<PanelState>,
    auth: Auth<SystemUsersManage>,
    Path(id): Path<String>,
    Json(body): Json<ResetPasswordBody>,
) -> Result<Json<Value>, ApiError> {
    let user = st.store.user_by_id(&id).await?.ok_or(ApiError::NotFound("no such user"))?;
    validate_password(&user.username, &body.password).map_err(ApiError::BadRequest)?;
    let hashed = password::hash_password(&body.password).await?;
    if !st.store.set_password_hash(&user.id, &hashed.phc, hashed.algorithm, &hashed.params).await? {
        return Err(ApiError::NotFound("no such user"));
    }
    let revoked = st.store.revoke_user_sessions(&user.id).await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "user.password_reset",
        None,
        &user.id,
        AuditOutcome::Ok,
        &format!("sessions_revoked={revoked}"),
    )
    .await;
    Ok(Json(json!({"ok": true})))
}

pub(super) async fn list_user_sessions(
    State(st): State<PanelState>,
    auth: Auth<SystemUsersRead>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let sessions = st.store.list_user_sessions(&id).await?;
    let rows: Vec<Value> = sessions
        .iter()
        .map(|s| {
            json!({
                "created_at": s.created_at,
                "expires_at": s.expires_at,
                "last_seen_at": s.last_seen_at,
                "method": s.method,
                "auth_level": s.auth_level,
                "label": s.label,
                "request_id": s.request_id,
                "user_agent": s.user_agent,
                "current": auth.principal.session_id_hash.as_deref() == Some(s.id_hash.as_str()),
            })
        })
        .collect();
    Ok(Json(json!({"sessions": rows})))
}

pub(super) async fn revoke_user_sessions(
    State(st): State<PanelState>,
    auth: Auth<SystemSessionsManage>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let revoked = st.store.revoke_user_sessions(&id).await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "session.revoke_all",
        None,
        &id,
        AuditOutcome::Ok,
        &format!("revoked={revoked}"),
    )
    .await;
    Ok(Json(json!({"ok": true, "revoked": revoked})))
}
