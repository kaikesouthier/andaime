//! Authentication and authorization: principals, permission policy, password hashing, sign-in
//! throttles, sessions and audit helpers.

pub mod audit;
pub mod gate;
pub mod password;
pub mod policy;

use crate::panel::{ApiError, PanelState};
use andaime_store::{GlobalRole, ProjectRole, UserRow, UserStatus};
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap, Method, header};
use std::fmt;
use std::marker::PhantomData;
use std::time::Duration;
use tokio::time::Instant;

pub use crate::auth::gate::AuthGate;
pub use crate::auth::policy::*;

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

/// How a request is signed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    /// The owner token as a bearer token: the command line.
    Bearer,
    /// A session cookie: the panel or another browser client.
    Cookie,
}

impl Via {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::Cookie => "cookie",
        }
    }
}

/// How the principal authenticated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthLevel {
    BootstrapToken,
    Password,
    Invitation,
}

impl AuthLevel {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BootstrapToken => "token",
            Self::Password => "password",
            Self::Invitation => "invitation",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "token" => Self::BootstrapToken,
            "invitation" => Self::Invitation,
            _ => Self::Password,
        }
    }
}

/// The authenticated caller, loaded fresh from the store for every request/frame.
#[derive(Clone, PartialEq, Eq)]
pub struct Principal {
    pub user_id: String,
    pub username: String,
    pub display_name: String,
    pub email: Option<String>,
    pub global_role: GlobalRole,
    pub memberships: Vec<(String, ProjectRole)>,
    pub via: Via,
    pub auth_level: AuthLevel,
    /// SHA-256 hash of the session cookie for cookie auth (never the cookie itself).
    pub session_id_hash: Option<String>,
    pub request_id: String,
    pub peer_ip: String,
    /// The cookie, kept only to revalidate the session on WebSocket ticks. Never logged or
    /// serialized.
    credential: Option<String>,
}

impl fmt::Debug for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Principal")
            .field("user_id", &self.user_id)
            .field("username", &self.username)
            .field("global_role", &self.global_role)
            .field("via", &self.via)
            .field("auth_level", &self.auth_level)
            .finish_non_exhaustive()
    }
}

impl Principal {
    /// Whether this is the seeded break-glass owner identity.
    #[must_use]
    pub fn is_system_owner(&self) -> bool {
        self.user_id == "owner"
    }

    /// The principal's project role, if they are a member.
    #[must_use]
    pub fn role_in(&self, project: &str) -> Option<ProjectRole> {
        self.memberships.iter().find(|(p, _)| p == project).map(|(_, r)| *r)
    }

    /// The role string written in audit rows: a project role when known, else the global role.
    #[must_use]
    pub fn effective_role_for_audit(&self) -> String {
        match self.global_role {
            GlobalRole::Admin if self.is_system_owner() => "admin".to_owned(),
            GlobalRole::Admin => "admin".to_owned(),
            GlobalRole::Auditor => "auditor".to_owned(),
            GlobalRole::Member => {
                self.memberships.first().map_or_else(|| "member".to_owned(), |(_, role)| role.as_str().to_owned())
            }
        }
    }

    /// The role string for a specific project, falling back to the global role.
    #[must_use]
    pub fn role_for_project(&self, project: &str) -> String {
        self.role_in(project).map_or_else(|| self.global_role.as_str().to_owned(), |r| r.as_str().to_owned())
    }

    #[allow(clippy::too_many_arguments)]
    fn from_user(
        user: UserRow,
        memberships: Vec<(String, ProjectRole)>,
        via: Via,
        auth_level: AuthLevel,
        session_id_hash: Option<String>,
        credential: Option<String>,
        request_id: String,
        peer_ip: String,
    ) -> Self {
        Self {
            user_id: user.id,
            username: user.username,
            display_name: user.display_name,
            email: user.email,
            global_role: user.global_role,
            memberships,
            via,
            auth_level,
            session_id_hash,
            request_id,
            peer_ip,
            credential,
        }
    }

    async fn load_memberships(st: &PanelState, user_id: &str) -> Result<Vec<(String, ProjectRole)>, ApiError> {
        Ok(st.store.memberships(user_id).await?.into_iter().map(|m| (m.project_id, m.role)).collect())
    }

