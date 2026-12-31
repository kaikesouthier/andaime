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
use axum::routing::{MethodRouter, delete, get, patch, post};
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

/// A router being assembled that remembers every API route registered on it, so the test
/// `the_router_matches_the_route_policy_table` can compare the panel's routes with
/// [`ROUTE_POLICY`](crate::auth::ROUTE_POLICY).
pub(crate) struct ApiRoutes<S> {
    router: Router<S>,
    registered: Vec<(&'static str, &'static str)>,
}

impl<S> Default for ApiRoutes<S>
where
    S: Clone + Send + Sync + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<S> ApiRoutes<S>
where
    S: Clone + Send + Sync + 'static,
{
    pub(crate) fn new() -> Self {
        Self { router: Router::new(), registered: Vec::new() }
    }

    /// Registers a `GET` handler for `path`.
    pub(crate) fn get<H, T>(self, path: &'static str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, S>,
        T: 'static,
    {
        self.on("GET", path, get(handler))
    }

    /// Registers a `POST` handler for `path`.
    pub(crate) fn post<H, T>(self, path: &'static str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, S>,
        T: 'static,
    {
        self.on("POST", path, post(handler))
    }

    /// Registers a `PATCH` handler for `path`.
    pub(crate) fn patch<H, T>(self, path: &'static str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, S>,
        T: 'static,
    {
        self.on("PATCH", path, patch(handler))
    }

    /// Registers a `DELETE` handler for `path`.
    pub(crate) fn delete<H, T>(self, path: &'static str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, S>,
        T: 'static,
    {
        self.on("DELETE", path, delete(handler))
    }

    /// Registers one method's handler for `path` and records its `(method, path)` pair.
    pub(crate) fn on(mut self, method: &'static str, path: &'static str, route: MethodRouter<S>) -> Self {
        self.registered.push((method, path));
        self.router = self.router.route(path, route);
        self
    }

    /// Joins the routes registered by `other`.
    pub(crate) fn merge(mut self, other: Self) -> Self {
        self.router = self.router.merge(other.router);
        self.registered.extend(other.registered);
        self
    }

    pub(crate) fn into_router(self) -> Router<S> {
        self.router
    }

    pub(crate) fn registered(&self) -> &[(&'static str, &'static str)] {
        &self.registered
    }
}

/// The panel's routes, before the shared layers and the state are added, with the API routes
/// they registered as `(method, path)` pairs.
fn routes() -> (Router<PanelState>, Vec<(&'static str, &'static str)>) {
    let mut pages = Router::new();
    for page in assets::PAGES {
        pages = pages.route(page, get(page_shell));
    }
    pages = pages
        .route("/p/{project}", get(page_shell))
        .route("/p/{project}/", get(page_shell))
        .route("/p/{project}/{*page}", get(page_shell))
        .route("/invite", get(|h: HeaderMap| async move { assets::response(&assets::INDEX_HTML, &h) }))
        .route("/invite/{*token}", get(|h: HeaderMap| async move { assets::response(&assets::INDEX_HTML, &h) }))
        .route("/login", get(|h: HeaderMap| async move { assets::response(&assets::LOGIN_HTML, &h) }))
        .route("/favicon.svg", get(|h: HeaderMap| async move { assets::response(&assets::FAVICON, &h) }))
        .route("/assets/{*file}", get(asset));
    let api = ApiRoutes::new()
        .get("/api/health", || async { Json(json!({"ok": true, "version": env!("CARGO_PKG_VERSION")})) })
        .post("/api/login", login)
        .post("/api/logout", logout)
        .get("/api/overview", overview)
        .get("/api/live", live)
        .get("/api/workers", workers)
        .post("/api/workers/{id}/exec", exec)
        .post("/api/workers/{id}/drain", drain)
        .post("/api/workers/{id}/doctor", doctor_worker)
        .post("/api/workers/{id}/repair", repair_worker)
        .post("/api/workers/{id}/undrain", undrain_worker)
        .get("/api/workers/{id}/operations", worker_operations)
        .post("/api/workers/{id}/revoke", revoke_worker)
        .post("/api/workers/{id}/rekey", rekey_worker)
        .get("/api/updates", updates)
        .post("/api/updates", start_update)
        .post("/api/updates/stop", stop_update)
        .get("/api/execs", execs)
        .get("/api/execs/{id}", exec_one)
        .get("/api/tokens", tokens)
        .post("/api/tokens", create_token)
        .delete("/api/tokens/{id}", revoke_token)
        .post("/api/run/pause", pause_run)
        .post("/api/repo/import", import_repo)
        .get("/api/events", events)
        .get("/api/auth/me", auth_me)
        .post("/api/auth/password", auth_password)
        .get("/api/users", list_users)
        .post("/api/users", create_user)
        .get("/api/users/invitations", list_user_invitations)
        .post("/api/users/invitations", create_user_invitation)
        .patch("/api/users/{id}", update_user)
        .post("/api/users/{id}/disable", disable_user)
        .post("/api/users/{id}/enable", enable_user)
        .post("/api/users/{id}/reset-password", reset_user_password)
        .get("/api/users/{id}/sessions", list_user_sessions)
        .delete("/api/users/{id}/sessions", revoke_user_sessions)
        .get("/api/audit", global_audit)
        .post("/api/invitations/accept", accept_invitation)
        .delete("/api/invitations/{id}", revoke_invitation)
        .get("/api/projects", list_projects)
        .post("/api/projects", create_project)
        .get("/api/projects/{project}", get_project)
        .patch("/api/projects/{project}", patch_project)
        .post("/api/projects/{project}/start", start_project)
        .post("/api/projects/{project}/pause", pause_project)
        .post("/api/projects/{project}/run/new", run_new_project)
        .post("/api/projects/{project}/archive", archive_project)
        .post("/api/projects/{project}/unarchive", unarchive_project)
        .post("/api/projects/{project}/delete", delete_project)
        .post("/api/projects/{project}/import", import_repo)
        .post("/api/projects/{project}/repo/import", import_repo)
        .get("/api/projects/{project}/overview", overview)
        .post("/api/projects/{project}/run/pause", pause_run)
        .post("/api/projects/{project}/gate/parallel", set_gate_parallel)
        .get("/api/projects/{project}/members", project_members)
        .post("/api/projects/{project}/members", add_project_member)
        .patch("/api/projects/{project}/members/{user}", update_project_member)
        .delete("/api/projects/{project}/members/{user}", remove_project_member)
        .get("/api/projects/{project}/invitations", project_invitations)
        .post("/api/projects/{project}/invitations", create_project_invitation)
        .get("/api/projects/{project}/audit", project_audit)
        .merge(crate::run::api::api_routes())
        .merge(crate::run::window::api_routes())
        .merge(crate::pages::api_routes());
    let registered = api.registered().to_vec();
    (pages.merge(api.into_router()), registered)
}

/// The panel's routes.
pub fn router(state: PanelState) -> Router {
    let (r, _) = routes();
    r.layer(middleware::from_fn(security_headers))
        .layer(Extension(Arc::new(OverviewCache::default())))
        .with_state(state)
}

/// The `(method, path)` pairs of the API routes the assembled panel registers; the test
/// `the_router_matches_the_route_policy_table` compares them with `ROUTE_POLICY`.
#[cfg(test)]
pub(crate) fn registered_api_routes() -> Vec<(&'static str, &'static str)> {
    routes().1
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
