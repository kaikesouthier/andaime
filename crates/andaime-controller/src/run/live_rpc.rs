//! The live socket's data plane: client-frame parsing, read-only RPC requests and
//! floating-window subscriptions.
//!
//! Everything here is multiplexed on the panel's existing `/api/live` WebSocket. Every client
//! frame is parsed here under one size cap: a client can watch a page, choose the page it shows
//! with `watch`, or use:
//!
//! - `{"type":"request","id":"...","op":"...","args":{...}}` for one-off reads, answered with
//!   `{"type":"response","id":"...","ok":true,"data":...}` or
//!   `{"type":"response","id":"...","ok":false,"error":"...","status":404}`;
//! - `{"type":"subscribe","id":"...","what":"agent","agent":"..."}` and
//!   `{"type":"subscribe","id":"...","what":"worker","worker":"..."}` for floating windows,
//!   answered at once and then whenever the window changes with
//!   `{"type":"transcript","id":"...","data":...}` or
//!   `{"type":"worker_window","id":"...","data":...}`, or
//!   `{"type":"subscription_error","id":"...","error":"...","status":404}` when the target
//!   cannot be read;
//! - `{"type":"unsubscribe","id":"..."}` to stop a window subscription;
//! - `{"type":"visible","on":false}` when nobody sees the panel any more, and `true` when somebody
//!   does: a hidden one is sent little, and what changed as soon as it is seen again;
//! - `{"type":"ping"}`, answered with `{"type":"pong"}`: is the socket still there?
//!
//! Agent subscriptions keep their own session and sequence cursor, so later pushes carry only
//! entries after the last one sent; a new session starts over with a full transcript. The socket
//! loop calls [`Subscriptions::refresh_due`] at a bounded cadence (4 times a second), which is
//! also the throttle for a thinking agent's live turn and the 2-second worker-window poll.

mod client;
mod request;
#[cfg(test)]
mod testkit;
mod windows;

pub use client::{ClientMsg, MAX_CLIENT_MESSAGE, parse_client};
pub use request::{request_frame, request_frame_for};
pub use windows::{MAX_SUBSCRIPTIONS, Subscriptions};

use crate::panel::ApiError;
use serde_json::{Value, json};

/// A failed read, as the response or subscription error carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcError {
    pub status: u16,
    pub error: String,
}

impl RpcError {
    fn new(status: u16, error: impl Into<String>) -> Self {
        Self { status, error: error.into() }
    }

    fn bad(error: impl Into<String>) -> Self {
        Self::new(400, error)
    }
}

impl From<ApiError> for RpcError {
    fn from(e: ApiError) -> Self {
        let (status, error) = e.parts();
        Self::new(status.as_u16(), error)
    }
}

fn encode(value: &Value) -> String {
    match serde_json::to_string(value) {
        Ok(text) => text,
        Err(e) => {
            tracing::error!(error = %e, "could not encode a live message");
            r#"{"type":"response","id":"","ok":false,"error":"could not encode the response","status":500}"#.to_owned()
        }
    }
}

fn transcript_frame(id: &str, project: &str, data: &Value) -> String {
    encode(&json!({"type": "transcript", "id": id, "project": project, "data": data}))
}

fn worker_frame(id: &str, project: &str, data: &Value) -> String {
    encode(&json!({"type": "worker_window", "id": id, "project": project, "data": data}))
}

fn subscription_error_frame(id: &str, project: &str, error: &str, status: u16) -> String {
    encode(&json!({"type": "subscription_error", "id": id, "project": project, "error": error, "status": status}))
}

#[cfg(test)]
pub(crate) mod tests;
