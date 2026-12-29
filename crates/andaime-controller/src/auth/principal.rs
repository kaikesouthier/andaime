//! Who a request is from: the caller, loaded from the store by the owner token or a session cookie.

use super::{SESSION_IDLE, TOUCH_INTERVAL, request_id_of};
use crate::panel::{ApiError, PanelState};
use andaime_store::{GlobalRole, ProjectRole, UserRow, UserStatus};
use axum::http::{Extensions, HeaderMap, header};
use std::fmt;
use tokio::time::Instant;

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
    pub(super) credential: Option<String>,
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
