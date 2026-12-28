//! Audit-row construction helpers. Details are built by the callers from non-secret metadata
//! only: never a password, token, cookie, hash or provider key.

use crate::auth::Principal;
use crate::panel::PanelState;
use andaime_store::{AuditActorKind, AuditOutcome, NewAudit};

/// Who performed an audited action, with correlation metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditActor {
    pub user_id: Option<String>,
    pub kind: AuditActorKind,
    pub name: String,
    pub role: String,
    pub via: String,
    pub request_id: String,
    pub peer_ip: String,
}

impl AuditActor {
    /// The actor for an authenticated principal.
    #[must_use]
    pub fn from_principal(principal: &Principal) -> Self {
        Self {
            user_id: Some(principal.user_id.clone()),
            kind: AuditActorKind::User,
            name: principal.display_name.clone(),
            role: principal.effective_role_for_audit(),
            via: principal.via.as_str().to_owned(),
            request_id: principal.request_id.clone(),
            peer_ip: principal.peer_ip.clone(),
        }
    }

    /// An unauthenticated attempt (failed login, bad invitation), without any submitted secret.
    #[must_use]
    pub fn anonymous(request_id: &str, peer_ip: &str) -> Self {
        Self {
            user_id: None,
            kind: AuditActorKind::Anonymous,
            name: String::new(),
            role: String::new(),
            via: String::new(),
            request_id: request_id.to_owned(),
            peer_ip: peer_ip.to_owned(),
        }
    }

    /// The controller itself (startup/migration actions).
    #[must_use]
    pub fn system() -> Self {
        Self {
            user_id: None,
            kind: AuditActorKind::System,
            name: "system".to_owned(),
            role: String::new(),
            via: "system".to_owned(),
            request_id: String::new(),
            peer_ip: String::new(),
        }
    }
}

/// Appends one audit row, logging (never failing the request) when the write fails.
pub async fn record(
    st: &PanelState,
    actor: &AuditActor,
    action: &str,
    project: Option<&str>,
    target: &str,
    outcome: AuditOutcome,
    detail: &str,
) {
    let entry = NewAudit {
        at: None,
        actor_user_id: actor.user_id.as_deref(),
        actor_kind: actor.kind,
        actor_name: &actor.name,
        actor_role: &actor.role,
        actor_via: &actor.via,
        project_id: project,
        action,
        target,
        outcome,
        detail,
        request_id: &actor.request_id,
        peer_ip: &actor.peer_ip,
    };
    if let Err(e) = st.store.append_audit(entry).await {
        tracing::warn!(error = %e, action, "could not record an audit row");
    }
}
