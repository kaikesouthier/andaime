//! Authentication and authorization: principals, permission policy, password hashing, sign-in
//! throttles, sessions and audit helpers.

pub mod audit;
pub mod gate;
pub mod password;
pub mod policy;
mod principal;
mod project;

use crate::panel::{ApiError, PanelState};
use andaime_store::GlobalRole;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, header};
use std::marker::PhantomData;
use std::time::Duration;

pub use crate::auth::gate::AuthGate;
pub use crate::auth::policy::*;
pub use crate::auth::principal::{AuthLevel, Principal, Via};
pub use crate::auth::project::{ResolvedProject, project_from_path};

use crate::auth::project::resolve_project_id;

/// The session cookie name (kept for the login page and existing tests).
pub(crate) const COOKIE: &str = "andaime_session";
/// Absolute session lifetime.
pub const SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
/// Idle session lifetime (0 disables; config is deferred, so this is the default).
pub const SESSION_IDLE: Duration = Duration::from_secs(12 * 3600);
/// `last_seen_at` is written at most this often per session.
pub const TOUCH_INTERVAL: Duration = Duration::from_secs(300);
/// The WebSocket close code for a revoked/expired/disabled principal.
pub const WS_AUTH_CLOSE: u16 = 4401;

/// Checks whether `principal` may exercise `permission`, optionally in `project`.
///
/// Global permissions check the global role. Project permissions check the global role first
/// (Admin all, Auditor reads, Member none) and then the project membership. A non-member gets 404
/// ("no such project") so project existence is not leaked; a member with the wrong role gets 403.
///
/// # Errors
/// 404 when the project is not visible to the principal, 403 when the role lacks the permission.
pub fn authorize(principal: &Principal, permission: Permission, project: Option<&str>) -> Result<(), ApiError> {
    match permission.scope() {
        Scope::Global => {
            if policy::global_role_grants(principal.global_role, permission) {
                Ok(())
            } else {
                Err(ApiError::Forbidden("not allowed"))
            }
        }
        Scope::Project => {
            if policy::global_role_grants(principal.global_role, permission) {
                return Ok(());
            }
            if principal.global_role == GlobalRole::Auditor {
                return Err(ApiError::Forbidden("not allowed"));
            }
            let Some(project) = project else {
                return Err(ApiError::NotFound("no such project"));
            };
            match principal.role_in(project) {
                None => Err(ApiError::NotFound("no such project")),
                Some(role) => {
                    if policy::project_role_grants(role, permission) {
                        Ok(())
                    } else {
                        Err(ApiError::Forbidden("not allowed"))
                    }
                }
            }
        }
    }
}

pub(crate) fn request_id_of(headers: &HeaderMap) -> String {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().chars().filter(|c| !c.is_control()).take(128).collect::<String>())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| ulid::Ulid::new().to_string().to_ascii_lowercase())
}

/// The project-shaped permissions a principal holds in `project`.
#[must_use]
pub fn project_permissions_for(principal: &Principal, project: &str) -> Vec<Permission> {
    let membership = principal.role_in(project);
    Permission::ALL
        .iter()
        .copied()
        .filter(|perm| perm.scope() == Scope::Project)
        .filter(|perm| {
            policy::global_role_grants(principal.global_role, *perm)
                || membership.is_some_and(|role| policy::project_role_grants(role, *perm))
        })
        .collect()
}

/// The global permissions a principal holds from its global role.
#[must_use]
pub fn global_permissions_for(principal: &Principal) -> Vec<Permission> {
    Permission::ALL
        .iter()
        .copied()
        .filter(|perm| perm.scope() == Scope::Global)
        .filter(|perm| policy::global_role_grants(principal.global_role, *perm))
        .collect()
}

/// Issues a fresh session cookie for `user_id` (used on login and for session rotation).
///
/// # Errors
/// The random source or the store failed.
pub async fn issue_session_cookie(
    st: &PanelState,
    user_id: &str,
    method: &str,
    auth_level: &str,
    request_id: &str,
    user_agent: &str,
) -> Result<String, ApiError> {
    let cookie = andaime_pki::random_bytes::<32>().map(hex::encode).map_err(|_| ApiError::Internal)?;
    st.store
        .create_session_record(andaime_store::NewSession {
            user_id,
            cookie: &cookie,
            ttl: SESSION_TTL,
            method,
            auth_level,
            label: "",
            request_id: Some(request_id),
            user_agent,
        })
        .await?;
    Ok(cookie)
}

