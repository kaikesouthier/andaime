//! The panel port: the web panel (static files built into the binary), its JSON API, live
//! updates over WebSocket, and the owner's API for the command line.
//!
//! Sign-in uses the owner token, created at first start in `<data_dir>/owner.token`. The command
//! line sends it as a bearer token. The login page exchanges it once for a session cookie
//! (HttpOnly, SameSite=Strict, Secure over TLS); only the cookie's hash is stored. A request that
//! changes something and comes with a cookie must also carry `X-Andaime-Request: 1`, which a
//! cross-site form cannot send.

use crate::assets;
pub use crate::auth::Via;
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::password::{self, validate_password};
use crate::auth::policy::*;
use crate::auth::{Auth, AuthGate, Principal, PrincipalExtractor, SESSION_TTL, authorize, check_csrf, request_id_of};
use crate::brief::Brief;
use crate::hub::{Hub, HubEvent};
use crate::overview::{Overview, OverviewSource, demo};
use crate::packed::{self, LiveSocket};
use crate::project::team::{Reach, TeamPatch};
use crate::project::{ProjectError, ProjectPatch};
use crate::run::live_rpc::{self, ClientMsg as LiveClientMsg};
use crate::serve::Peer;
use andaime_store::{
    AuditOutcome, GlobalRole, InvitationOutcome, InvitationRow, Level, NewEvent, NewExec, NewInvitation, NewToken,
    NewUser, ProjectRole, Store, StoreError, UserPatch, UserStatus,
};
use axum::extract::ws::{CloseFrame, Message, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{Extensions, HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Extension, Json, Router, middleware};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const COOKIE: &str = crate::auth::COOKIE;
/// Two live pushes of one kind are at least this far apart, however busy the hub is.
pub(crate) const LIVE_MIN_GAP: Duration = Duration::from_millis(500);
/// The gap for what is large or changes all the time in a busy run (the Overview, the Tasks page)
/// and before another try of what could not be built.
pub(crate) const LIVE_SLOW_GAP: Duration = Duration::from_secs(2);
/// The gap for everything while nobody sees the panel: enough to draw it nearly right the moment it
/// is looked at, and next to nothing for the controller however many tabs are left open.
pub(crate) const LIVE_HIDDEN_GAP: Duration = Duration::from_secs(30);
/// How often a socket that is sent so little says that it is there. The panel asks after 15 s.
const HIDDEN_ALIVE: Duration = Duration::from_secs(10);
/// How long the live sockets of a project share one built Overview.
const OVERVIEW_LIFE: Duration = Duration::from_secs(1);
/// The same for the sockets of hidden panels, whose pushes are far apart.
const HIDDEN_OVERVIEW_LIFE: Duration = Duration::from_secs(15);
/// How often a live socket checks its sign-in: a revoked one is closed within this.
const AUTH_EVERY: Duration = Duration::from_secs(5);
const MAX_LABEL_CHARS: usize = 64;
/// Invitations expire after this long by default.
const INVITATION_TTL_HOURS: f64 = 24.0 * 7.0;

/// Everything the panel's handlers share.
#[derive(Clone)]
pub struct PanelState {
    pub store: Store,
    pub hub: Arc<Hub>,
    pub overview: Arc<OverviewSource>,
    pub repos: Arc<crate::git::Repos>,
    pub owner_token: Arc<str>,
    pub ca_fingerprint: Arc<str>,
    pub secure_cookie: bool,
    /// Failed sign-ins per client address and per account.
    pub login_gate: Arc<AuthGate>,
    /// The longest gap between two live Overview pushes.
    pub live_every: Duration,
    pub shutdown: CancellationToken,
    /// Every configured project, its runtime and its lifecycle state.
    pub projects: Arc<crate::project::ProjectRegistry>,
    /// What the Fleet, Providers, Network, Playbooks and Settings pages keep between requests.
    pub pages: crate::pages::Pages,
}

/// An API failure, as JSON `{"error": "..."}` with a fitting status.
#[derive(Debug)]
pub enum ApiError {
    Unauthorized,
    Forbidden(&'static str),
    NotFound(&'static str),
    BadRequest(String),
    /// The request cannot be done in the current state, such as work asked of a done run.
    Conflict(String),
    /// Too many failed sign-ins from this address; try again after the wait.
    TooManyAttempts(Duration),
    /// Details go to the log, not to the client.
    Internal,
}

/// Milliseconds in a day.
pub(crate) const DAY_MS: i64 = 24 * 3_600_000;

/// Midnight UTC of the day of `now`, in Unix milliseconds.
pub(crate) fn day_start(now: i64) -> i64 {
    now - now.rem_euclid(DAY_MS)
}

/// The `?demo=` query parameter shared by the panel's read endpoints.
#[derive(Deserialize)]
pub(crate) struct DemoQuery {
    pub(crate) demo: Option<String>,
}

impl ApiError {
    /// The HTTP status and client-facing message of this failure. Internal details stay in the log.
    #[must_use]
    pub(crate) fn parts(&self) -> (StatusCode, String) {
        match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "sign in first".to_owned()),
            Self::Forbidden(m) => (StatusCode::FORBIDDEN, (*m).to_owned()),
            Self::NotFound(m) => (StatusCode::NOT_FOUND, (*m).to_owned()),
            Self::BadRequest(m) => (StatusCode::BAD_REQUEST, m.clone()),
            Self::Conflict(m) => (StatusCode::CONFLICT, m.clone()),
            Self::TooManyAttempts(wait) => {
                let secs = wait.as_secs() + 1;
                (StatusCode::TOO_MANY_REQUESTS, format!("Too many failed sign-ins. Try again in {secs} s."))
            }
            Self::Internal => {
                (StatusCode::INTERNAL_SERVER_ERROR, "internal error; see the controller's log".to_owned())
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let retry_after = match &self {
            Self::TooManyAttempts(wait) => Some(wait.as_secs() + 1),
            _ => None,
        };
        let (status, message) = self.parts();
        let mut resp = (status, Json(json!({ "error": message }))).into_response();
        if let Some(secs) = retry_after
            && let Ok(v) = HeaderValue::from_str(&secs.to_string())
        {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        resp
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        tracing::error!(error = %e, "store error in a panel request");
        Self::Internal
    }
}

impl From<crate::hub::WorkerOpError> for ApiError {
    fn from(e: crate::hub::WorkerOpError) -> Self {
        match e {
            crate::hub::WorkerOpError::NoSuchWorker(_) => Self::NotFound("no such worker"),
            crate::hub::WorkerOpError::Revoked(_) => Self::BadRequest("this worker was revoked".into()),
            crate::hub::WorkerOpError::NotConnected(_) => Self::Conflict("the worker is not connected".into()),
            crate::hub::WorkerOpError::Failed(message) => Self::Conflict(message),
            crate::hub::WorkerOpError::Store(e) => e.into(),
        }
    }
}

impl From<crate::hub::HubError> for ApiError {
    fn from(e: crate::hub::HubError) -> Self {
        match e {
            crate::hub::HubError::NoSuchWorker(id) => Self::BadRequest(format!("there is no worker {id}")),
            crate::hub::HubError::Revoked(id) => Self::BadRequest(format!("worker {id} was revoked")),
            crate::hub::HubError::NotConnected(id) => {
                Self::BadRequest(format!("worker {id} is not connected; ask again once it is"))
            }
            crate::hub::HubError::CannotRenew(id) => Self::BadRequest(format!(
                "worker {id} runs a version that cannot renew its certificate: update it, or revoke it and enroll it again"
            )),
            crate::hub::HubError::Store(e) => e.into(),
        }
    }
}

pub(crate) fn eq_constant_time(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub(crate) fn cookie_value(headers: &HeaderMap) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == COOKIE && !v.is_empty()).then(|| v.to_owned())
    })
}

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
async fn project_view(st: &PanelState, principal: &Principal, id: &str) -> Result<Option<Value>, ApiError> {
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

async fn security_headers(req: axum::extract::Request, next: middleware::Next) -> Response {
    let api = req.uri().path().starts_with("/api/");
    // Only what is read: the answer to a change may hold a token, and whoever makes a browser ask
    // again and again must not learn it from how well it packs.
    let packs = api && req.method() == axum::http::Method::GET && packed::accepted(req.headers());
    let mut resp = next.run(req).await;
    if packs {
        resp = packed::answer(resp).await;
    }
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data:; connect-src 'self'; \
             frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        ),
    );
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::HeaderName::from_static("cross-origin-opener-policy"), HeaderValue::from_static("same-origin"));
    // Browsers ignore it over plain HTTP, so it is safe to send behind a proxy too.
    h.insert(header::STRICT_TRANSPORT_SECURITY, HeaderValue::from_static("max-age=31536000"));
    // Authenticated API answers (and the login answer) hold tokens and live state: never cache
    // them. The embedded files keep their ETag revalidation from `assets::response`, and a
    // picture, which never changes, says itself how long its reader may keep it.
    if api && !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        h.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    }
    resp
}

/// Whether a browser's `Origin` is the panel's own: its host and port match the `Host` the
/// request was sent to. A proxy in front of the panel must pass `Host` through.
pub(crate) fn same_origin(headers: &HeaderMap) -> bool {
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let (Some(origin), Some(host)) = (header(header::ORIGIN), header(header::HOST)) else { return false };
    same_origin_str(origin, host)
}

/// Same check for an already-extracted origin string (used for `Referer`).
pub(crate) fn same_origin_with_origin(origin: &str, headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else { return false };
    same_origin_str(origin, host)
}

fn same_origin_str(origin: &str, host: &str) -> bool {
    // Plain HTTP only for a panel on this machine: elsewhere the browser reaches the panel over
    // HTTPS (its own TLS or a proxy's), and a page on `http://` of the same host is not it.
    let loopback = |h: &str| {
        let name =
            h.rsplit_once(':').map_or(h, |(n, port)| if port.bytes().all(|b| b.is_ascii_digit()) { n } else { h });
        matches!(name, "localhost" | "127.0.0.1" | "[::1]")
    };
    let (authority, default_port) = if let Some(a) = origin.strip_prefix("https://") {
        (a, ":443")
    } else if let Some(a) = origin.strip_prefix("http://")
        && loopback(&host.to_ascii_lowercase())
    {
        (a, ":80")
    } else {
        return false;
    };
    let bare = |s: &str| {
        let s = s.to_ascii_lowercase();
        s.strip_suffix(default_port).map_or_else(|| s.clone(), str::to_owned)
    };
    bare(authority) == bare(host)
}

