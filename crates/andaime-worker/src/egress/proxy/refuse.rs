//! The proxy's own answers, given instead of passing a request on.

use super::write_within;
use crate::egress::EgressLimits;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// The most bytes read and dropped after a refusal, while waiting for the client to close.
const DRAIN_BYTES: usize = 64 * 1024;

/// An answer instead of passing a request on: its status and a line for whoever reads it (the
/// agent's tool output).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) status: u16,
    pub(crate) message: String,
}

pub(super) fn refusal(status: u16, message: impl Into<String>) -> Refusal {
    Refusal { status, message: message.into() }
}

pub(super) fn bad(message: impl Into<String>) -> Refusal {
    refusal(400, message)
}

/// The reason phrase of a status the proxy answers with.
fn reason(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        403 => "Forbidden",
        408 => "Request Timeout",
        411 => "Length Required",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

/// A whole response for `r`, closing the connection.
pub(crate) fn response(r: &Refusal) -> Vec<u8> {
    let kind = if r.status == 403 { "blocked" } else { "error" };
    let body = format!("{}\n", r.message);
    format!(
        "HTTP/1.1 {} {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\
         X-Andaime-Egress: {kind}\r\n\r\n{body}",
        r.status,
        reason(r.status),
        body.len()
    )
    .into_bytes()
}

/// Answers with `r` and closes, giving a client that does not read a bounded time.
pub(crate) async fn reply<S: AsyncRead + AsyncWrite + Unpin>(client: &mut S, r: &Refusal, limits: &EgressLimits) {
    if write_within(client, &response(r), limits.connect_timeout).await.is_err() {
        return;
    }
    let _ = tokio::time::timeout(limits.connect_timeout, client.shutdown()).await;
    // What the client still sends is read and dropped until it closes too, within bounds:
    // closing with input unread resets the connection, and the client could lose the answer.
    let drain = async {
        let mut buf = [0u8; 4096];
        let mut left = DRAIN_BYTES;
        while left > 0 {
            match client.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => left = left.saturating_sub(n),
            }
        }
    };
    let _ = tokio::time::timeout(limits.head_timeout, drain).await;
}