    /// Loads the principal for a request: bearer owner token (the break-glass admin) or a live
    /// session cookie. Missing/expired/revoked/disabled credentials are 401.
    ///
    /// # Errors
    /// No valid credential, the address used up its failed-attempt budget, or the store failed.
    pub async fn load(st: &PanelState, headers: &HeaderMap, extensions: &Extensions) -> Result<Self, ApiError> {
        let request_id = request_id_of(headers);
        let peer_ip = extensions.get::<crate::serve::Peer>().map(|p| p.addr.ip().to_string()).unwrap_or_default();
        if let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())
            && let Some(token) = auth.strip_prefix("Bearer ")
        {
            if crate::panel::eq_constant_time(token.trim(), &st.owner_token) {
                let user = st
                    .store
                    .user_by_id("owner")
                    .await?
                    .filter(|u| u.status == UserStatus::Active)
                    .ok_or(ApiError::Unauthorized)?;
                let memberships = Self::load_memberships(st, &user.id).await?;
                return Ok(Self::from_user(
                    user,
                    memberships,
                    Via::Bearer,
                    AuthLevel::BootstrapToken,
                    None,
                    None,
                    request_id,
                    peer_ip,
                ));
            }
            if let Some(ip) = extensions.get::<crate::serve::Peer>().map(|p| p.addr.ip()) {
                st.login_gate.fail(ip, Instant::now()).map_err(ApiError::TooManyAttempts)?;
                tracing::warn!(%ip, "wrong bearer token");
            }
            return Err(ApiError::Unauthorized);
        }
        let cookie = crate::panel::cookie_value(headers).ok_or(ApiError::Unauthorized)?;
        Self::from_cookie(st, &cookie, request_id, peer_ip, true).await
    }

    async fn from_cookie(
        st: &PanelState,
        cookie: &str,
        request_id: String,
        peer_ip: String,
        used: bool,
    ) -> Result<Self, ApiError> {
        let Some(sp) = st.store.validate_session(cookie, Some(SESSION_IDLE)).await? else {
            return Err(ApiError::Unauthorized);
        };
        // Best-effort throttled touch; a failed touch never denies a live session.
        if used && let Err(e) = st.store.touch_session(cookie, TOUCH_INTERVAL).await {
            tracing::debug!(error = %e, "could not touch a session");
        }
        let memberships = Self::load_memberships(st, &sp.user.id).await?;
        Ok(Self::from_user(
            sp.user,
            memberships,
            Via::Cookie,
            AuthLevel::parse(&sp.session.auth_level),
            Some(sp.session.id_hash),
            Some(cookie.to_owned()),
            request_id,
            peer_ip,
        ))
    }

    /// Reloads the principal from the store, re-checking the credential, user status, role and
    /// memberships. A live socket does this every few seconds; one whose panel nobody sees is not
    /// `used`, so its session still ends after [`SESSION_IDLE`].
    ///
    /// # Errors
    /// The credential is no longer valid (401) or the store failed.
    pub async fn revalidate(&self, st: &PanelState, used: bool) -> Result<Self, ApiError> {
        match self.via {
            Via::Bearer => {
                let user = st
                    .store
                    .user_by_id("owner")
                    .await?
                    .filter(|u| u.status == UserStatus::Active)
                    .ok_or(ApiError::Unauthorized)?;
                let memberships = Self::load_memberships(st, &user.id).await?;
                Ok(Self::from_user(
                    user,
                    memberships,
                    Via::Bearer,
                    AuthLevel::BootstrapToken,
                    None,
                    None,
                    self.request_id.clone(),
                    self.peer_ip.clone(),
                ))
            }
            Via::Cookie => {
                let cookie = self.credential.as_deref().ok_or(ApiError::Unauthorized)?;
                Self::from_cookie(st, cookie, self.request_id.clone(), self.peer_ip.clone(), used).await
            }
        }
    }
}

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

/// A project id named by an explicit `/api/projects/{project}/...` path, if any.
#[must_use]
pub fn project_from_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/projects/")?;
    let segment = rest.split('/').next().unwrap_or_default();
    (!segment.is_empty()).then(|| segment.to_owned())
}

/// A project id selected for a request, in order: explicit `/api/projects/{project}/...` path,
/// `?project=` query, `X-Andaime-Project` header, else the registry's default project (the legacy
/// inline project unless `controller.default_project` names another). An unknown id is 404; no
/// project at all with several configured is a 400 asking the caller to choose.
///
/// # Errors
/// 404 for an unknown/format-invalid project, 400 when no default can be chosen.
pub(crate) fn resolve_project_id(
    st: &PanelState,
    path: Option<String>,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
) -> Result<String, ApiError> {
    let query = uri.query().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "project")
            .map(|(_, v)| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    });
    let header = headers
        .get("x-andaime-project")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    if let Some(project) = path.or(query).or(header) {
        if !st.projects.contains(&project) {
            return Err(ApiError::NotFound("no such project"));
        }
        return Ok(project);
    }
    if let Some(project) = st.projects.default_project() {
        return Ok(project);
    }
    let ids = st.projects.ids();
    if ids.len() == 1 {
        return Ok(ids.into_iter().next().unwrap_or_default());
    }
    Err(ApiError::BadRequest("choose a project with ?project=<id> or the X-Andaime-Project header".into()))
}

/// The project a request resolves to, without a permission check (for global-permission pages
/// whose payload still includes the selected project's settings/clusters).
pub struct ResolvedProject(pub String);

impl FromRequestParts<PanelState> for ResolvedProject {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &PanelState) -> Result<Self, ApiError> {
        let path_project = project_from_path(parts.uri.path());
        match resolve_project_id(st, path_project, &parts.headers, &parts.uri) {
            // The machines and the providers are there before the first project.
            Err(ApiError::BadRequest(_)) if st.projects.ids().is_empty() => Ok(Self(crate::panel::default_project(st))),
            project => project.map(Self),
        }
    }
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
mod tests {
    use super::*;