/// The panel's routes.
pub fn router(state: PanelState) -> Router {
    let mut r = Router::new();
    for page in assets::PAGES {
        r = r.route(page, get(page_shell));
    }
    r = r
        .route("/p/{project}", get(page_shell))
        .route("/p/{project}/", get(page_shell))
        .route("/p/{project}/{*page}", get(page_shell))
        .route("/invite", get(|h: HeaderMap| async move { assets::response(&assets::INDEX_HTML, &h) }))
        .route("/invite/{*token}", get(|h: HeaderMap| async move { assets::response(&assets::INDEX_HTML, &h) }));
    r.route("/login", get(|h: HeaderMap| async move { assets::response(&assets::LOGIN_HTML, &h) }))
        .route("/favicon.svg", get(|h: HeaderMap| async move { assets::response(&assets::FAVICON, &h) }))
        .route("/assets/{*file}", get(asset))
        .route("/api/health", get(|| async { Json(json!({"ok": true, "version": env!("CARGO_PKG_VERSION")})) }))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/overview", get(overview))
        .route("/api/live", get(live))
        .route("/api/workers", get(workers))
        .route("/api/workers/{id}/exec", post(exec))
        .route("/api/workers/{id}/drain", post(drain))
        .route("/api/workers/{id}/doctor", post(doctor_worker))
        .route("/api/workers/{id}/repair", post(repair_worker))
        .route("/api/workers/{id}/undrain", post(undrain_worker))
        .route("/api/workers/{id}/operations", get(worker_operations))
        .route("/api/workers/{id}/revoke", post(revoke_worker))
        .route("/api/workers/{id}/rekey", post(rekey_worker))
        .route("/api/updates", get(updates).post(start_update))
        .route("/api/updates/stop", post(stop_update))
        .route("/api/execs", get(execs))
        .route("/api/execs/{id}", get(exec_one))
        .route("/api/tokens", get(tokens).post(create_token))
        .route("/api/tokens/{id}", axum::routing::delete(revoke_token))
        .route("/api/run/pause", post(pause_run))
        .route("/api/repo/import", post(import_repo))
        .route("/api/events", get(events))
        .route("/api/auth/me", get(auth_me))
        .route("/api/auth/password", post(auth_password))
        .route("/api/users", get(list_users).post(create_user))
        .route("/api/users/invitations", get(list_user_invitations).post(create_user_invitation))
        .route("/api/users/{id}", patch(update_user))
        .route("/api/users/{id}/disable", post(disable_user))
        .route("/api/users/{id}/enable", post(enable_user))
        .route("/api/users/{id}/reset-password", post(reset_user_password))
        .route("/api/users/{id}/sessions", get(list_user_sessions).delete(revoke_user_sessions))
        .route("/api/audit", get(global_audit))
        .route("/api/invitations/accept", post(accept_invitation))
        .route("/api/invitations/{id}", delete(revoke_invitation))
        .route("/api/projects", get(list_projects).post(create_project))
        .route("/api/projects/{project}", get(get_project).patch(patch_project))
        .route("/api/projects/{project}/start", post(start_project))
        .route("/api/projects/{project}/pause", post(pause_project))
        .route("/api/projects/{project}/run/new", post(run_new_project))
        .route("/api/projects/{project}/archive", post(archive_project))
        .route("/api/projects/{project}/unarchive", post(unarchive_project))
        .route("/api/projects/{project}/delete", post(delete_project))
        .route("/api/projects/{project}/import", post(import_repo))
        .route("/api/projects/{project}/repo/import", post(import_repo))
        .route("/api/projects/{project}/overview", get(overview))
        .route("/api/projects/{project}/run/pause", post(pause_run))
        .route("/api/projects/{project}/gate/parallel", post(set_gate_parallel))
        .route("/api/projects/{project}/members", get(project_members).post(add_project_member))
        .route("/api/projects/{project}/members/{user}", patch(update_project_member).delete(remove_project_member))
        .route("/api/projects/{project}/invitations", get(project_invitations).post(create_project_invitation))
        .route("/api/projects/{project}/audit", get(project_audit))
        .merge(crate::run::api::routes())
        .merge(crate::run::window::routes())
        .merge(crate::pages::routes())
        .layer(middleware::from_fn(security_headers))
        .layer(Extension(Arc::new(OverviewCache::default())))
        .with_state(state)
}

async fn page_shell(
    State(st): State<PanelState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    match Principal::load(&st, &headers, &extensions).await {
        Ok(_) => return assets::response(&assets::INDEX_HTML, &headers),
        Err(ApiError::Unauthorized) => {}
        Err(e) => return e.into_response(),
    }
    let back = uri.path_and_query().map_or("/", axum::http::uri::PathAndQuery::as_str);
    if back == "/" { Redirect::to("/login") } else { Redirect::to(&format!("/login?next={}", percent_encode(back))) }
        .into_response()
}

/// Encodes everything but unreserved characters, for a query value.
fn percent_encode(s: &str) -> String {
    use std::fmt::Write as _;
    s.bytes().fold(String::with_capacity(s.len()), |mut out, b| {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        out
    })
}

#[derive(Deserialize)]
struct AssetQuery {
    v: Option<String>,
}

async fn asset(Path(file): Path<String>, Query(q): Query<AssetQuery>, headers: HeaderMap) -> Response {
    match assets::find(&file) {
        Some(a) => assets::version(a, q.v.as_deref(), &headers),
        None => ApiError::NotFound("no such file").into_response(),
    }
}

