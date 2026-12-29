//! Who works on a project, and in what role.

use super::PanelState;
use super::error::{ApiError, store_bad};
use super::views::project_members_data;
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::policy::*;
use crate::auth::{Auth, Principal};
use andaime_store::{AuditOutcome, GlobalRole, ProjectRole};
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) async fn project_members(
    State(st): State<PanelState>,
    auth: Auth<ProjectMembersRead>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    Ok(Json(project_members_data(&st, project).await?))
}

pub(super) async fn ensure_project_exists(st: &PanelState, project: &str) -> Result<(), ApiError> {
    if !st.projects.contains(project) && st.store.project(project).await?.is_none() {
        return Err(ApiError::NotFound("no such project"));
    }
    Ok(())
}

pub(super) fn check_member_escalation(
    principal: &Principal,
    existing: Option<ProjectRole>,
    new_role: Option<ProjectRole>,
) -> Result<(), ApiError> {
    if principal.global_role == GlobalRole::Admin {
        return Ok(());
    }
    if existing == Some(ProjectRole::Owner) {
        return Err(ApiError::Forbidden("only an admin can change an owner's membership"));
    }
    if new_role == Some(ProjectRole::Owner) {
        return Err(ApiError::Forbidden("only an admin can grant the owner role"));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AddMemberBody {
    user_id: String,
    role: ProjectRole,
}

pub(super) async fn add_project_member(
    State(st): State<PanelState>,
    auth: Auth<ProjectMembersManage>,
    Json(body): Json<AddMemberBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?.to_owned();
    ensure_project_exists(&st, &project).await?;
    if body.user_id == auth.principal.user_id {
        return Err(ApiError::Forbidden("you cannot change your own role"));
    }
    if st.store.user_by_id(&body.user_id).await?.is_none() {
        return Err(ApiError::NotFound("no such user"));
    }
    let existing = st.store.project_role(&project, &body.user_id).await?;
    check_member_escalation(&auth.principal, existing, Some(body.role))?;
    let row =
        st.store.set_member(&project, &body.user_id, body.role, &auth.principal.user_id).await.map_err(store_bad)?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "project.member.set",
        Some(&project),
        &body.user_id,
        AuditOutcome::Ok,
        &format!("role={}", body.role),
    )
    .await;
    Ok(Json(json!({"ok": true, "member": row})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateMemberBody {
    role: ProjectRole,
}

pub(super) async fn update_project_member(
    State(st): State<PanelState>,
    auth: Auth<ProjectMembersManage>,
    Path((project, user)): Path<(String, String)>,
    Json(body): Json<UpdateMemberBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().filter(|p| p == &project).ok_or(ApiError::NotFound("no such project"))?;
    ensure_project_exists(&st, &project).await?;
    if user == auth.principal.user_id {
        return Err(ApiError::Forbidden("you cannot change your own role"));
    }
    let Some(existing) = st.store.project_role(&project, &user).await? else {
        return Err(ApiError::NotFound("no such member"));
    };
    check_member_escalation(&auth.principal, Some(existing), Some(body.role))?;
    if existing == ProjectRole::Owner && body.role != ProjectRole::Owner {
        let owners =
            st.store.project_members(&project).await?.into_iter().filter(|m| m.role == ProjectRole::Owner).count();
        if owners <= 1 {
            return Err(ApiError::Forbidden("the last project owner cannot be demoted"));
        }
    }
    if !st.store.update_member_role(&project, &user, body.role).await? {
        return Err(ApiError::NotFound("no such member"));
    }
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "project.member.update",
        Some(&project),
        &user,
        AuditOutcome::Ok,
        &format!("role={}", body.role),
    )
    .await;
    Ok(Json(json!({"ok": true})))
}

pub(super) async fn remove_project_member(
    State(st): State<PanelState>,
    auth: Auth<ProjectMembersManage>,
    Path((project, user)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().filter(|p| p == &project).ok_or(ApiError::NotFound("no such project"))?;
    ensure_project_exists(&st, &project).await?;
    let Some(existing) = st.store.project_role(&project, &user).await? else {
        return Err(ApiError::NotFound("no such member"));
    };
    check_member_escalation(&auth.principal, Some(existing), None)?;
    if existing == ProjectRole::Owner {
        let owners =
            st.store.project_members(&project).await?.into_iter().filter(|m| m.role == ProjectRole::Owner).count();
        if owners <= 1 {
            return Err(ApiError::Forbidden("the last project owner cannot be removed"));
        }
    }
    if !st.store.remove_member(&project, &user).await? {
        return Err(ApiError::NotFound("no such member"));
    }
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "project.member.remove",
        Some(&project),
        &user,
        AuditOutcome::Ok,
        "",
    )
    .await;
    Ok(Json(json!({"ok": true})))
}
