//! The worker port: what enrolled workers ask the controller for, and the way in for new ones.

use crate::git::{GitRequest, Repos};
use crate::hub::Hub;
use crate::releases;
use crate::serve::{self, Peer};
use axum::extract::State;
use axum::extract::ws::WebSocketUpgrade;
use axum::response::IntoResponse;
use axum::routing::{any, get};
use axum::{Extension, Router};
use std::sync::Arc;

pub(super) fn worker_router(hub: Arc<Hub>, repos: Arc<Repos>) -> Router {
    Router::new()
        .route(andaime_proto::CONTROL_PATH, any(control))
        .route("/v1/health", get(|| async { "ok" }))
        .route(&format!("{}/{{*path}}", andaime_proto::GIT_PATH), any(git_http))
        .route(&format!("{}/{{sha256}}", andaime_proto::RELEASE_PATH), get(release))
        .route(&format!("{}/{{*path}}", andaime_proto::SERVICE_PATH), any(service))
        .with_state(WorkerPort { hub, repos })
}

/// What the worker port's handlers share.
#[derive(Clone)]
struct WorkerPort {
    hub: Arc<Hub>,
    repos: Arc<Repos>,
}

/// Clones, fetches and pushes of the project repositories, for enrolled workers only.
async fn git_http(
    State(port): State<WorkerPort>,
    Extension(peer): Extension<Peer>,
    axum::extract::Path(path): axum::extract::Path<String>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    body: axum::body::Body,
) -> axum::response::Response {
    let worker = match port.hub.worker_of(&peer).await {
        Ok(w) => w,
        Err(reason) => return (axum::http::StatusCode::FORBIDDEN, reason).into_response(),
    };
    let req = GitRequest { worker, peer, method, path: format!("/{path}"), query, headers, body };
    port.repos.http(req).await
}

/// The binary of a release, for the worker that is being updated to it.
async fn release(
    State(port): State<WorkerPort>,
    Extension(peer): Extension<Peer>,
    axum::extract::Path(sha256): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::http::StatusCode;
    let worker = match port.hub.worker_of(&peer).await {
        Ok(w) => w,
        Err(reason) => return (StatusCode::FORBIDDEN, reason).into_response(),
    };
    match port.hub.release_for(&worker, &sha256).await {
        Ok(Some(binary)) => releases::send(&binary, &headers).await,
        Ok(None) => (StatusCode::FORBIDDEN, "this worker is not being updated to that release").into_response(),
        Err(e) => {
            tracing::warn!(%worker, error = %e, "could not look up a worker's update");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// A request to a service with a hidden key, from the relay of an enrolled worker.
async fn service(
    State(port): State<WorkerPort>,
    Extension(peer): Extension<Peer>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::http::StatusCode;
    let worker = match port.hub.worker_of(&peer).await {
        Ok(w) => w,
        Err(reason) => return (StatusCode::FORBIDDEN, reason).into_response(),
    };
    match port.hub.services() {
        Some(services) => services.answer(&worker, request).await,
        None => (StatusCode::NOT_FOUND, "this controller has no services").into_response(),
    }
}

/// The largest message a peer without a certificate may send: it can only enroll.
const ENROLL_MESSAGE_BYTES: usize = 64 << 10;

async fn control(
    State(WorkerPort { hub, .. }): State<WorkerPort>,
    Extension(peer): Extension<Peer>,
    Extension(hold): Extension<serve::Hold>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    let max = if peer.cert_fingerprint.is_some() { andaime_proto::MAX_MESSAGE_BYTES } else { ENROLL_MESSAGE_BYTES };
    ws.max_message_size(max).max_frame_size(max).on_upgrade(move |socket| async move {
        hub.control(socket, peer).await;
        drop(hold);
    })
}