    fn principal(global_role: GlobalRole, memberships: &[(&str, ProjectRole)]) -> Principal {
        Principal {
            user_id: "u-test".into(),
            username: "tester".into(),
            display_name: "Tester".into(),
            email: None,
            global_role,
            memberships: memberships.iter().map(|(p, r)| ((*p).to_owned(), *r)).collect(),
            via: Via::Cookie,
            auth_level: AuthLevel::Password,
            session_id_hash: None,
            request_id: "req".into(),
            peer_ip: String::new(),
            credential: None,
        }
    }

    #[test]
    fn authorization_is_deny_by_default_and_hides_non_members() {
        let member = principal(GlobalRole::Member, &[]);
        assert!(matches!(authorize(&member, Permission::SystemFleetRead, None), Err(ApiError::Forbidden(_))));
        assert!(matches!(authorize(&member, Permission::AgentRead, Some("p")), Err(ApiError::NotFound(_))));

        let viewer = principal(GlobalRole::Member, &[("p", ProjectRole::Viewer)]);
        assert!(authorize(&viewer, Permission::AgentRead, Some("p")).is_ok());
        assert!(matches!(authorize(&viewer, Permission::AgentPause, Some("p")), Err(ApiError::Forbidden(_))));
        assert!(matches!(authorize(&viewer, Permission::AgentRead, Some("other")), Err(ApiError::NotFound(_))));

        let operator = principal(GlobalRole::Member, &[("p", ProjectRole::Operator)]);
        assert!(authorize(&operator, Permission::AgentPause, Some("p")).is_ok());
        assert!(matches!(
            authorize(&operator, Permission::ProjectSpendApprove, Some("p")),
            Err(ApiError::Forbidden(_))
        ));

        let admin = principal(GlobalRole::Admin, &[]);
        for perm in Permission::ALL {
            assert!(authorize(&admin, *perm, Some("any")).is_ok(), "{perm}");
        }

        let auditor = principal(GlobalRole::Auditor, &[]);
        assert!(authorize(&auditor, Permission::ProjectAuditRead, Some("any")).is_ok());
        assert!(authorize(&auditor, Permission::SystemAuditRead, None).is_ok());
        assert!(matches!(authorize(&auditor, Permission::AgentPause, Some("any")), Err(ApiError::Forbidden(_))));
        assert!(matches!(authorize(&auditor, Permission::SystemFleetManage, None), Err(ApiError::Forbidden(_))));
    }

    /// A hidden tab keeps its socket: left open, it would never be signed out.
    #[tokio::test]
    async fn only_a_panel_that_is_used_keeps_its_session_alive() {
        let rig = crate::run::live_rpc::tests::Rig::start(true).await;
        let store = &rig.state.store;
        store.create_session("c", SESSION_TTL, "password").await.unwrap();
        let mut p = principal(GlobalRole::Admin, &[]);
        p.credential = Some("c".into());
        p.revalidate(&rig.state, false).await.unwrap();
        assert_eq!(store.get_session("c").await.unwrap().unwrap().last_seen_at, 0);
        p.revalidate(&rig.state, true).await.unwrap();
        assert!(store.get_session("c").await.unwrap().unwrap().last_seen_at > 0);
        rig.shutdown.cancel();
    }

    #[test]
    fn cookie_mutations_require_the_header_and_same_origin() {
        let mut p = principal(GlobalRole::Member, &[]);
        p.via = Via::Cookie;
        let mut headers = HeaderMap::new();
        assert!(matches!(check_csrf(&p, &Method::POST, &headers), Err(ApiError::Forbidden(_))));
        assert!(check_csrf(&p, &Method::GET, &headers).is_ok());
        headers.insert("x-andaime-request", "1".parse().unwrap());
        assert!(check_csrf(&p, &Method::POST, &headers).is_ok());
        headers.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
        headers.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert!(matches!(check_csrf(&p, &Method::POST, &headers), Err(ApiError::Forbidden(_))));
        headers.insert(header::ORIGIN, "http://127.0.0.1:8080".parse().unwrap());
        assert!(check_csrf(&p, &Method::POST, &headers).is_ok());
        headers.remove(header::ORIGIN);
        headers.insert(header::REFERER, "http://127.0.0.1:8080/agents?x=1".parse().unwrap());
        assert!(check_csrf(&p, &Method::POST, &headers).is_ok());
        headers.insert(header::REFERER, "https://evil.example/x".parse().unwrap());
        assert!(matches!(check_csrf(&p, &Method::POST, &headers), Err(ApiError::Forbidden(_))));

        p.via = Via::Bearer;
        assert!(check_csrf(&p, &Method::POST, &HeaderMap::new()).is_ok());
    }

    #[test]
    fn project_ids_are_read_from_explicit_paths() {
        assert_eq!(project_from_path("/api/projects/linkshort/members").as_deref(), Some("linkshort"));
        assert_eq!(project_from_path("/api/projects/x").as_deref(), Some("x"));
        assert_eq!(project_from_path("/api/agents"), None);
        assert_eq!(project_from_path("/api/projects/"), None);
    }
}
