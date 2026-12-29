//! Somebody accepts an invitation: with the account they are signed in to, or with a new one.

use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::password::validate_password;
use crate::auth::{Principal, check_csrf, password, request_id_of};
use crate::panel::PanelState;
use crate::panel::error::{ApiError, store_bad};
use crate::panel::login::login_actor;
use crate::panel::views::user_json;
use crate::serve::Peer;
use andaime_store::{AuditOutcome, GlobalRole, InvitationOutcome, InvitationRow, NewUser, ProjectRole, UserRow};
use axum::extract::State;
use axum::http::{Extensions, HeaderMap, Method};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::IpAddr;
use tokio::time::Instant;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::panel) struct AcceptInvitationBody {
    token: String,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

pub(in crate::panel) async fn accept_invitation(
    State(st): State<PanelState>,
    Extension(peer): Extension<Peer>,
    headers: HeaderMap,
    Json(body): Json<AcceptInvitationBody>,
) -> Result<Json<Value>, ApiError> {
    let guest = Guest { st: &st, ip: peer.addr.ip(), request_id: request_id_of(&headers) };
    let token = body.token.trim();
    if token.is_empty() {
        return Err(invalid());
    }
    let token_hash = andaime_store::hash_secret(token);
    let invitation = open_invitation(&st, &token_hash).await?;
    let existing = signed_in(&st, &headers).await?;
    let user = match &existing {
        Some(principal) => own_account(principal, &invitation)?,
        None => guest.new_account(&body, &invitation).await?,
    };
    let outcome = st.store.accept_invitation(&token_hash, &user).await.map_err(store_bad)?;
    let InvitationOutcome::Accepted(accepted) = outcome else {
        guest.turn_away(&invitation, existing.is_none().then_some(user.as_str())).await;
        return Err(invalid());
    };
    let user_row = st.store.user_by_id(&user).await?.ok_or(ApiError::Internal)?;
    guest.record_accepted(existing.as_ref(), &user_row, &accepted).await;
    Ok(Json(json!({"ok": true, "user": user_json(&user_row), "invitation": accepted})))
}

/// The one answer to whatever is wrong with an invitation: it says no more than that.
fn invalid() -> ApiError {
    ApiError::BadRequest("that invitation cannot be accepted".into())
}

/// The invitation with this token, if it can still be accepted.
async fn open_invitation(st: &PanelState, token_hash: &str) -> Result<InvitationRow, ApiError> {
    let Some(invitation) = st.store.invitation_by_hash(token_hash).await? else {
        return Err(invalid());
    };
    let now_ms = andaime_store::now_ms();
    if invitation.accepted_at.is_some() || invitation.revoked_at.is_some() || invitation.expires_at <= now_ms {
        return Err(invalid());
    }
    Ok(invitation)
}

/// Who sent the request, if they are signed in.
async fn signed_in(st: &PanelState, headers: &HeaderMap) -> Result<Option<Principal>, ApiError> {
    let existing = match Principal::load(st, headers, &Extensions::new()).await {
        Ok(p) => Some(p),
        Err(ApiError::Unauthorized) => None,
        Err(e) => return Err(e),
    };
    if let Some(principal) = &existing {
        check_csrf(principal, &Method::POST, headers)?;
    }
    Ok(existing)
}

/// The account of `principal`, if the invitation is meant for it.
fn own_account(principal: &Principal, invitation: &InvitationRow) -> Result<String, ApiError> {
    if let Some(target) = &invitation.target_username
        && target != &principal.username
    {
        return Err(invalid());
    }
    Ok(principal.user_id.clone())
}

/// Who sent the request, as far as one knows before they are signed in.
struct Guest<'a> {
    st: &'a PanelState,
    ip: IpAddr,
    request_id: String,
}

impl Guest<'_> {
    /// Makes the account that `body` asks for, if the invitation is meant for it. Returns its id.
    async fn new_account(&self, body: &AcceptInvitationBody, invitation: &InvitationRow) -> Result<String, ApiError> {
        let st = self.st;
        let username = body.username.as_deref().ok_or_else(invalid)?;
        let display_name = body.display_name.as_deref().unwrap_or(username);
        let pw = body.password.as_deref().ok_or_else(invalid)?;
        validate_password(username, pw).map_err(ApiError::BadRequest)?;
        if let Some(target) = &invitation.target_username
            && target != &username.trim().to_ascii_lowercase()
        {
            return Err(invalid());
        }
        st.login_gate.check(self.ip, Instant::now()).map_err(ApiError::TooManyAttempts)?;
        let hashed = password::hash_password(pw).await?;
        let id = ulid::Ulid::new().to_string().to_ascii_lowercase();
        let created = st
            .store
            .create_user(NewUser {
                id: &id,
                username,
                display_name: display_name.trim(),
                email: body.email.as_deref().or(invitation.email.as_deref()),
                global_role: GlobalRole::Member,
                metadata: "{}",
            })
            .await
            .map_err(|_| invalid())?;
        st.store.set_password_hash(&created.id, &hashed.phc, hashed.algorithm, &hashed.params).await?;
        Ok(created.id)
    }

    /// Records that the invitation was not theirs to accept after all. An account that was `created` for it is
    /// closed again.
    async fn turn_away(&self, invitation: &InvitationRow, created: Option<&str>) {
        let st = self.st;
        if let Some(user) = created {
            let _ = st.store.disable_user(user).await;
            let _ = st.store.revoke_user_sessions(user).await;
        }
        let _ = st.login_gate.fail(self.ip, Instant::now());
        record_audit(
            st,
            &AuditActor::anonymous(&self.request_id, &self.ip.to_string()),
            "invitation.accept",
            invitation.project_id.as_deref(),
            &invitation.id,
            AuditOutcome::Denied,
            "",
        )
        .await;
    }

    /// Records that `user` accepted the invitation: as `existing` if they were signed in.
    async fn record_accepted(&self, existing: Option<&Principal>, user: &UserRow, accepted: &InvitationRow) {
        let actor = existing.map_or_else(
            || login_actor(Some(user), "invitation", &self.request_id, &self.ip.to_string()),
            AuditActor::from_principal,
        );
        record_audit(
            self.st,
            &actor,
            "invitation.accept",
            accepted.project_id.as_deref(),
            &accepted.id,
            AuditOutcome::Ok,
            &format!(
                "global_role={} project_role={}",
                accepted.global_role.map_or("-", GlobalRole::as_str),
                accepted.project_role.map_or("-", ProjectRole::as_str)
            ),
        )
        .await;
    }
}
