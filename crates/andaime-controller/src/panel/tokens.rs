//! The tokens a new machine joins with.

use super::error::ApiError;
use super::{DemoQuery, MAX_LABEL_CHARS, PanelState};
use crate::auth::Auth;
use crate::auth::audit::{AuditActor, record as record_audit};
use crate::auth::policy::*;
use andaime_store::{AuditOutcome, Level, NewEvent, NewToken};
use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) async fn tokens(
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
pub(super) struct TokenBody {
    #[serde(default)]
    label: String,
    uses: Option<u32>,
    ttl_hours: Option<f64>,
}

pub(super) async fn create_token(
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

pub(super) async fn revoke_token(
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
