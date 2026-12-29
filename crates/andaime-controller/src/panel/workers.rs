//! The machines: running a command on one, emptying it, mending it, updating it.

use super::error::ApiError;
use super::{DemoQuery, PanelState};
use crate::auth::Auth;
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::policy::*;
use andaime_store::{AuditOutcome, NewExec};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) async fn workers(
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
pub(super) struct ExecBody {
    tool: String,
    #[serde(default)]
    input: Option<Value>,
    cwd: Option<String>,
    timeout_secs: Option<u32>,
    #[serde(default)]
    wait: bool,
}

pub(super) async fn exec(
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
pub(super) struct DrainBody {
    on: bool,
}

pub(super) async fn drain(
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
pub(super) async fn doctor_worker(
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
pub(super) async fn repair_worker(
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
pub(super) async fn undrain_worker(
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
pub(super) async fn worker_operations(
    State(st): State<PanelState>,
    _: Auth<SystemFleetRead>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ops = st.hub.worker_operations(&id).await?;
    Ok(Json(json!({"operations": ops})))
}

pub(super) async fn revoke_worker(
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
pub(super) async fn rekey_worker(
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
pub(super) async fn updates(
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
pub(super) struct UpdateBody {
    /// One worker, or every worker the release is an update for.
    worker: Option<String>,
    /// A stored release; the newest that fits when left out.
    sha256: Option<String>,
}

/// `POST /api/updates`: rolls a stored release out to the workers: to one, then to several at a time.
pub(super) async fn start_update(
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
pub(super) async fn stop_update(
    State(st): State<PanelState>,
    auth: Auth<SystemFleetManage>,
) -> Result<Json<Value>, ApiError> {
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

pub(super) async fn execs(State(st): State<PanelState>, _: Auth<SystemFleetRead>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!(st.store.recent_execs(50).await?)))
}

pub(super) async fn exec_one(
    State(st): State<PanelState>,
    _: Auth<SystemFleetRead>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = st.store.exec(&id).await?.ok_or(ApiError::NotFound("no such exec"))?;
    Ok(Json(json!({"exec": row, "live_output": st.hub.live_output(&id)})))
}
