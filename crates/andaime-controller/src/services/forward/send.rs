//! The way out: a request is sent to its service, and the answer passed back without the key.

use super::Refusal;
use super::check::Checked;
use super::client::why;
use super::under_way::Flight;
use crate::services::{Ready, Services, headers};
use andaime_core::Mask;
use axum::body::{Body, Bytes};
use axum::http::header::{CONTENT_ENCODING, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use futures::{Stream, StreamExt};
use std::time::Duration;

impl Services {
    /// Sends a request and passes the answer back.
    pub(super) async fn send(
        &self,
        ready: &Ready,
        method: Method,
        checked: Checked,
        flight: Flight,
    ) -> Result<Response, Refusal> {
        let name = ready.service.name.clone();
        let Checked { turn, url, key, headers, body, moved } = checked;
        let request = ready.client.http.request(method, url).headers(headers).body(body);
        let within = self.times.answer;
        // A task of its own: once a request is out it is waited for, also when its caller is gone,
        // because the place of the caller is only tidied up after it.
        let sent = tokio::spawn(async move {
            moved.note();
            let sent = moved.wait(request.send(), within).await;
            drop(flight);
            (sent, turn)
        });
        let failed = |status, code, text: String| {
            tracing::warn!(service = %name, problem = %text, "a service did not answer");
            Err(Refusal::new(status, code, format!("`{name}` did not answer: {text}")))
        };
        let (response, turn) = match sent.await {
            Ok((Some(Ok(response)), turn)) => (response, turn),
            Ok((Some(Err(e)), _)) => {
                let status = if e.is_timeout() { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::BAD_GATEWAY };
                return failed(status, "service_failed", key.mask.text(&why(&e)));
            }
            Ok((None, _)) => {
                let text = format!("nothing came within {} s", within.as_secs());
                return failed(StatusCode::GATEWAY_TIMEOUT, "service_timed_out", text);
            }
            Err(e) => return failed(StatusCode::BAD_GATEWAY, "service_failed", e.to_string()),
        };
        let packed = |v: &HeaderValue| !v.as_bytes().eq_ignore_ascii_case(b"identity");
        if response.headers().get_all(CONTENT_ENCODING).iter().any(packed) {
            let text = "its answer is compressed although it was asked not to, so it cannot be checked".to_owned();
            return failed(StatusCode::BAD_GATEWAY, "service_failed", text);
        }
        let status = response.status();
        let headers = headers::to_caller(response.headers(), &ready.service.answer_headers, &key.mask);
        let body = without_key(response.bytes_stream(), key.mask, self.times.idle).map(move |piece| {
            // Kept for as long as the answer is on its way.
            let _turn = &turn;
            piece
        });
        let mut out = Response::new(Body::from_stream(body));
        *out.status_mut() = status;
        *out.headers_mut() = headers;
        Ok(out)
    }
}

/// A service's answer, piece by piece, without the key. It ends in an error, which cuts the
/// caller's connection, if the service falls silent.
fn without_key(
    body: impl Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
    mask: Mask,
    idle: Duration,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    futures::stream::unfold(Some((Box::pin(body), mask)), move |state| async move {
        let (mut body, mut mask) = state?;
        loop {
            match tokio::time::timeout(idle, body.next()).await {
                Ok(Some(Ok(piece))) => {
                    let piece = mask.push(&piece);
                    if !piece.is_empty() {
                        return Some((Ok(piece.into()), Some((body, mask))));
                    }
                }
                Ok(None) => {
                    let rest = mask.finish();
                    return (!rest.is_empty()).then(|| (Ok(rest.into()), None));
                }
                Ok(Some(Err(e))) => return Some((Err(std::io::Error::other(why(&e))), None)),
                Err(_) => {
                    let silent = std::io::Error::new(std::io::ErrorKind::TimedOut, "the service fell silent");
                    return Some((Err(silent), None));
                }
            }
        }
    })
}
