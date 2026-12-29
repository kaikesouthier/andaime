//! What a person sees of the projects and of themself.

use super::PanelState;
use super::error::ApiError;
use crate::auth::Principal;
use andaime_store::GlobalRole;
use serde_json::{Value, json};

/// The project legacy routes act on: the registry's default (the legacy inline project unless
/// `controller.default_project` names another). Explicit `/api/projects/{project}/...` routes and
/// `?project=`/`X-Andaime-Project` name their own project.
pub(crate) fn default_project(st: &PanelState) -> String {
    st.projects
        .default_project()
        .or_else(|| {
            let legacy = st.overview.config().project.name.clone();
            st.projects.contains(&legacy).then_some(legacy)
        })
        .unwrap_or_else(|| st.overview.config().project.name.clone())
}

/// The projects `principal` may see: global admins/auditors see all, members only their
/// memberships.
pub(crate) fn project_visible(principal: &Principal, project: &str) -> bool {
    match principal.global_role {
        GlobalRole::Admin | GlobalRole::Auditor => true,
        GlobalRole::Member => principal.role_in(project).is_some(),
    }
}

fn project_role_label(principal: &Principal, project: &str) -> Option<String> {
    match principal.global_role {
        // Global admins/auditors have no project-specific role in the switcher; the panel
        // derives their label from the global role.
        GlobalRole::Admin | GlobalRole::Auditor => None,
        GlobalRole::Member => principal.role_in(project).map(|r| r.as_str().to_owned()),
    }
}

/// One project's JSON for the switcher, with the caller's role and permissions.
pub(super) async fn project_view(st: &PanelState, principal: &Principal, id: &str) -> Result<Option<Value>, ApiError> {
    let Some(info) = st.projects.info(id).await? else { return Ok(None) };
    if !project_visible(principal, &info.id) {
        return Ok(None);
    }
    let mut value = serde_json::to_value(&info).map_err(|_| ApiError::Internal)?;
    let phase = async {
        let Some(ctx) = st.projects.run_ctx(&info.id) else { return String::new() };
        ctx.store.run_by_id(ctx.run_id).await.ok().flatten().map_or_else(String::new, |run| run.phase)
    };
    let (phase, work) = futures::join!(phase, st.projects.work(&info.id));
    if let Some(obj) = value.as_object_mut() {
        obj.insert("role".into(), json!(project_role_label(principal, &info.id)));
        let perms: Vec<&str> =
            crate::auth::project_permissions_for(principal, &info.id).iter().map(|p| p.as_str()).collect();
        obj.insert("permissions".into(), json!(perms));
        // The switcher's stable shape: `run` is always a number, `phase` a string and
        // `archived` a bool; the registry's extra detail fields remain additive.
        obj.insert("run".into(), json!(info.run.unwrap_or(0)));
        obj.insert("phase".into(), json!(phase));
        obj.insert("archived".into(), json!(st.projects.is_archived(&info.id)));
        if let Value::Object(work) = json!(work?) {
            obj.extend(work);
        }
        obj.insert("error".into(), json!(info.error));
        obj.insert("team".into(), json!(st.projects.team(&info.id)));
    }
    Ok(Some(value))
}

/// `GET /api/projects` data, filtered by visibility.
pub(crate) async fn projects_data(st: &PanelState, principal: &Principal) -> Result<Value, ApiError> {
    let ids = st.projects.ids();
    // Side by side: one after the other, each project's few reads added up to seconds.
    let views = futures::future::try_join_all(ids.iter().map(|id| project_view(st, principal, id))).await?;
    Ok(views.into_iter().flatten().collect())
}

/// `/api/auth/me` data: principal, global role, memberships/roles and computed permissions.
pub(crate) async fn me_data(st: &PanelState, principal: &Principal) -> Result<Value, ApiError> {
    let user = st.store.user_by_id(&principal.user_id).await?;
    let memberships: Vec<Value> =
        principal.memberships.iter().map(|(project, role)| json!({"project": project, "role": role})).collect();
    let mut roles = serde_json::Map::new();
    for (project, role) in &principal.memberships {
        roles.insert(project.clone(), json!(role));
    }
    let global: Vec<&str> = crate::auth::global_permissions_for(principal).iter().map(|p| p.as_str()).collect();
    let mut project_permissions = serde_json::Map::new();
    let mut union: std::collections::BTreeSet<&'static str> = std::collections::BTreeSet::new();
    for perm in &global {
        union.insert(*perm);
    }
    for id in st.projects.ids() {
        if !project_visible(principal, &id) {
            continue;
        }
        let perms: Vec<&'static str> =
            crate::auth::project_permissions_for(principal, &id).iter().map(|p| p.as_str()).collect();
        for perm in &perms {
            union.insert(*perm);
        }
        project_permissions.insert(id, json!(perms));
    }
    Ok(json!({
        "principal": {
            "user_id": principal.user_id,
            "username": principal.username,
            "display_name": principal.display_name,
            "email": principal.email,
            "global_role": principal.global_role,
            "auth_level": principal.auth_level.as_str(),
            "via": principal.via.as_str(),
            "is_system_owner": principal.is_system_owner(),
        },
        "user": user.as_ref().map(user_json),
        "global_role": principal.global_role,
        "memberships": memberships,
        "roles": roles,
        "auth_level": principal.auth_level.as_str(),
        "via": principal.via.as_str(),
        "permissions": union.into_iter().collect::<Vec<_>>(),
        "global_permissions": global,
        "project_permissions": project_permissions,
    }))
}

/// `GET /api/projects/{project}/members` data.
pub(crate) async fn project_members_data(st: &PanelState, project: &str) -> Result<Value, ApiError> {
    let members = st.store.project_members(project).await?;
    let users = st.store.list_users().await?;
    let rows: Vec<Value> = members
        .iter()
        .map(|m| {
            let user = users.iter().find(|u| u.id == m.user_id);
            json!({
                "project": m.project_id,
                "user_id": m.user_id,
                "username": user.map(|u| u.username.clone()),
                "display_name": user.map(|u| u.display_name.clone()),
                "role": m.role,
                "invited_by": m.invited_by,
                "created_at": m.created_at,
                "updated_at": m.updated_at,
            })
        })
        .collect();
    Ok(json!({"project": project, "members": rows}))
}

pub(crate) fn user_json(user: &andaime_store::UserRow) -> Value {
    json!({
        "id": user.id,
        "username": user.username,
        "display_name": user.display_name,
        "email": user.email,
        "global_role": user.global_role,
        "status": user.status,
        "is_system": user.is_system,
        "created_at": user.created_at,
        "updated_at": user.updated_at,
        "last_login_at": user.last_login_at,
    })
}
