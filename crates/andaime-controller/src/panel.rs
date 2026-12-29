//! The panel port: the web panel (static files built into the binary), its JSON API, live
//! updates over WebSocket, and the owner's API for the command line.
//!
//! Sign-in uses the owner token, created at first start in `<data_dir>/owner.token`. The command
//! line sends it as a bearer token. The login page exchanges it once for a session cookie
//! (HttpOnly, SameSite=Strict, Secure over TLS); only the cookie's hash is stored. A request that
//! changes something and comes with a cookie must also carry `X-Andaime-Request: 1`, which a
//! cross-site form cannot send.

mod audit;
mod error;
mod frames;
mod invitations;
mod live;
mod login;
mod members;
mod origin;
mod overview;
mod projects;
mod run;
mod tokens;
mod users;
mod views;
mod workers;

pub use crate::auth::Via;
pub use error::ApiError;
pub use frames::{page_error_frame, watch_error_frame};
pub(crate) use origin::{cookie_value, eq_constant_time, same_origin, same_origin_with_origin};
pub(crate) use overview::{LIVE_HIDDEN_GAP, LIVE_MIN_GAP, LIVE_SLOW_GAP, overview_for};
pub(crate) use projects::to_its_end;
pub(crate) use run::set_run_paused;
pub(crate) use views::{default_project, me_data, project_members_data, projects_data, user_json};

use crate::assets;
use crate::auth::{AuthGate, Principal};
use crate::hub::Hub;
use crate::overview::OverviewSource;
use andaime_store::Store;
use audit::{global_audit, project_audit};
use axum::extract::{Path, Query, State};
use axum::http::{Extensions, HeaderMap};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Extension, Json, Router, middleware};
use invitations::{
    accept_invitation, create_project_invitation, create_user_invitation, list_user_invitations, project_invitations,
    revoke_invitation,
};
use live::live;
use login::{auth_me, auth_password, login, logout};
use members::{add_project_member, project_members, remove_project_member, update_project_member};
use origin::security_headers;
use overview::{OverviewCache, overview};
use projects::{
    archive_project, create_project, delete_project, get_project, list_projects, patch_project, pause_project,
    run_new_project, start_project, unarchive_project,
};
use run::{events, import_repo, pause_run, set_gate_parallel};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokens::{create_token, revoke_token, tokens};
use tokio_util::sync::CancellationToken;
use users::{
    create_user, disable_user, enable_user, list_user_sessions, list_users, reset_user_password, revoke_user_sessions,
    update_user,
};
use workers::{
    doctor_worker, drain, exec, exec_one, execs, rekey_worker, repair_worker, revoke_worker, start_update, stop_update,
    undrain_worker, updates, worker_operations, workers,
};

const COOKIE: &str = crate::auth::COOKIE;

const MAX_LABEL_CHARS: usize = 64;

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

/// How the owner's sign-in reads on the Overview.
fn signed_in(via: Via) -> &'static str {
    match via {
        Via::Bearer => "owner · token (CLI)",
        Via::Cookie => "owner · token",
    }
}

#[cfg(test)]
mod tests;
