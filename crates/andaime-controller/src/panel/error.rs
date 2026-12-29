//! What a request gets when it fails: a status, a code and a sentence that hides what is inside.

use andaime_store::StoreError;
use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use std::time::Duration;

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
            e @ crate::hub::WorkerOpError::Restarting(_) => Self::Conflict(e.to_string()),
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

pub(super) fn store_bad(err: StoreError) -> ApiError {
    match err {
        StoreError::Refused(message) => ApiError::BadRequest(message.to_owned()),
        other => other.into(),
    }
}