fn store_bad(err: StoreError) -> ApiError {
    match err {
        StoreError::Refused(message) => ApiError::BadRequest(message.to_owned()),
        other => other.into(),
    }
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

fn login_actor(user: Option<&andaime_store::UserRow>, method: &str, request_id: &str, peer_ip: &str) -> AuditActor {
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
struct LoginBody {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

async fn login(
    State(st): State<PanelState>,
    Extension(peer): Extension<Peer>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    let ip = peer.addr.ip();
    let peer_ip = ip.to_string();
    let request_id = request_id_of(&headers);
    let user_agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("");
    let audit = AuditActor::anonymous(&request_id, &peer_ip);
    match (body.token, body.username, body.password) {
        (Some(token), None, None) => {
            if !eq_constant_time(token.trim(), &st.owner_token) {
                if let Err(wait) = st.login_gate.fail(ip, Instant::now()) {
                    record_audit(&st, &audit, "auth.login", None, "owner", AuditOutcome::Failed, "rate limited").await;
                    return ApiError::TooManyAttempts(wait).into_response();
                }
                record_audit(&st, &audit, "auth.login", None, "owner", AuditOutcome::Failed, "method=token").await;
                tracing::warn!(%ip, "failed panel sign-in");
                return (StatusCode::UNAUTHORIZED, Json(json!({"error": "That is not the owner token."})))
                    .into_response();
            }
            let Ok(owner) = st.store.user_by_id("owner").await else { return ApiError::Internal.into_response() };
            let Some(owner) = owner.filter(|u| u.status == UserStatus::Active) else {
                return ApiError::Unauthorized.into_response();
            };
            let cookie = match issue_session(&st, "owner", "token", "token", &request_id, user_agent).await {
                Ok(cookie) => cookie,
                Err(e) => return e.into_response(),
            };
            let _ = st.store.update_last_login("owner").await;
            record_audit(
                &st,
                &login_actor(Some(&owner), "token", &request_id, &peer_ip),
                "auth.login",
                None,
                "owner",
                AuditOutcome::Ok,
                "method=token",
            )
            .await;
            tracing::info!(addr = %peer.addr, "panel sign-in");
            let mut r = Json(json!({"ok": true, "user": user_json(&owner)})).into_response();
            match session_cookie(&st, &cookie) {
                Ok(v) => {
                    r.headers_mut().insert(header::SET_COOKIE, v);
                    r
                }
                Err(e) => e.into_response(),
            }
        }
        (None, Some(username), Some(password)) => {
            let generic = || (StatusCode::UNAUTHORIZED, Json(json!({"error": "Wrong credentials."}))).into_response();
            if password.len() > password::MAX_BYTES || username.len() > 128 {
                if let Err(wait) = st.login_gate.fail(ip, Instant::now()) {
                    return ApiError::TooManyAttempts(wait).into_response();
                }
                record_audit(&st, &audit, "auth.login", None, "", AuditOutcome::Failed, "method=password").await;
                return generic();
            }
            let now = Instant::now();
            if let Err(wait) = st.login_gate.check(ip, now) {
                return ApiError::TooManyAttempts(wait).into_response();
            }
            if let Err(wait) = st.login_gate.check_account(&username, now) {
                return ApiError::TooManyAttempts(wait).into_response();
            }
            let user = st.store.user_by_username(&username).await.unwrap_or(None);
            let active = user.as_ref().filter(|u| u.status == UserStatus::Active);
            let stored = match active {
                Some(u) => st.store.password_hash(&u.id).await.unwrap_or(None),
                None => None,
            };
            let verified = match &stored {
                Some(row) => password::verify_password(&password, &row.phc).await,
                None => password::verify_dummy(&password).await.map(|()| false),
            };
            let ok = match verified {
                Ok(true) => active.is_some(),
                Ok(false) => false,
                Err(password::PasswordError::Busy) => {
                    return ApiError::TooManyAttempts(Duration::from_secs(1)).into_response();
                }
                Err(password::PasswordError::Internal) => return ApiError::Internal.into_response(),
            };
            let Some(user) = active.cloned() else {
                let _ = st.login_gate.fail(ip, now);
                st.login_gate.failed_account(&username, now);
                record_audit(&st, &audit, "auth.login", None, "", AuditOutcome::Failed, "method=password").await;
                return generic();
            };
            if !ok {
                if let Err(wait) = st.login_gate.fail(ip, now) {
                    return ApiError::TooManyAttempts(wait).into_response();
                }
                st.login_gate.failed_account(&username, now);
                record_audit(&st, &audit, "auth.login", None, &user.id, AuditOutcome::Failed, "method=password").await;
                return generic();
            }
            st.login_gate.reset_account(&username);
            let cookie = match issue_session(&st, &user.id, "password", "password", &request_id, user_agent).await {
                Ok(cookie) => cookie,
                Err(e) => return e.into_response(),
            };
            let _ = st.store.update_last_login(&user.id).await;
            record_audit(
                &st,
                &login_actor(Some(&user), "password", &request_id, &peer_ip),
                "auth.login",
                None,
                &user.id,
                AuditOutcome::Ok,
                "method=password",
            )
            .await;
            tracing::info!(addr = %peer.addr, user = %user.id, "panel sign-in");
            let mut r = Json(json!({"ok": true, "user": user_json(&user)})).into_response();
            match session_cookie(&st, &cookie) {
                Ok(v) => {
                    r.headers_mut().insert(header::SET_COOKIE, v);
                    r
                }
                Err(e) => e.into_response(),
            }
        }
        _ => ApiError::BadRequest("send either a token, or a username and password".into()).into_response(),
    }
}

async fn logout(State(st): State<PanelState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let principal = Principal::load(&st, &headers, &Extensions::new()).await.ok();
    if let Some(c) = cookie_value(&headers) {
        let _ = st.store.delete_session(&c).await;
    }
    if let Some(p) = &principal {
        record_audit(&st, &AuditActor::from_principal(p), "auth.logout", None, &p.user_id, AuditOutcome::Ok, "").await;
    }
    let mut r = Json(json!({"ok": true})).into_response();
    r.headers_mut().insert(header::SET_COOKIE, clear_cookie(&st));
    Ok(r)
}

async fn auth_me(
    State(st): State<PanelState>,
    PrincipalExtractor(principal): PrincipalExtractor,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(me_data(&st, &principal).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordBody {
    #[serde(default)]
    current_password: Option<String>,
    new_password: String,
}

async fn auth_password(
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

async fn list_users(State(st): State<PanelState>, _: Auth<SystemUsersRead>) -> Result<Json<Value>, ApiError> {
    let users = st.store.list_users().await?;
    Ok(Json(json!(users.iter().map(user_json).collect::<Vec<_>>())))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateUserBody {
    username: String,
    display_name: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    global_role: Option<GlobalRole>,
}

async fn create_user(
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
struct UpdateUserBody {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    global_role: Option<GlobalRole>,
}

async fn update_user(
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

async fn disable_user(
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

async fn enable_user(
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
struct ResetPasswordBody {
    password: String,
}

async fn reset_user_password(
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

async fn list_user_sessions(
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

async fn revoke_user_sessions(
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvitationBody {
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

async fn list_user_invitations(
    State(st): State<PanelState>,
    _: Auth<SystemInvitationsManage>,
) -> Result<Json<Value>, ApiError> {
    let rows: Vec<InvitationRow> =
        st.store.list_invitations(None).await?.into_iter().filter(|i| i.project_id.is_none()).collect();
    Ok(Json(json!(rows)))
}

async fn create_user_invitation(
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

async fn revoke_invitation(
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptInvitationBody {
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

async fn accept_invitation(
    State(st): State<PanelState>,
    Extension(peer): Extension<Peer>,
    headers: HeaderMap,
    Json(body): Json<AcceptInvitationBody>,
) -> Result<Json<Value>, ApiError> {
    let request_id = request_id_of(&headers);
    let peer_ip = peer.addr.ip().to_string();
    let anonymous = AuditActor::anonymous(&request_id, &peer_ip);
    let invalid = || ApiError::BadRequest("that invitation cannot be accepted".into());
    let token = body.token.trim();
    if token.is_empty() {
        return Err(invalid());
    }
    let token_hash = andaime_store::hash_secret(token);
    let Some(invitation) = st.store.invitation_by_hash(&token_hash).await? else {
        return Err(invalid());
    };
    let now_ms = andaime_store::now_ms();
    if invitation.accepted_at.is_some() || invitation.revoked_at.is_some() || invitation.expires_at <= now_ms {
        return Err(invalid());
    }
    let existing = match Principal::load(&st, &headers, &Extensions::new()).await {
        Ok(p) => Some(p),
        Err(ApiError::Unauthorized) => None,
        Err(e) => return Err(e),
    };
    if let Some(principal) = &existing {
        check_csrf(principal, &Method::POST, &headers)?;
    }
    let (user, created) = if let Some(principal) = existing.as_ref() {
        if let Some(target) = &invitation.target_username
            && target != &principal.username
        {
            return Err(invalid());
        }
        (principal.user_id.clone(), false)
    } else {
        let username = body.username.clone().ok_or_else(invalid)?;
        let display_name = body.display_name.clone().unwrap_or_else(|| username.clone());
        let pw = body.password.as_deref().ok_or_else(invalid)?;
        validate_password(&username, pw).map_err(ApiError::BadRequest)?;
        if let Some(target) = &invitation.target_username
            && target != &username.trim().to_ascii_lowercase()
        {
            return Err(invalid());
        }
        let now = Instant::now();
        if let Err(wait) = st.login_gate.check(peer.addr.ip(), now) {
            return Err(ApiError::TooManyAttempts(wait));
        }
        let hashed = password::hash_password(pw).await?;
        let id = ulid::Ulid::new().to_string().to_ascii_lowercase();
        let created = st
            .store
            .create_user(NewUser {
                id: &id,
                username: &username,
                display_name: display_name.trim(),
                email: body.email.as_deref().or(invitation.email.as_deref()),
                global_role: GlobalRole::Member,
                metadata: "{}",
            })
            .await
            .map_err(|_| invalid())?;
        st.store.set_password_hash(&created.id, &hashed.phc, hashed.algorithm, &hashed.params).await?;
        (created.id, true)
    };
    let outcome = st.store.accept_invitation(&token_hash, &user).await.map_err(store_bad)?;
    let InvitationOutcome::Accepted(accepted) = outcome else {
        if created {
            let _ = st.store.disable_user(&user).await;
            let _ = st.store.revoke_user_sessions(&user).await;
        }
        let _ = st.login_gate.fail(peer.addr.ip(), Instant::now());
        record_audit(
            &st,
            &anonymous,
            "invitation.accept",
            invitation.project_id.as_deref(),
            &invitation.id,
            AuditOutcome::Denied,
            "",
        )
        .await;
        return Err(invalid());
    };
    let user_row = st.store.user_by_id(&user).await?.ok_or(ApiError::Internal)?;
    let actor = existing
        .as_ref()
        .map_or_else(|| login_actor(Some(&user_row), "invitation", &request_id, &peer_ip), AuditActor::from_principal);
    record_audit(
        &st,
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
    Ok(Json(json!({"ok": true, "user": user_json(&user_row), "invitation": accepted})))
}

#[derive(Deserialize, Default)]
struct AuditQuery {
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    before: Option<i64>,
    #[serde(default)]
    limit: u32,
}

async fn global_audit(
    State(st): State<PanelState>,
    _: Auth<SystemAuditRead>,
    Query(q): Query<AuditQuery>,
) -> Result<Json<Value>, ApiError> {
    let rows = st
        .store
        .audit_filtered(andaime_store::AuditFilter {
            project_id: q.project.as_deref(),
            actor_user_id: q.actor.as_deref(),
            action: q.action.as_deref(),
            before_id: q.before,
            limit: q.limit,
        })
        .await?;
    Ok(Json(json!(rows)))
}

async fn project_audit(
    State(st): State<PanelState>,
    auth: Auth<ProjectAuditRead>,
    Query(q): Query<AuditQuery>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    let rows = st
        .store
        .audit_filtered(andaime_store::AuditFilter {
            project_id: Some(project),
            actor_user_id: q.actor.as_deref(),
            action: q.action.as_deref(),
            before_id: q.before,
            limit: q.limit,
        })
        .await?;
    Ok(Json(json!(rows)))
}

async fn project_members(
    State(st): State<PanelState>,
    auth: Auth<ProjectMembersRead>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    Ok(Json(project_members_data(&st, project).await?))
}

async fn ensure_project_exists(st: &PanelState, project: &str) -> Result<(), ApiError> {
    if !st.projects.contains(project) && st.store.project(project).await?.is_none() {
        return Err(ApiError::NotFound("no such project"));
    }
    Ok(())
}

fn check_member_escalation(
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
struct AddMemberBody {
    user_id: String,
    role: ProjectRole,
}

async fn add_project_member(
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
struct UpdateMemberBody {
    role: ProjectRole,
}

async fn update_project_member(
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

async fn remove_project_member(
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

async fn project_invitations(
    State(st): State<PanelState>,
    auth: Auth<ProjectMembersRead>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    let rows = st.store.list_invitations(Some(project)).await?;
    Ok(Json(json!(rows)))
}

async fn create_project_invitation(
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

/// How the owner's sign-in reads on the Overview.
fn signed_in(via: Via) -> &'static str {
    match via {
        Via::Bearer => "owner · token (CLI)",
        Via::Cookie => "owner · token",
    }
}

async fn overview_now(st: &PanelState, project: &str, demo_mode: bool, via: Via) -> Result<Overview, ApiError> {
    if demo_mode {
        return Ok(demo());
    }
    let spend = st.projects.model_hub().budget().spend();
    let Some(config) = st.projects.project_config(project) else {
        return Err(ApiError::Conflict(format!("project `{project}` has a configuration error")));
    };
    let mut overview = st.overview.snapshot_for(&config, signed_in(via), spend.clone()).await?;
    overview.results = st.overview.results.stamp(&st.repos, project).await.unwrap_or_else(|e| {
        tracing::warn!(%project, error = %e, "could not look for the project's own numbers");
        None
    });
    Ok(overview.with_spend(spend))
}

/// The Overview as this caller may see it: a project's member gets neither the machine's events
/// nor what its accounts spend.
pub(crate) async fn overview_for(
    st: &PanelState,
    project: &str,
    demo_mode: bool,
    principal: &Principal,
) -> Result<Overview, ApiError> {
    let whole = overview_now(st, project, demo_mode, principal.via).await?;
    Ok(whole.seen_by(|p| global_role_grants(principal.global_role, p)))
}

/// Each project's Overview as last built, shared by its live sockets: ten open tabs cost one
/// build, not ten.
#[derive(Default)]
struct OverviewCache {
    projects: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Option<BuiltOverview>>>>>,
}

struct BuiltOverview {
    /// When its build began: a change seen before that is in it.
    at: Instant,
    data: Overview,
}

impl OverviewCache {
    /// The Overview for a caller signed in by `via` as `role`, and when its build began: the last one built
    /// if it is younger than `life` and not older than `since`. One caller builds, the others wait
    /// for its copy.
    async fn get(
        &self,
        st: &PanelState,
        project: &str,
        demo_mode: bool,
        (via, role): (Via, GlobalRole),
        since: Option<Instant>,
        life: Duration,
    ) -> Result<(Instant, Overview), ApiError> {
        if demo_mode {
            return Ok((Instant::now(), demo()));
        }
        let slot = {
            let mut projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(projects.entry(project.to_owned()).or_default())
        };
        let mut last = slot.lock().await;
        let built = match last.take() {
            Some(b) if b.at.elapsed() < life && since.is_none_or(|s| s <= b.at) => b,
            _ => {
                let at = Instant::now();
                BuiltOverview { at, data: overview_now(st, project, false, via).await? }
            }
        };
        let built = last.insert(built);
        let mut data = built.data.clone();
        // All that differs between two callers: how they signed in, and what they may see.
        data.controller.signed_in = signed_in(via);
        Ok((built.at, data.seen_by(|p| global_role_grants(role, p))))
    }
}

/// When a live socket pushes the Overview. A question for the owner or a change of the run goes
/// out as soon as [`LIVE_MIN_GAP`] allows. The rest (a heartbeat, a call that ended, an agent's
/// state: many a second in a busy run) waits for the next push, [`LIVE_SLOW_GAP`] after the last.
/// While nobody sees the panel, all of it waits for [`LIVE_HIDDEN_GAP`].
struct OverviewPushes {
    hidden: bool,
    dirty: bool,
    next: Instant,
    /// Nothing goes out before this.
    soonest: Instant,
    /// The last change seen: a copy built before it leaves the Overview dirty.
    changed: Option<Instant>,
    /// The last change that does not wait: the next copy must show it.
    urgent: Option<Instant>,
}

impl OverviewPushes {
    /// The first push is due at once.
    fn new(now: Instant, hidden: bool) -> Self {
        Self { hidden, dirty: true, next: now, soonest: now, changed: None, urgent: None }
    }

    /// Nobody sees the panel any more, or somebody does: that one is brought up to date at once.
    fn set_hidden(&mut self, now: Instant, hidden: bool) {
        self.hidden = hidden;
        self.dirty |= !hidden;
        self.next = if hidden { now + LIVE_HIDDEN_GAP } else { now };
    }

    fn life(&self) -> Duration {
        if self.hidden { HIDDEN_OVERVIEW_LIFE } else { OVERVIEW_LIFE }
    }

    fn change(&mut self, now: Instant) {
        self.dirty = true;
        self.changed = Some(now);
    }

    fn urgent(&mut self, now: Instant) {
        self.change(now);
        self.urgent = Some(now);
        if !self.hidden {
            self.next = self.next.min(self.soonest);
        }
    }

    fn due(&self, now: Instant) -> bool {
        self.dirty && now >= self.next
    }

    /// The copy whose build began at `built` went out, or none could be built: then it is tried
    /// again.
    fn pushed(&mut self, now: Instant, built: Option<Instant>) {
        self.dirty = built.is_none_or(|at| self.changed.is_some_and(|c| c > at));
        if built.is_some() {
            self.urgent = None;
        }
        self.next = now + if self.hidden { LIVE_HIDDEN_GAP } else { LIVE_SLOW_GAP };
        self.soonest = now + LIVE_MIN_GAP;
    }
}

async fn overview(
    State(st): State<PanelState>,
    auth: Auth<ProjectRead>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Overview>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    Ok(Json(overview_for(&st, project, q.demo.is_some(), &auth.principal).await?))
}

fn page_permission(page: crate::pages::Page) -> Permission {
    match page {
        crate::pages::Page::Fleet => Permission::SystemFleetRead,
        crate::pages::Page::Providers => Permission::SystemProvidersRead,
        crate::pages::Page::Network => Permission::SystemSettingsRead,
        crate::pages::Page::Improve => Permission::SystemPlaybooksRead,
        crate::pages::Page::Settings => Permission::SystemSettingsRead,
    }
}

fn run_page_permission(page: crate::run::api::WatchPage) -> Permission {
    match page {
        crate::run::api::WatchPage::Overview => Permission::ProjectRead,
        crate::run::api::WatchPage::Agents => Permission::AgentRead,
        crate::run::api::WatchPage::Tasks => Permission::TaskRead,
    }
}

async fn close_auth(socket: &mut LiveSocket) {
    socket.close(Some(CloseFrame { code: crate::auth::WS_AUTH_CLOSE, reason: "sign in again".into() })).await;
}

#[derive(Deserialize)]
struct LiveQuery {
    demo: Option<String>,
    /// The panel reads packed messages and an Overview's changes, see [`LiveSocket`].
    small: Option<String>,
}

async fn live(
    State(st): State<PanelState>,
    PrincipalExtractor(principal): PrincipalExtractor,
    Query(q): Query<LiveQuery>,
    Extension(hold): Extension<crate::serve::Hold>,
    Extension(overviews): Extension<Arc<OverviewCache>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    // A browser cannot add the request header to a WebSocket upgrade, so a cookie sign-in
    // proves itself with the Origin instead: another site's page gets nothing.
    if principal.via == Via::Cookie && !same_origin(&headers) {
        tracing::warn!(origin = ?headers.get(header::ORIGIN), "refused a live socket from another origin");
        return ApiError::Forbidden("the live socket is only for the panel's own pages").into_response();
    }
    let demo_mode = q.demo.is_some();
    ws.on_upgrade(move |socket| async move {
        live_loop(st, overviews, LiveSocket::new(socket, q.small.is_some()), demo_mode, principal).await;
        drop(hold);
    })
}

fn auth_signature(principal: &Principal) -> String {
    format!("{}|{}|{:?}|{}", principal.user_id, principal.global_role, principal.memberships, principal.via.as_str())
}

/// The projects list and who is signed in, still to be sent to a live socket. When the store
/// fails nothing goes out, so the panel keeps what it has, and the next try is a moment later.
struct Lists {
    projects: bool,
    me: bool,
    next: Instant,
}

impl Lists {
    fn due(&self) -> bool {
        (self.projects || self.me) && Instant::now() >= self.next
    }

    /// Sends what is still to be sent. `false`: the socket is gone.
    async fn send(&mut self, st: &PanelState, socket: &mut LiveSocket, principal: &Principal) -> bool {
        if self.projects {
            match projects_data(st, principal).await {
                Ok(data) => {
                    if !socket.text(json!({"type": "projects", "data": data}).to_string()).await {
                        return false;
                    }
                    self.projects = false;
                }
                Err(e) => tracing::warn!(error = ?e, "could not build the projects list"),
            }
        }
        if self.me {
            match me_data(st, principal).await {
                Ok(data) => {
                    if !socket.text(json!({"type": "me", "data": data}).to_string()).await {
                        return false;
                    }
                    self.me = false;
                }
                Err(e) => tracing::warn!(error = ?e, "could not build the principal"),
            }
        }
        self.next = Instant::now() + LIVE_SLOW_GAP;
        true
    }
}

/// The live message for a project the socket cannot follow: it is gone, or not this user's.
#[must_use]
pub fn watch_error_frame(project: &str, error: &str, status: u16) -> String {
    json!({"type": "watch_error", "project": project, "error": error, "status": status}).to_string()
}

/// The live message for a page that could not be built, or the agent or task open on it
/// (`detail`). The page says so until its next good message.
#[must_use]
pub fn page_error_frame(project: &str, page: &str, detail: Option<&str>, error: &str, status: u16) -> String {
    json!({"type": "page_error", "project": project, "page": page, "detail": detail, "error": error, "status": status})
        .to_string()
}

fn response_error_frame(id: &str, project: &str, error: &str, status: u16) -> String {
    json!({"type": "response", "id": id, "project": project, "ok": false, "error": error, "status": status}).to_string()
}

fn subscription_error_text(id: &str, project: &str, error: &str, status: u16) -> String {
    json!({"type": "subscription_error", "id": id, "project": project, "error": error, "status": status}).to_string()
}

/// The project a message is about: the one it names, or the one the socket follows. Before the first
/// project there is none, and what needs none (who is signed in, the machines) is answered all the same:
/// what needs one looks for it itself.
fn frame_project(
    st: &PanelState,
    principal: &Principal,
    requested: Option<&str>,
    selected: &str,
) -> Result<String, ApiError> {
    let target = requested.map_or_else(|| selected.to_owned(), str::to_owned);
    if !st.projects.contains(&target) && !(requested.is_none() && st.projects.ids().is_empty()) {
        return Err(ApiError::NotFound("no such project"));
    }
    if requested.is_some() {
        authorize(principal, Permission::ProjectRead, Some(&target))?;
    }
    Ok(target)
}

/// Says that the socket is there, when there is nothing else to say. The panel ignores what it does
/// not know, this too: that something came is the message.
const ALIVE: &str = r#"{"type":"alive"}"#;
/// The answer to a `ping`.
const PONG: &str = r#"{"type":"pong"}"#;

/// Pushes the Overview (see [`OverviewPushes`]; at least every `live_every`), the projects list
/// when project lifecycle/config changes, the watched run page or one of the five pages, and
/// multiplexes window subscriptions and read requests. Every message a client can send only
/// reads, so the sign-in is checked every [`AUTH_EVERY`] and not with each of them: what changes
/// something goes over HTTP, which checks it with each request.
///
/// A panel that says nobody sees it keeps its socket, and with it its place in every page and
/// window: it gets the Overview and its page every [`LIVE_HIDDEN_GAP`] at most, and nothing for its
/// windows, until it is seen again. Then all that changed goes out at once.
async fn live_loop(
    st: PanelState,
    overviews: Arc<OverviewCache>,
    mut socket: LiveSocket,
    demo_mode: bool,
    mut principal: Principal,
) {
    let mut events = st.hub.subscribe();
    let mut project_changes = st.projects.subscribe_changes();
    let mut tick = tokio::time::interval(st.live_every);
    let mut auth_tick = tokio::time::interval(AUTH_EVERY);
    auth_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut hidden = false;
    let mut alive_tick = tokio::time::interval(HIDDEN_ALIVE);
    alive_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut overview = OverviewPushes::new(Instant::now(), hidden);
    // The Agents and Tasks pages: what the panel watches, pushed after run events (at most
    // every `WatchPage::gap`), and only the messages that differ from the last round's.
    let mut run_events = Some(st.projects.subscribe_events());
    let mut selected = default_project(&st);
    let mut watch = crate::run::api::Watch::default();
    let mut page_dirty = false;
    let mut next_page_push = Instant::now();
    let mut sent: Vec<String> = Vec::new();
    // The Fleet, Providers, Network, Playbooks and Settings pages.
    let mut pages = crate::pages::live::Watcher::new(&st, demo_mode, &selected);
    let mut watched_global: Option<crate::pages::Page> = None;
    // "All work", which shows no single project.
    let mut all = crate::pages::all::Feed::new(demo_mode);
    // Floating windows and read requests multiplexed on this same socket.
    let mut subscriptions = live_rpc::Subscriptions::new();
    let mut subs_tick = tokio::time::interval(Duration::from_millis(250));
    subs_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut auth_sig = auth_signature(&principal);
    // The projects list goes out once on connect and again on lifecycle/config changes.
    let mut lists = Lists { projects: true, me: false, next: Instant::now() };
    let recheck = |p: &Principal,
                   selected: &str,
                   watch: &mut crate::run::api::Watch,
                   watched: &mut Option<crate::pages::Page>,
                   pages: &mut crate::pages::live::Watcher| {
        if let Some(page) = *watched
            && authorize(p, page_permission(page), None).is_err()
        {
            *watched = None;
            pages.watch_page("");
        }
        let run_ok = authorize(p, run_page_permission(watch.page), Some(selected)).is_ok();
        if !run_ok {
            *watch = crate::run::api::Watch::default();
            pages.watch_page("");
        }
    };
    loop {
        if lists.due() && !lists.send(&st, &mut socket, &principal).await {
            return;
        }
        if pages.due() {
            let allowed = watched_global.is_some_and(|page| authorize(&principal, page_permission(page), None).is_ok());
            if !allowed {
                watched_global = None;
                pages.watch_page("");
            } else if let Some(text) = pages.message(&st).await
                && !socket.text(text).await
            {
                return;
            }
        }
        if all.due()
            && let Some(text) = all.message(&st, &principal).await
            && !socket.text(text).await
        {
            return;
        }
        if page_dirty && Instant::now() >= next_page_push {
            let watched_ok = authorize(&principal, run_page_permission(watch.page), Some(&selected)).is_ok()
                || (watch.page == crate::run::api::WatchPage::Overview
                    && authorize(&principal, Permission::ProjectRead, Some(&selected)).is_ok());
            page_dirty = false;
            let mut gap = if hidden { LIVE_HIDDEN_GAP } else { watch.page.gap() };
            if watched_ok && st.projects.contains(&selected) {
                let round = crate::run::api::watch_messages(&st, &selected, demo_mode, &watch).await;
                for text in round.frames.iter().filter(|text| !sent.contains(text)) {
                    if !socket.text(text.clone()).await {
                        return;
                    }
                }
                // A message the round did not repeat is forgotten: after an error the same page
                // goes out again, which clears the error.
                sent = round.frames;
                if round.failed {
                    page_dirty = true;
                    gap = gap.max(LIVE_SLOW_GAP);
                }
            }
            next_page_push = Instant::now() + gap;
        }
        if overview.due(Instant::now()) {
            let mut built = Some(Instant::now());
            let alive = if authorize(&principal, Permission::ProjectRead, Some(&selected)).is_ok()
                && st.projects.contains(&selected)
            {
                match overviews
                    .get(
                        &st,
                        &selected,
                        demo_mode,
                        (principal.via, principal.global_role),
                        overview.urgent,
                        overview.life(),
                    )
                    .await
                {
                    Ok((at, data)) => {
                        built = Some(at);
                        socket.overview(&selected, &data).await
                    }
                    Err(e) => {
                        tracing::warn!(error = ?e, "could not build the Overview");
                        built = None;
                        let (status, why) = e.parts();
                        socket.text(page_error_frame(&selected, "overview", None, &why, status.as_u16())).await
                    }
                }
            } else {
                // No project to follow. The panel takes a silent socket for a dead one and would
                // connect again and again; it ignores a type it does not know.
                socket.text(ALIVE.to_owned()).await
            };
            if !alive {
                return;
            }
            overview.pushed(Instant::now(), built);
        }
        tokio::select! {
            changed = project_changes.changed() => {
                if changed.is_err() {
                    return;
                }
                lists.projects = true;
                lists.next = Instant::now();
                pages.set_project(&selected);
                overview.urgent(Instant::now());
                if watched_global.is_none() && watch.page != crate::run::api::WatchPage::Overview {
                    page_dirty = true;
                }
            }
            _ = auth_tick.tick() => match principal.revalidate(&st, !hidden).await {
                Ok(p) => {
                    principal = p;
                    let sig = auth_signature(&principal);
                    if sig != auth_sig {
                        auth_sig = sig;
                        all.person_changed();
                        lists = Lists { projects: true, me: true, next: Instant::now() };
                        if !lists.send(&st, &mut socket, &principal).await {
                            return;
                        }
                        let project_ok = st.projects.contains(&selected)
                            && authorize(&principal, Permission::ProjectRead, Some(&selected)).is_ok();
                        if !project_ok {
                            watch = crate::run::api::Watch::default();
                            watched_global = None;
                            pages.watch_page("");
                            page_dirty = false;
                            if !socket.text(watch_error_frame(&selected, "not allowed", 404)).await {
                                return;
                            }
                        }
                    }
                    recheck(&principal, &selected, &mut watch, &mut watched_global, &mut pages);
                    for frame in subscriptions.revalidate(&st, &principal) {
                        if !socket.text(frame).await {
                            return;
                        }
                    }
                }
                Err(ApiError::Unauthorized) => {
                    close_auth(&mut socket).await;
                    return;
                }
                // The store failed, not the sign-in: the next tick checks again.
                Err(e) => tracing::warn!(error = ?e, "could not check a live socket's sign-in"),
            },
            _ = tick.tick() => overview.dirty = true,
            event = events.recv() => match event {
                // A command's output has no reader in the panel.
                Ok(HubEvent::ExecOutput { .. }) => {}
                Ok(HubEvent::ExecDone { .. } | HubEvent::Workers | HubEvent::Event)
                | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    overview.change(Instant::now());
                    subscriptions.workers_changed();
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            },
            event = crate::run::api::next_event(&mut run_events) => match event {
                Ok((project, ev)) => {
                    if project == selected {
                        page_dirty |= watch.page != crate::run::api::WatchPage::Overview;
                        match ev {
                            crate::run::RunEvent::Desk | crate::run::RunEvent::Run => overview.urgent(Instant::now()),
                            // The Overview's mesh shows every agent's state.
                            crate::run::RunEvent::Agent { .. } => overview.change(Instant::now()),
                            _ => {}
                        }
                    }
                    subscriptions.on_run_event(&project, &ev);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    page_dirty |= watch.page != crate::run::api::WatchPage::Overview;
                    overview.urgent(Instant::now());
                    subscriptions.mark_all_dirty();
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => run_events = None,
            },
            msg = socket.recv() => match msg {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(Message::Text(text))) => {
                    if let Some(msg) = live_rpc::parse_client(&text) {
                        match msg {
                            LiveClientMsg::Watch { project: requested, page, detail } => {
                                let on_all = page == crate::pages::all::PAGE;
                                if on_all || all.is_on() {
                                    all.watch(&st, on_all);
                                    // Beside it only the frame of the panel shows some of the project's Overview.
                                    overview.set_hidden(Instant::now(), hidden || on_all);
                                }
                                let target = match frame_project(&st, &principal, requested.as_deref(), &selected) {
                                    Ok(t) => t,
                                    // The page of all projects needs none of them.
                                    Err(_) if on_all => selected.clone(),
                                    Err(e) => {
                                        let (status, why) = e.parts();
                                        let target = requested.as_deref().unwrap_or(&selected);
                                        if !socket.text(watch_error_frame(target, &why, status.as_u16())).await {
                                            return;
                                        }
                                        continue;
                                    }
                                };
                                if target != selected {
                                    selected = target;
                                    sent.clear();
                                    pages.set_project(&selected);
                                    watch = crate::run::api::Watch::default();
                                    watched_global = None;
                                    pages.watch_page("");
                                    page_dirty = false;
                                    overview = OverviewPushes::new(Instant::now(), hidden || on_all);
                                }
                                if on_all {
                                    watched_global = None;
                                    let _ = pages.watch_page("");
                                    watch = crate::run::api::Watch::default();
                                    sent.clear();
                                    page_dirty = false;
                                } else if let Some(global) = crate::pages::Page::from_name(&page)
                                    && authorize(&principal, page_permission(global), None).is_ok()
                                {
                                    // One of the five pages: the Agents and Tasks pages are not watched.
                                    watched_global = Some(global);
                                    let _ = pages.watch_page(&page);
                                    watch = crate::run::api::Watch::default();
                                    sent.clear();
                                    page_dirty = false;
                                } else if let Some(w) = crate::run::api::Watch::from_parts(&page, detail)
                                    && authorize(&principal, run_page_permission(w.page), Some(&selected)).is_ok()
                                {
                                    watched_global = None;
                                    let _ = pages.watch_page("");
                                    watch = w;
                                    sent.clear();
                                    page_dirty = true;
                                    next_page_push = Instant::now();
                                } else if !page.is_empty() {
                                    // The project is theirs, only this page is not.
                                    let frame = page_error_frame(&selected, &page, None, "not allowed", 403);
                                    if !socket.text(frame).await {
                                        return;
                                    }
                                }
                            }
                            // A window or a request can name another project than the watched one: only a
                            // `watch` changes what the socket follows.
                            LiveClientMsg::Subscribe { project: requested, id, what, target } => {
                                let projected = match frame_project(&st, &principal, requested.as_deref(), &selected) {
                                    Ok(t) => t,
                                    Err(e) => {
                                        let (status, why) = e.parts();
                                        let p = requested.as_deref().unwrap_or(&selected);
                                        let frame = subscription_error_text(&id, p, &why, status.as_u16());
                                        if !socket.text(frame).await {
                                            return;
                                        }
                                        continue;
                                    }
                                };
                                let frame = subscriptions
                                    .subscribe(&st, demo_mode, &principal, &projected, id, &what, target)
                                    .await;
                                if !socket.text(frame).await {
                                    return;
                                }
                            }
                            LiveClientMsg::Unsubscribe { project: _, id } => subscriptions.unsubscribe(&id),
                            LiveClientMsg::Visible { on } if on != hidden => {}
                            LiveClientMsg::Visible { on } => {
                                hidden = !on;
                                let now = Instant::now();
                                alive_tick.reset();
                                overview.set_hidden(now, hidden || all.is_on());
                                pages.set_hidden(hidden);
                                all.set_hidden(hidden);
                                if hidden {
                                    next_page_push = now + LIVE_HIDDEN_GAP;
                                } else {
                                    next_page_push = now;
                                    page_dirty |= watch.page != crate::run::api::WatchPage::Overview;
                                }
                            }
                            LiveClientMsg::Ping => {
                                if !socket.text(PONG.to_owned()).await {
                                    return;
                                }
                            }
                            LiveClientMsg::Request { project: requested, id, op, args } => {
                                let projected = match frame_project(&st, &principal, requested.as_deref(), &selected) {
                                    Ok(t) => t,
                                    Err(e) => {
                                        let (status, why) = e.parts();
                                        let p = requested.as_deref().unwrap_or(&selected);
                                        let frame = response_error_frame(&id, p, &why, status.as_u16());
                                        if !socket.text(frame).await {
                                            return;
                                        }
                                        continue;
                                    }
                                };
                                let frame =
                                    live_rpc::request_frame_for(&st, demo_mode, &principal, &projected, &id, &op, &args)
                                        .await;
                                if !socket.text(frame).await {
                                    return;
                                }
                            }
                        }
                    }
                }
                Some(Ok(_)) => {}
            },
            _ = alive_tick.tick(), if hidden => {
                if !socket.text(ALIVE.to_owned()).await {
                    return;
                }
            }
            // A thinking agent's text and a tool's pictures wait until somebody sees them.
            _ = subs_tick.tick(), if !hidden && !subscriptions.is_empty() => {
                for frame in subscriptions.refresh_due(&st, demo_mode, &principal, Instant::now()).await {
                    if !socket.text(frame).await {
                        return;
                    }
                }
            }
            () = tokio::time::sleep_until(lists.next), if lists.projects || lists.me => {}
            () = tokio::time::sleep_until(overview.next), if overview.dirty => {}
            () = tokio::time::sleep_until(next_page_push), if page_dirty => {}
            () = pages.wait() => {}
            () = all.wait() => {}
            () = st.shutdown.cancelled() => {
                socket.close(None).await;
                return;
            }
        }
    }
}

async fn workers(
    State(st): State<PanelState>,
    _: Auth<SystemFleetRead>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    if q.demo.is_some() {
        return Ok(Json(crate::pages::demo_workers()?));
    }
    let enrolled = st.store.list_workers().await?;
    Ok(Json(json!({"enrolled": enrolled, "live": st.hub.live_workers()})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecBody {
    tool: String,
    #[serde(default)]
    input: Option<Value>,
    cwd: Option<String>,
    timeout_secs: Option<u32>,
    #[serde(default)]
    wait: bool,
}

async fn exec(
    State(st): State<PanelState>,
    auth: Auth<SystemFleetManage>,
    Path(worker_id): Path<String>,
    Json(b): Json<ExecBody>,
) -> Result<Response, ApiError> {
    let tool = b.tool.trim();
    if tool.is_empty() || tool.len() > 64 {
        return Err(ApiError::BadRequest("name a tool".into()));
    }
    let input = b.input.unwrap_or_else(|| json!({}));
    if !input.is_object() {
        return Err(ApiError::BadRequest("input must be a JSON object".into()));
    }
    let timeout_secs = b.timeout_secs.unwrap_or(120).clamp(1, 86_400);
    let new = NewExec {
        id: None,
        worker_id: worker_id.clone(),
        tool: tool.to_owned(),
        input,
        cwd: b.cwd,
        timeout_secs,
        requested_by: auth.principal.user_id.clone(),
    };
    let row = st.hub.exec(new).await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "worker.exec",
        None,
        &worker_id,
        AuditOutcome::Ok,
        &format!("tool={tool} exec={}", row.id),
    )
    .await;
    if !b.wait {
        return Ok((StatusCode::ACCEPTED, Json(row)).into_response());
    }
    let wait = Duration::from_secs(u64::from(timeout_secs) + 15);
    Ok(match st.hub.wait_exec(&row.id, wait).await? {
        Some(done) => Json(done).into_response(),
        None => (StatusCode::ACCEPTED, Json(st.store.exec(&row.id).await?.unwrap_or(row))).into_response(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DrainBody {
    on: bool,
}

async fn drain(
    State(st): State<PanelState>,
    auth: Auth<SystemFleetManage>,
    Path(id): Path<String>,
    Json(b): Json<DrainBody>,
) -> Result<Json<Value>, ApiError> {
    let connected = st.hub.drain(&id, b.on).await?;
    if b.on {
        st.hub.free_drained(&id);
    }
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "worker.drain",
        None,
        &id,
        AuditOutcome::Ok,
        &format!("on={}", b.on),
    )
    .await;
    Ok(Json(json!({"ok": true, "connected": connected})))
}

/// `POST /api/workers/{id}/doctor`: runs the worker's workspace doctor now.
async fn doctor_worker(
    State(st): State<PanelState>,
    auth: Auth<SystemFleetManage>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let report = st.hub.worker_doctor(&id).await?;
    record_audit(&st, &AuditActor::from_principal(&auth.principal), "worker.doctor", None, &id, AuditOutcome::Ok, "")
        .await;
    Ok(Json(json!({"ok": true, "report": report})))
}

/// `POST /api/workers/{id}/repair`: queues the durable drain → evacuate → repair → verify →
/// undrain operation on the worker.
async fn repair_worker(
    State(st): State<PanelState>,
    auth: Auth<SystemFleetManage>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let op = st.hub.request_worker_operation(&id, "repair", json!({"reason": "owner panel"})).await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "worker.repair",
        None,
        &id,
        AuditOutcome::Ok,
        &format!("op={}", op.get("id").and_then(Value::as_str).unwrap_or("?")),
    )
    .await;
    Ok(Json(json!({"ok": true, "operation": op})))
}

/// `POST /api/workers/{id}/undrain`: verifies the worker's doctor first, then clears its drain.
async fn undrain_worker(
    State(st): State<PanelState>,
    auth: Auth<SystemFleetManage>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let report = st.hub.verified_undrain(&id).await?;
    record_audit(&st, &AuditActor::from_principal(&auth.principal), "worker.undrain", None, &id, AuditOutcome::Ok, "")
        .await;
    Ok(Json(json!({"ok": true, "report": report})))
}

/// `GET /api/workers/{id}/operations`: every stored maintenance operation, oldest first.
async fn worker_operations(
    State(st): State<PanelState>,
    _: Auth<SystemFleetRead>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ops = st.hub.worker_operations(&id).await?;
    Ok(Json(json!({"operations": ops})))
}

async fn revoke_worker(
    State(st): State<PanelState>,
    auth: Auth<SystemFleetManage>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if st.hub.revoke(&id).await? {
        record_audit(
            &st,
            &AuditActor::from_principal(&auth.principal),
            "worker.revoke",
            None,
            &id,
            AuditOutcome::Ok,
            "",
        )
        .await;
        Ok(Json(json!({"ok": true})))
    } else {
        Err(ApiError::NotFound("no such worker"))
    }
}

/// How long a rekey waits for the worker to connect with its new certificate.
const REKEY_WAIT: Duration = Duration::from_secs(30);

/// Asks a connected worker for a new key and certificate now (the owner rotates its key), and
/// waits a little for it to switch: `{"ok": true, "switched": bool, "fingerprint": string}`.
/// Once it has switched, its old certificate is refused.
async fn rekey_worker(
    State(st): State<PanelState>,
    auth: Auth<SystemFleetManage>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    match st.hub.rekey(&id, REKEY_WAIT).await {
        Ok(r) => {
            record_audit(
                &st,
                &AuditActor::from_principal(&auth.principal),
                "worker.rekey",
                None,
                &id,
                AuditOutcome::Ok,
                &format!("switched={}", r.switched),
            )
            .await;
            Ok(Json(json!({"ok": true, "switched": r.switched, "fingerprint": r.fingerprint})))
        }
        Err(crate::hub::HubError::NoSuchWorker(_)) => Err(ApiError::NotFound("no such worker")),
        Err(e) => Err(e.into()),
    }
}

/// `GET /api/updates`: the stored releases and the latest roll-out.
async fn updates(
    State(st): State<PanelState>,
    _: Auth<SystemFleetRead>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    if q.demo.is_some() {
        return Ok(Json(crate::pages::demo_updates()?));
    }
    Ok(Json(json!(crate::pages::fleet::updates(&st).await)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    /// One worker, or every worker the release is an update for.
    worker: Option<String>,
    /// A stored release; the newest that fits when left out.
    sha256: Option<String>,
}

/// `POST /api/updates`: rolls a stored release out to the workers: to one, then to several at a time.
async fn start_update(
    State(st): State<PanelState>,
    auth: Auth<SystemFleetManage>,
    Json(b): Json<UpdateBody>,
) -> Result<Json<Value>, ApiError> {
    let rollout = st.hub.start_update(b.worker.as_deref(), b.sha256.as_deref()).await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "worker.update",
        None,
        b.worker.as_deref().unwrap_or("all"),
        AuditOutcome::Ok,
        &format!("rollout={} version={} sha256={}", rollout.id, rollout.version, rollout.sha256),
    )
    .await;
    Ok(Json(json!({"ok": true, "rollout": rollout})))
}

/// `POST /api/updates/stop`: no other worker starts its update.
async fn stop_update(State(st): State<PanelState>, auth: Auth<SystemFleetManage>) -> Result<Json<Value>, ApiError> {
    let rollout = st.hub.stop_update().await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "worker.update_stop",
        None,
        "all",
        AuditOutcome::Ok,
        &format!("rollout={}", rollout.id),
    )
    .await;
    Ok(Json(json!({"ok": true, "rollout": rollout})))
}

async fn execs(State(st): State<PanelState>, _: Auth<SystemFleetRead>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!(st.store.recent_execs(50).await?)))
}

async fn exec_one(
    State(st): State<PanelState>,
    _: Auth<SystemFleetRead>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = st.store.exec(&id).await?.ok_or(ApiError::NotFound("no such exec"))?;
    Ok(Json(json!({"exec": row, "live_output": st.hub.live_output(&id)})))
}

async fn tokens(
    State(st): State<PanelState>,
    _: Auth<SystemTokensRead>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    if q.demo.is_some() {
        return Ok(Json(crate::pages::demo_tokens()?));
    }
    Ok(Json(json!(st.store.list_tokens().await?)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenBody {
    #[serde(default)]
    label: String,
    uses: Option<u32>,
    ttl_hours: Option<f64>,
}

async fn create_token(
    State(st): State<PanelState>,
    auth: Auth<SystemTokensManage>,
    Json(b): Json<TokenBody>,
) -> Result<Json<Value>, ApiError> {
    let label: String = b.label.trim().chars().filter(|c| !c.is_control()).take(MAX_LABEL_CHARS).collect();
    let uses = b.uses.unwrap_or(1).clamp(1, 10_000);
    let ttl_hours = b.ttl_hours.unwrap_or(24.0);
    if !(0.05..=24.0 * 365.0).contains(&ttl_hours) {
        return Err(ApiError::BadRequest("ttl_hours must be between 0.05 and 8760".into()));
    }
    let id = ulid::Ulid::new().to_string().to_ascii_lowercase();
    let secret = hex::encode(andaime_pki::random_bytes::<24>().map_err(|_| ApiError::Internal)?);
    let ttl = Duration::from_secs_f64(ttl_hours * 3600.0);
    let row = st.store.create_token(NewToken { id: &id, secret: &secret, label: &label, max_uses: uses, ttl }).await?;
    let token = andaime_proto::EnrollToken { id, secret, ca_fingerprint: st.ca_fingerprint.to_string() }.encode();
    let detail = if label.is_empty() {
        format!("{uses} uses, expires in {ttl_hours} h")
    } else {
        format!("{uses} uses, expires in {ttl_hours} h, label {label}")
    };
    st.store
        .add_event(NewEvent {
            level: Level::Info,
            kind: "token",
            subject: row.id.clone(),
            title: "Created an enrollment token".into(),
            detail,
            link: "fleet",
        })
        .await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "token.create",
        None,
        &row.id,
        AuditOutcome::Ok,
        &format!("uses={uses} ttl_hours={ttl_hours}"),
    )
    .await;
    st.pages.changed();
    Ok(Json(json!({"token": token, "row": row})))
}

async fn revoke_token(
    State(st): State<PanelState>,
    auth: Auth<SystemTokensManage>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if st.store.revoke_token(&id).await? {
        record_audit(
            &st,
            &AuditActor::from_principal(&auth.principal),
            "token.revoke",
            None,
            &id,
            AuditOutcome::Ok,
            "",
        )
        .await;
        st.pages.changed();
        Ok(Json(json!({"ok": true})))
    } else {
        Err(ApiError::NotFound("no such token"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PauseBody {
    paused: bool,
}

async fn pause_run(
    State(st): State<PanelState>,
    auth: Auth<RunPause>,
    Json(b): Json<PauseBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    if !b.paused {
        authorize(&auth.principal, Permission::RunResume, Some(&project))?;
    }
    set_run_paused(&st, &project, b.paused).await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        if b.paused { "run.pause" } else { "run.resume" },
        Some(&project),
        &project,
        AuditOutcome::Ok,
        "",
    )
    .await;
    Ok(Json(json!({"ok": true, "paused": b.paused})))
}

/// Pauses or resumes the current run for the owner: the Overview's button and the desk's cards.
/// The pause flag is written under the run's landing lock so a landing and a pause never
/// interleave: either pause is recorded first (no landing follows) or an in-progress landing
/// finishes its books before pause returns.
pub(crate) async fn set_run_paused(st: &PanelState, project: &str, paused: bool) -> Result<(), StoreError> {
    let run = st.store.current_run(project).await?;
    let control = st.projects.gate_control(project);
    crate::run::gate::set_paused_locked(&st.store, control.as_ref(), run.id, paused).await?;
    let state = if paused { andaime_store::ProjectState::Paused } else { andaime_store::ProjectState::Active };
    let _ = st.store.update_project_state(project, state).await;
    st.projects.set_state(project, state);
    if let Some(ctx) = st.projects.run_ctx(project) {
        ctx.emit(crate::run::RunEvent::Run);
    }
    // Agents resumed while the run was paused stayed held/idle with their task; resuming the
    // run carries them on now. A paused run launches nothing.
    if !paused
        && let Some(s) = st.projects.supervisor(project)
        && let Err(e) = s.resume_waiting().await
    {
        tracing::warn!(error = %e, "could not carry on the agents that waited for the run to resume");
    }
    st.store
        .for_run(run.id)
        .add_event(NewEvent {
            level: Level::Info,
            kind: "run",
            subject: project.to_owned(),
            title: if paused { "Run paused by the owner" } else { "Run resumed by the owner" }.into(),
            detail: String::new(),
            link: "",
        })
        .await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GateParallelBody {
    enabled: bool,
}

/// The live parallel gate kill switch: `enabled = false` turns it off (serializes new work
/// without cancelling active attempts). Turning it back on needs `RunResume`, mirroring pause.
async fn set_gate_parallel(
    State(st): State<PanelState>,
    auth: Auth<RunPause>,
    Json(b): Json<GateParallelBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    if b.enabled {
        authorize(&auth.principal, Permission::RunResume, Some(&project))?;
    }
    let run = st.store.current_run(&project).await?;
    st.store.set_gate_parallel_off(run.id, !b.enabled).await?;
    if let Some(ctx) = st.projects.run_ctx(&project) {
        ctx.emit(crate::run::RunEvent::Gate);
    }
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        if b.enabled { "run.gate_parallel_on" } else { "run.gate_parallel_off" },
        Some(&project),
        &project,
        AuditOutcome::Ok,
        &format!("enabled={}", b.enabled),
    )
    .await;
    Ok(Json(json!({"ok": true, "enabled": b.enabled})))
}

#[derive(Deserialize)]
struct ImportBody {
    /// A git checkout on the controller's machine, readable by the controller.
    path: String,
}

/// The checkout an import names, if the controller can see one there.
fn checkout_at(path: &str) -> Result<std::path::PathBuf, ApiError> {
    let path = std::path::PathBuf::from(path.trim());
    if !path.is_absolute() {
        return Err(ApiError::BadRequest("give the checkout's absolute path on the controller's machine".into()));
    }
    // As a service it has a /tmp of its own and no /home at all: the owner sees the folder there.
    if !path.exists() {
        return Err(ApiError::BadRequest(format!(
            "the controller sees no folder {}. As a service it sees nothing below /home, /root and /tmp: \
             clone the repository to a folder below /var/lib/andaime, as its user (andaime-controller), and give that path",
            path.display()
        )));
    }
    Ok(path)
}

/// Puts a checkout's current commit on the project's empty main: how a project's code gets in.
async fn import_repo(
    State(st): State<PanelState>,
    auth: Auth<ProjectImport>,
    Json(b): Json<ImportBody>,
) -> Result<Json<Value>, ApiError> {
    let path = checkout_at(&b.path)?;
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let commit = st.repos.import(&project, &path).await.map_err(|e| ApiError::BadRequest(e.to_string()))?;
    adopt_brief(&st, &project).await?;
    let (title, detail) = (format!("Imported the code of {project}"), format!("main is {commit}"));
    crate::project::record_project_event(&st.store, &project, "repo", title, detail, "tasks").await;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "project.import",
        Some(&project),
        &project,
        AuditOutcome::Ok,
        &format!("commit={commit}"),
    )
    .await;
    Ok(Json(json!({"ok": true, "project": project, "commit": commit})))
}

async fn events(State(st): State<PanelState>, _: Auth<SystemEventsRead>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!(st.store.recent_events(100).await?)))
}

// ---- projects: list, create, read, edit, lifecycle ---------------------------------------------

async fn list_projects(
    State(st): State<PanelState>,
    PrincipalExtractor(principal): PrincipalExtractor,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(projects_data(&st, &principal).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateProjectBody {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: String,
    #[serde(default)]
    goal: String,
    #[serde(default)]
    done_test: Option<String>,
    /// What the project is for, in the owner's words. Without one the goal is taken for it.
    #[serde(default)]
    brief: String,
    /// The owner sees the list made from it before more than its first outcome is worked on.
    #[serde(default)]
    show_list_first: bool,
    /// The brief stays out of the repository that is imported.
    #[serde(default)]
    brief_outside: bool,
    #[serde(default)]
    import_path: Option<String>,
    /// How many agents work on it at once. Without a number: what suits the workers and the models.
    #[serde(default)]
    agents: Option<u32>,
    /// The network profile of all its agents and of its checks. Without one: `direct`.
    #[serde(default)]
    network: Option<String>,
    /// Or the only sites they may open.
    #[serde(default)]
    sites: Option<Vec<String>>,
    /// The files and folders no agent may change.
    #[serde(default)]
    owned: Vec<String>,
}

impl CreateProjectBody {
    /// The goal and the brief of the new project.
    fn asked(&self) -> Result<(String, Brief), ApiError> {
        let from_goal = self.brief.trim().is_empty();
        let text = if from_goal { &self.goal } else { &self.brief };
        if self.brief_outside && self.import_path.is_none() {
            return Err(ApiError::BadRequest(
                "an empty repository begins with the brief: it cannot lie outside".into(),
            ));
        }
        let text = match text.trim().is_empty() {
            true => String::new(),
            false => crate::brief::check(text).map_err(ApiError::BadRequest)?,
        };
        let goal = if self.goal.trim().is_empty() { crate::brief::goal(&text) } else { self.goal.clone() };
        let (outside, show_first) = (self.brief_outside, self.show_list_first);
        Ok((goal, Brief { text, outside, from_goal, show_first, ..Brief::default() }))
    }
}

/// Takes the brief that came with an imported repository, if nobody wrote one.
async fn adopt_brief(st: &PanelState, project: &str) -> Result<(), ApiError> {
    let taken = crate::brief::adopt(&st.store, &st.repos, project).await.map_err(ProjectError::from)?;
    let Some(taken) = taken else { return Ok(()) };
    if st.projects.info(project).await?.and_then(|p| p.goal).is_none_or(|goal| goal.trim().is_empty()) {
        let goal_of_brief = Some(crate::brief::goal(&taken.text));
        let patch = ProjectPatch { goal_of_brief, ..Default::default() };
        st.projects.update_project(project, patch).await?;
    }
    Ok(())
}

/// What a request asks for, in a line for the activity list: only what it names.
fn told(parts: impl IntoIterator<Item = (&'static str, Option<String>)>) -> String {
    let named = parts.into_iter().filter_map(|(what, value)| Some(format!("{what}: {}", value?)));
    named.collect::<Vec<_>>().join(", ")
}

async fn create_project(
    State(st): State<PanelState>,
    auth: Auth<SystemProjectsCreate>,
    Json(b): Json<CreateProjectBody>,
) -> Result<Json<Value>, ApiError> {
    // Before the project is there: one without its code would be in the way of the next try.
    let checkout = b.import_path.as_deref().map(checkout_at).transpose()?;
    let id = b.id.trim().to_owned();
    let (goal, brief) = b.asked()?;
    let (name, done_test) = (b.name.as_deref(), b.done_test.as_deref());
    let reach = Reach::asked(b.network, b.sites).map_err(ApiError::BadRequest)?;
    let said = told([
        ("name", Some(b.name.clone().unwrap_or_else(|| id.clone()))),
        ("agents", b.agents.map(|n| n.to_string())),
        ("network", reach.as_ref().map(Reach::to_string)),
        ("only the owner changes", (!b.owned.is_empty()).then(|| b.owned.join(" "))),
    ]);
    let limits = (b.agents, reach.as_ref(), b.owned);
    st.projects.create_project(&id, name, &b.description, (&goal, brief), done_test, limits).await?;
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "project.create",
        Some(&id),
        &id,
        AuditOutcome::Ok,
        &said,
    )
    .await;
    if let Some(path) = checkout {
        let commit = st.repos.import(&id, &path).await.map_err(|e| ApiError::BadRequest(e.to_string()))?;
        adopt_brief(&st, &id).await?;
        crate::project::record_project_event(
            &st.store,
            &id,
            "repo",
            format!("Imported the code of {id}"),
            format!("main is {commit}"),
            "tasks",
        )
        .await;
        record_audit(
            &st,
            &AuditActor::from_principal(&auth.principal),
            "project.import",
            Some(&id),
            &id,
            AuditOutcome::Ok,
            &format!("commit={commit}"),
        )
        .await;
    }
    let detail = project_view(&st, &auth.principal, &id).await?.ok_or(ApiError::Internal)?;
    Ok(Json(detail))
}

async fn get_project(State(st): State<PanelState>, auth: Auth<ProjectRead>) -> Result<Json<Value>, ApiError> {
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    let detail = project_view(&st, &auth.principal, project).await?.ok_or(ApiError::NotFound("no such project"))?;
    Ok(Json(detail))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchProjectBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    goal: Option<String>,
    #[serde(default)]
    done_test: Option<String>,
    /// How many agents each cluster has at all times, by its id: `{"research": 10, "plan": 10}`.
    #[serde(default)]
    team: std::collections::BTreeMap<String, u32>,
    /// The most agents of all clusters together, while there is work for them.
    #[serde(default)]
    max_agents: Option<u32>,
    /// The most documents the first wave may write.
    #[serde(default)]
    wave_tasks: Option<u32>,
    /// The network profile of all its agents and of its checks: `offline`, or one of `[network.profiles]`.
    #[serde(default)]
    network: Option<String>,
    /// Or the only sites they may open, in place of those it had.
    #[serde(default)]
    sites: Option<Vec<String>>,
    /// The one model its agents work with, or several with commas: of those `[roles.worker]` names.
    #[serde(default)]
    model: Option<String>,
    /// The only AI servers and models that get anything of it, in whatever role; an empty list lifts that.
    #[serde(default)]
    ai_only: Option<Vec<String>>,
    /// Its agents only read, and write nothing but answers in these folders: no command line, no web, and all of
    /// it offline. An empty list lifts that.
    #[serde(default)]
    fills_in: Option<Vec<String>>,
    /// Its part of the models where several projects want them, 0.1 to 10; 1 is the usual.
    #[serde(default)]
    weight: Option<f64>,
    /// The files and folders no agent may change, in place of those it had; an empty list frees all.
    #[serde(default)]
    owned: Option<Vec<String>>,
    /// The commit on main as of which those are put back first.
    #[serde(default)]
    owned_from: Option<String>,
}

/// Changes a project's name, words or team. The answer's `takes_effect` says when a new team counts.
async fn patch_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectConfigure>,
    Json(b): Json<PatchProjectBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let done_test = b.done_test.map(|value| {
        let trimmed = value.trim().to_owned();
        if trimmed.is_empty() { None } else { Some(trimmed) }
    });
    let goal = b.goal.clone();
    let reach = Reach::asked(b.network, b.sites).map_err(ApiError::BadRequest)?;
    let team = TeamPatch {
        agents: b.team,
        most: b.max_agents,
        wave_tasks: b.wave_tasks,
        reach,
        model: b.model,
        ai_only: b.ai_only,
        fills_in: b.fills_in,
        weight: b.weight,
        owned: b.owned,
        owned_from: b.owned_from,
    };
    st.projects
        .update_project(
            &project,
            ProjectPatch { name: b.name, description: b.description, goal: b.goal, done_test, ..Default::default() },
        )
        .await?;
    if let Some(goal) = goal {
        crate::brief::follow_goal(&st.store, &project, &goal).await.map_err(ProjectError::from)?;
    }
    let (mut takes_effect, mut said) = (None, String::new());
    if !team.is_empty() {
        let (projects, id) = (st.projects.clone(), project.clone());
        let TeamPatch { agents, most, wave_tasks, reach, model, ai_only, fills_in, weight, owned, owned_from } = &team;
        let clusters = || agents.iter().map(|(id, n)| format!("{id} {n}")).collect::<Vec<_>>().join(" ");
        said = told([
            ("team", (!agents.is_empty()).then(clusters)),
            ("at most", most.map(|n| format!("{n} agents"))),
            ("first documents", wave_tasks.map(|n| n.to_string())),
            ("network", reach.as_ref().map(Reach::to_string)),
            ("model", model.clone()),
            ("only these AI servers", ai_only.as_ref().map(|names| names.join(" "))),
            ("agents only read, and fill in", fills_in.as_ref().map(|folders| folders.join(" "))),
            ("weight", weight.map(|w| w.to_string())),
            ("only the owner changes", owned.as_ref().map(|files| files.join(" "))),
            ("as of", owned_from.clone()),
        ]);
        takes_effect = Some(to_its_end(async move { projects.set_team(&id, &team).await }).await?);
    }
    record_audit(
        &st,
        &AuditActor::from_principal(&auth.principal),
        "project.update",
        Some(&project),
        &project,
        AuditOutcome::Ok,
        &said,
    )
    .await;
    let mut detail = project_view(&st, &auth.principal, &project).await?.ok_or(ApiError::Internal)?;
    if let (Some(when), Some(detail)) = (takes_effect, detail.as_object_mut()) {
        detail.insert("takes_effect".into(), json!(when));
    }
    Ok(Json(detail))
}

async fn project_lifecycle_response(
    st: &PanelState,
    principal: &Principal,
    project: &str,
    action: &str,
) -> Result<Json<Value>, ApiError> {
    record_audit(st, &AuditActor::from_principal(principal), action, Some(project), project, AuditOutcome::Ok, "")
        .await;
    let detail = project_view(st, principal, project).await?.ok_or(ApiError::NotFound("no such project"))?;
    Ok(Json(json!({"ok": true, "project": detail})))
}

/// Carries a lifecycle operation to its end though whoever asked is gone: half of a start would be a
/// run nobody knows of.
pub(crate) async fn to_its_end<T: Send + 'static>(
    operation: impl Future<Output = Result<T, crate::project::ProjectError>> + Send + 'static,
) -> Result<T, ApiError> {
    match tokio::spawn(operation).await {
        Ok(done) => Ok(done?),
        Err(e) => {
            tracing::error!(error = %e, "a project's lifecycle operation did not end");
            Err(ApiError::Internal)
        }
    }
}

async fn start_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectLifecycleStart>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let (projects, id) = (st.projects.clone(), project.clone());
    to_its_end(async move { projects.start(&id).await }).await?;
    project_lifecycle_response(&st, &auth.principal, &project, "project.start").await
}

async fn pause_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectLifecyclePause>,
    Json(b): Json<PauseBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    if !b.paused {
        authorize(&auth.principal, Permission::RunResume, Some(&project))?;
    }
    set_run_paused(&st, &project, b.paused).await?;
    project_lifecycle_response(&st, &auth.principal, &project, if b.paused { "run.pause" } else { "run.resume" }).await
}

async fn run_new_project(State(st): State<PanelState>, auth: Auth<RunNew>) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let (projects, id) = (st.projects.clone(), project.clone());
    to_its_end(async move { projects.run_new(&id).await }).await?;
    project_lifecycle_response(&st, &auth.principal, &project, "run.new").await
}

async fn archive_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectLifecycleArchive>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let (projects, id) = (st.projects.clone(), project.clone());
    to_its_end(async move { projects.archive(&id).await }).await?;
    project_lifecycle_response(&st, &auth.principal, &project, "project.archive").await
}

async fn unarchive_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectLifecycleUnarchive>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    st.projects.unarchive(&project).await?;
    project_lifecycle_response(&st, &auth.principal, &project, "project.unarchive").await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteBody {
    /// The project's id, typed by the owner: it cannot be undone.
    confirm: String,
}

async fn delete_project(
    State(st): State<PanelState>,
    auth: Auth<ProjectLifecycleDelete>,
    Json(b): Json<DeleteBody>,
) -> Result<Json<Value>, ApiError> {
    let project = auth.project.clone().ok_or(ApiError::Internal)?;
    let (projects, id) = (st.projects.clone(), project.clone());
    to_its_end(async move { projects.delete(&id, &b.confirm).await }).await?;
    let actor = AuditActor::from_principal(&auth.principal);
    record_audit(&st, &actor, "project.delete", Some(&project), &project, AuditOutcome::Ok, "").await;
    Ok(Json(json!({"ok": true})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::live_rpc::tests::Rig;

    #[test]
    fn the_activity_list_tells_only_what_a_request_names() {
        let sites = Reach::Sites(vec!["pypi.org".into(), "docs.python.org".into()]);
        let line = told([("name", Some("Tea".into())), ("agents", None), ("network", Some(sites.to_string()))]);
        assert_eq!(line, "name: Tea, network: only pypi.org docs.python.org");
        assert_eq!(
            (told([("agents", None)]), Reach::Profile("offline".into()).to_string()),
            (String::new(), "offline".into())
        );
    }

    #[test]
    fn a_question_or_a_run_change_pushes_the_overview_at_once_and_the_rest_waits() {
        let start = Instant::now();
        let ms = |n: u64| start + Duration::from_millis(n);
        let mut o = OverviewPushes::new(start, false);
        assert!(o.due(start), "the first one");
        o.pushed(start, Some(start));
        assert!(!o.due(ms(60_000)), "nothing changed");

        o.change(ms(100));
        assert!(!o.due(ms(1999)) && o.due(ms(2000)), "a heartbeat waits its turn");
        o.urgent(ms(200));
        assert!(!o.due(ms(499)) && o.due(ms(500)), "a question does not");
        o.pushed(ms(500), Some(ms(500)));
        o.urgent(ms(1500));
        assert!(o.due(ms(1500)));

        // What changed after the shared copy was built is still to be sent.
        o.pushed(ms(1500), Some(ms(1500)));
        o.change(ms(3600));
        o.pushed(ms(3700), Some(ms(3000)));
        assert!(!o.due(ms(5699)) && o.due(ms(5700)));
        // And so is one that could not be built.
        o.pushed(ms(5700), None);
        assert!(!o.due(ms(7699)) && o.due(ms(7700)));
    }

    #[test]
    fn a_hidden_panel_gets_the_overview_every_30_s_and_at_once_when_it_is_seen_again() {
        let start = Instant::now();
        let ms = |n: u64| start + Duration::from_millis(n);
        let mut o = OverviewPushes::new(start, false);
        o.pushed(start, Some(start));
        o.set_hidden(ms(100), true);
        o.change(ms(200));
        o.urgent(ms(300));
        assert!(!o.due(ms(30_099)) && o.due(ms(30_100)), "even a question waits: nobody is there to answer");
        o.pushed(ms(30_100), Some(ms(30_100)));
        o.urgent(ms(30_200));
        assert!(!o.due(ms(60_099)));

        o.set_hidden(ms(40_000), false);
        assert!(o.due(ms(40_000)));
        o.pushed(ms(40_000), Some(ms(40_000)));
        o.urgent(ms(40_100));
        assert!(o.due(ms(40_500)), "and from then on as before");
    }

    /// Every open tab built its own Overview, a dozen queries each, for every change.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_live_sockets_of_a_project_share_one_built_overview() {
        let rig = Rig::start(true).await;
        let cache = Arc::new(OverviewCache::default());
        let mut tabs = tokio::task::JoinSet::new();
        for n in 0..10 {
            let (cache, state) = (Arc::clone(&cache), rig.state.clone());
            let via = if n == 0 { Via::Bearer } else { Via::Cookie };
            tabs.spawn(async move {
                let (at, data) =
                    cache.get(&state, "demo", false, (via, GlobalRole::Admin), None, OVERVIEW_LIFE).await.unwrap();
                assert_eq!(data.controller.signed_in, signed_in(via), "each caller's own");
                at
            });
        }
        let built: std::collections::HashSet<Instant> = tabs.join_all().await.into_iter().collect();
        assert_eq!(built.len(), 1, "one build for ten tabs");

        let asked = Instant::now();
        let admin = (Via::Cookie, GlobalRole::Admin);
        let (at, _) = cache.get(&rig.state, "demo", false, admin, Some(asked), OVERVIEW_LIFE).await.unwrap();
        assert!(at >= asked, "a change that does not wait is in the copy");
        tokio::time::sleep(OVERVIEW_LIFE).await;
        let (rare, _) = cache.get(&rig.state, "demo", false, admin, None, HIDDEN_OVERVIEW_LIFE).await.unwrap();
        assert_eq!(rare, at, "a hidden panel does with an older one");
        let (later, _) = cache.get(&rig.state, "demo", false, admin, None, OVERVIEW_LIFE).await.unwrap();
        assert!(later > at, "a copy is shared for a second only");
        rig.shutdown.cancel();
    }

    /// One copy serves every caller, so what a member may not see must be cut from it each time.
    #[tokio::test]
    async fn a_shared_overview_keeps_the_machines_events_from_a_projects_member() {
        let rig = Rig::start(true).await;
        rig.state
            .store
            .add_event(andaime_store::NewEvent {
                level: andaime_store::Level::Warn,
                kind: "worker",
                subject: "w-01".into(),
                title: "Worker w-01 went offline".into(),
                detail: "from 192.0.2.7".into(),
                link: "fleet",
            })
            .await
            .unwrap();
        let cache = OverviewCache::default();
        let mut seen = Vec::new();
        for role in [GlobalRole::Admin, GlobalRole::Member, GlobalRole::Admin] {
            let (_, data) =
                cache.get(&rig.state, "demo", false, (Via::Cookie, role), None, OVERVIEW_LIFE).await.unwrap();
            seen.push(serde_json::to_string(&data).unwrap().contains("192.0.2.7"));
        }
        assert_eq!(seen, [true, false, true]);
        rig.shutdown.cancel();
    }

    #[test]
    fn the_session_cookie_is_found_among_others() {
        let mut h = HeaderMap::new();
        h.append(header::COOKIE, HeaderValue::from_static("a=1; andaime_session=abc; b=2"));
        assert_eq!(cookie_value(&h).as_deref(), Some("abc"));
        let mut empty = HeaderMap::new();
        empty.append(header::COOKIE, HeaderValue::from_static("andaime_session="));
        assert_eq!(cookie_value(&empty), None);
    }

    #[test]
    fn the_way_back_is_encoded() {
        assert_eq!(percent_encode("/agents?demo"), "%2Fagents%3Fdemo");
    }

    #[test]
    fn api_errors_hide_internal_details() {
        let r = ApiError::Internal.into_response();
        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(ApiError::Unauthorized.into_response().status(), StatusCode::UNAUTHORIZED);
    }
}