/// Rotates a cookie session: issues a fresh cookie for the same user and returns it; the caller
/// revokes the old hash (and any other sessions) in the same operation.
///
/// # Errors
/// The random source or the store failed.
pub async fn rotate_session_cookie(
    st: &PanelState,
    user_id: &str,
    method: &str,
    auth_level: &str,
    request_id: &str,
    user_agent: &str,
) -> Result<String, ApiError> {
    issue_session_cookie(st, user_id, method, auth_level, request_id, user_agent).await
}

fn is_safe_method(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// Cookie mutations need `X-Andaime-Request: 1` and a same-origin `Origin`/`Referer` when one is
/// present. Bearer clients are exempt.
///
/// # Errors
/// 403 when the header is missing or the origin is foreign.
pub fn check_csrf(principal: &Principal, method: &Method, headers: &HeaderMap) -> Result<(), ApiError> {
    if principal.via != Via::Cookie || is_safe_method(method) {
        return Ok(());
    }
    check_csrf_headers(headers)
}

/// The header and origin checks behind [`check_csrf`], for callers that must refuse a browser
/// mutation before a principal is known (logout).
///
/// # Errors
/// 403 when `X-Andaime-Request: 1` is missing or the origin is foreign.
pub(crate) fn check_csrf_headers(headers: &HeaderMap) -> Result<(), ApiError> {
    if !headers.get("x-andaime-request").is_some_and(|v| v == "1") {
        return Err(ApiError::Forbidden("missing X-Andaime-Request header"));
    }
    if headers.get(header::ORIGIN).is_some() {
        if crate::panel::same_origin(headers) {
            Ok(())
        } else {
            Err(ApiError::Forbidden("cross-origin request refused"))
        }
    } else if let Some(referer) = headers.get(header::REFERER).and_then(|v| v.to_str().ok()) {
        match url::Url::parse(referer) {
            Ok(url) => {
                let origin = url.origin();
                if origin.is_tuple() && crate::panel::same_origin_with_origin(&origin.ascii_serialization(), headers) {
                    Ok(())
                } else {
                    Err(ApiError::Forbidden("cross-origin request refused"))
                }
            }
            Err(_) => Err(ApiError::Forbidden("cross-origin request refused")),
        }
    } else {
        Ok(())
    }
}

/// An authenticated principal with no permission check yet (self-service endpoints).
pub struct PrincipalExtractor(pub Principal);

impl FromRequestParts<PanelState> for PrincipalExtractor {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &PanelState) -> Result<Self, ApiError> {
        Principal::load(st, &parts.headers, &parts.extensions).await.map(Self)
    }
}

/// Typed permission marker implemented for every permission in the catalogue.
pub trait PermissionMarker {
    const PERMISSION: Permission;
}

/// An authenticated and authorized request: the principal, the resolved project (for
/// project-scoped permissions), and CSRF enforcement for cookie mutations.
pub struct Auth<P: PermissionMarker> {
    pub principal: Principal,
    pub project: Option<String>,
    _marker: PhantomData<P>,
}

impl<P: PermissionMarker> FromRequestParts<PanelState> for Auth<P> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &PanelState) -> Result<Self, ApiError> {
        let principal = Principal::load(st, &parts.headers, &parts.extensions).await?;
        check_csrf(&principal, &parts.method, &parts.headers)?;
        let permission = P::PERMISSION;
        let project = if permission.scope() == Scope::Project {
            let path_project = project_from_path(parts.uri.path());
            let resolved = resolve_project_id(st, path_project, &parts.headers, &parts.uri)?;
            Some(resolved)
        } else {
            None
        };
        authorize(&principal, permission, project.as_deref())?;
        if let Some(project) = &project
            && !matches!(parts.method, Method::GET | Method::HEAD | Method::OPTIONS)
            && st.projects.is_archived(project)
            && !matches!(permission, Permission::ProjectLifecycleUnarchive | Permission::ProjectLifecycleDelete)
        {
            return Err(ApiError::Conflict("this project is archived".into()));
        }
        Ok(Self { principal, project, _marker: PhantomData })
    }
}

#[cfg(test)]
mod tests;
