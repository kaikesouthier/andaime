//! Signing in and out, and one's own password.

use super::error::ApiError;
use super::origin::{cookie_value, eq_constant_time};
use super::views::{me_data, user_json};
use super::{COOKIE, PanelState};
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::password::validate_password;
use crate::auth::{
    Principal, PrincipalExtractor, SESSION_TTL, Via, check_csrf, check_csrf_headers, password, request_id_of,
};
use crate::serve::Peer;
use andaime_store::{AuditOutcome, UserRow, UserStatus};
use axum::extract::State;
use axum::http::{Extensions, HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use tokio::time::Instant;

fn session_cookie(st: &PanelState, cookie: &str) -> Result<HeaderValue, ApiError> {
    let secure = if st.secure_cookie { "; Secure" } else { "" };
    let set =
        format!("{COOKIE}={cookie}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{secure}", SESSION_TTL.as_secs());
    HeaderValue::from_str(&set).map_err(|_| ApiError::Internal)
}

fn clear_cookie(st: &PanelState) -> HeaderValue {
    let secure = if st.secure_cookie { "; Secure" } else { "" };
    HeaderValue::from_str(&format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{secure}"))
        .unwrap_or_else(|_| HeaderValue::from_static("andaime_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"))
}

fn new_cookie() -> Result<String, ApiError> {
    andaime_pki::random_bytes::<32>().map(hex::encode).map_err(|_| ApiError::Internal)
}

async fn issue_session(
    st: &PanelState,
    user_id: &str,
    method: &str,
    auth_level: &str,
    request_id: &str,
    user_agent: &str,
) -> Result<String, ApiError> {
    let cookie = new_cookie()?;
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

pub(super) fn login_actor(user: Option<&UserRow>, method: &str, request_id: &str, peer_ip: &str) -> AuditActor {
    match user {
        Some(user) => AuditActor {
            user_id: Some(user.id.clone()),
            kind: andaime_store::AuditActorKind::User,
            name: user.display_name.clone(),
            role: user.global_role.as_str().to_owned(),
            via: method.to_owned(),
            request_id: request_id.to_owned(),
            peer_ip: peer_ip.to_owned(),
        },
        None => AuditActor::anonymous(request_id, peer_ip),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LoginBody {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

pub(super) async fn login(
    State(st): State<PanelState>,
    Extension(peer): Extension<Peer>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Result<Response, ApiError> {
    let caller = Caller::new(&peer, &headers);
    match (body.token, body.username, body.password) {
        (Some(token), None, None) => caller.with_token(&st, &token).await,
        (None, Some(username), Some(password)) => caller.with_password(&st, &username, &password).await,
        _ => Err(ApiError::BadRequest("send either a token, or a username and password".into())),
    }
}

/// Who asks to sign in.
struct Caller<'a> {
    addr: SocketAddr,
    ip: String,
    request_id: String,
    user_agent: &'a str,
}

impl<'a> Caller<'a> {
    fn new(peer: &Peer, headers: &'a HeaderMap) -> Self {
        Self {
            addr: peer.addr,
            ip: peer.addr.ip().to_string(),
            request_id: request_id_of(headers),
            user_agent: headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or(""),
        }
    }

    async fn with_token(&self, st: &PanelState, token: &str) -> Result<Response, ApiError> {
        if !eq_constant_time(token.trim(), &st.owner_token) {
            return self.refuse(st, "owner", "method=token", "That is not the owner token.").await;
        }
        let owner = st.store.user_by_id("owner").await.map_err(|_| ApiError::Internal)?;
        let owner = owner.filter(|u| u.status == UserStatus::Active).ok_or(ApiError::Unauthorized)?;
        let cookie = self.open_session(st, &owner, "token").await?;
        tracing::info!(addr = %self.addr, "panel sign-in");
        let_in(st, &owner, &cookie)
    }

    async fn with_password(&self, st: &PanelState, username: &str, password: &str) -> Result<Response, ApiError> {
        let wrong = async |target: &str| self.refuse(st, target, "method=password", "Wrong credentials.").await;
        if password.len() > password::MAX_BYTES || username.len() > 128 {
            return wrong("").await;
        }
        let now = Instant::now();
        st.login_gate.check(self.addr.ip(), now).map_err(ApiError::TooManyAttempts)?;
        st.login_gate.check_account(username, now).map_err(ApiError::TooManyAttempts)?;
        let user = st.store.user_by_username(username).await.unwrap_or(None);
        let user = user.filter(|u| u.status == UserStatus::Active);
        let right = is_password_of(st, user.as_ref(), password).await?;
        let Some(user) = user.as_ref().filter(|_| right) else {
            st.login_gate.failed_account(username, now);
            return wrong(user.as_ref().map_or("", |user| &user.id)).await;
        };
        st.login_gate.reset_account(username);
        let cookie = self.open_session(st, user, "password").await?;
        tracing::info!(addr = %self.addr, user = %user.id, "panel sign-in");
        let_in(st, user, &cookie)
    }

    /// Counts a failed attempt to sign in as `target`, records it with how it was made, and says `why` it failed.
    /// Whether there is such a user shows in the records alone, and never in the answer.
    async fn refuse(&self, st: &PanelState, target: &str, how: &str, why: &str) -> Result<Response, ApiError> {
        let counted = st.login_gate.fail(self.addr.ip(), Instant::now());
        let nobody = AuditActor::anonymous(&self.request_id, &self.ip);
        let detail = if counted.is_ok() { how } else { "rate limited" };
        record_audit(st, &nobody, "auth.login", None, target, AuditOutcome::Failed, detail).await;
        counted.map_err(ApiError::TooManyAttempts)?;
        tracing::warn!(ip = %self.ip, "failed panel sign-in");
        Ok(refused(why))
    }

    /// Opens a session for `user`, who has shown by `method` who they are, and records it. Returns its cookie.
    async fn open_session(&self, st: &PanelState, user: &UserRow, method: &str) -> Result<String, ApiError> {
        let cookie = issue_session(st, &user.id, method, method, &self.request_id, self.user_agent).await?;
        let _ = st.store.update_last_login(&user.id).await;
        let actor = login_actor(Some(user), method, &self.request_id, &self.ip);
        let detail = format!("method={method}");
        record_audit(st, &actor, "auth.login", None, &user.id, AuditOutcome::Ok, &detail).await;
        Ok(cookie)
    }
}

/// Whether `password` is that of `user`. Without a user, or one without a password, it takes as long to say no.
async fn is_password_of(st: &PanelState, user: Option<&UserRow>, password: &str) -> Result<bool, ApiError> {
    let stored = match user {
        Some(u) => st.store.password_hash(&u.id).await.unwrap_or(None),
        None => None,
    };
    if let Some(row) = stored {
        return Ok(password::verify_password(password, &row.phc).await?);
    }
    password::verify_dummy(password).await?;
    Ok(false)
}

fn refused(why: &str) -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({"error": why}))).into_response()
}

/// The answer to `user`, who is signed in with `cookie`.
fn let_in(st: &PanelState, user: &UserRow, cookie: &str) -> Result<Response, ApiError> {
    let mut answer = Json(json!({"ok": true, "user": user_json(user)})).into_response();
    answer.headers_mut().insert(header::SET_COOKIE, session_cookie(st, cookie)?);
    Ok(answer)
}

pub(super) async fn logout(State(st): State<PanelState>, headers: HeaderMap) -> Result<Response, ApiError> {
    // A cookie is an ambient credential, and a browser navigation sends `Origin`/`Referer` even
    // without one, so both prove the request comes from the panel's own page the same way every
    // other cookie mutation does. Bearer and plain no-cookie, no-Origin callers stay idempotent.
    let cookie = cookie_value(&headers);
    let from_browser =
        cookie.is_some() || headers.contains_key(header::ORIGIN) || headers.contains_key(header::REFERER);
    if from_browser {
        check_csrf_headers(&headers)?;
    }
    let principal = Principal::load(&st, &headers, &Extensions::new()).await.ok();
    if let Some(c) = cookie
        && let Err(e) = st.store.delete_session(&c).await
    {
        tracing::warn!(error = %e, "could not delete the session on logout");
        return Err(e.into());
    }
    if let Some(p) = &principal {
        record_audit(&st, &AuditActor::from_principal(p), "auth.logout", None, &p.user_id, AuditOutcome::Ok, "").await;
    }
    let mut r = Json(json!({"ok": true})).into_response();
    r.headers_mut().insert(header::SET_COOKIE, clear_cookie(&st));
    Ok(r)
}

pub(super) async fn auth_me(
    State(st): State<PanelState>,
    PrincipalExtractor(principal): PrincipalExtractor,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(me_data(&st, &principal).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PasswordBody {
    #[serde(default)]
    current_password: Option<String>,
    new_password: String,
}

pub(super) async fn auth_password(
    State(st): State<PanelState>,
    PrincipalExtractor(principal): PrincipalExtractor,
    headers: HeaderMap,
    Json(body): Json<PasswordBody>,
) -> Result<Response, ApiError> {
    check_csrf(&principal, &Method::POST, &headers)?;
    validate_password(&principal.username, &body.new_password).map_err(ApiError::BadRequest)?;
    if let Some(existing) = st.store.password_hash(&principal.user_id).await? {
        let Some(current) = body.current_password.as_deref() else {
            return Err(ApiError::BadRequest("the current password is required".into()));
        };
        match password::verify_password(current, &existing.phc).await {
            Ok(true) => {}
            Ok(false) => return Err(ApiError::BadRequest("the current password is wrong".into())),
            Err(e) => return Err(e.into()),
        }
    }
    if let Err(wait) = st.login_gate.check_account(&principal.username, Instant::now()) {
        return Err(ApiError::TooManyAttempts(wait));
    }
    let hashed = password::hash_password(&body.new_password).await?;
    if !st.store.set_password_hash(&principal.user_id, &hashed.phc, hashed.algorithm, &hashed.params).await? {
        return Err(ApiError::NotFound("no such user"));
    }
    let user_agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("");
    let mut response = Json(json!({"ok": true})).into_response();
    match (principal.via, cookie_value(&headers)) {
        (Via::Cookie, Some(_)) => {
            let new_cookie = crate::auth::rotate_session_cookie(
                &st,
                &principal.user_id,
                "password",
                "password",
                &principal.request_id,
                user_agent,
            )
            .await?;
            st.store.revoke_user_sessions_except(&principal.user_id, &new_cookie).await?;
            response.headers_mut().insert(header::SET_COOKIE, session_cookie(&st, &new_cookie)?);
        }
        _ => {
            st.store.revoke_user_sessions(&principal.user_id).await?;
        }
    }
    record_audit(
        &st,
        &AuditActor::from_principal(&principal),
        "auth.password",
        None,
        &principal.user_id,
        AuditOutcome::Ok,
        "",
    )
    .await;
    Ok(response)
}
