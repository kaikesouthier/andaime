//! The body of a request: on its way to the controller, or read as a whole.

use super::answer::Refusal;
use hyper::StatusCode;
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::time::Instant;

/// When a piece of a request's body went by last. A long upload may take as long as it moves.
#[derive(Clone)]
pub(super) struct Moved(pub(super) Arc<StdMutex<Instant>>);

impl Moved {
    pub(super) fn now() -> Self {
        Self(Arc::new(StdMutex::new(Instant::now())))
    }

    fn last(&self) -> Instant {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What `ask` ends with, or `None` once nothing has moved for `within`.
    pub(super) async fn wait<T>(&self, ask: impl Future<Output = T>, within: Duration) -> Option<T> {
        let mut ask = std::pin::pin!(ask);
        loop {
            if let Ok(done) = tokio::time::timeout_at(self.last() + within, ask.as_mut()).await {
                return Some(done);
            }
            if self.last() + within <= Instant::now() {
                return None;
            }
        }
    }
}

/// The body of a request on its way to the controller.
pub(super) struct Upload {
    pub(super) body: Incoming,
    pub(super) moved: Moved,
}

impl Body for Upload {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.body).poll_frame(cx);
        if polled.is_ready() {
            *this.moved.0.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// A request's body as a whole, if it is no longer than `most`.
pub(super) async fn whole(mut body: Incoming, most: usize) -> Result<Bytes, Refusal> {
    let refusal = |status, code, error: String| Refusal { status, code, error };
    let mut all = Vec::new();
    while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        let frame = frame.map_err(|e| refusal(StatusCode::BAD_REQUEST, "broken_request", e.to_string()))?;
        if let Ok(piece) = frame.into_data() {
            all.extend_from_slice(&piece);
        }
        if all.len() > most {
            let error = format!("the request is longer than {most} bytes");
            return Err(refusal(StatusCode::PAYLOAD_TOO_LARGE, "too_long", error));
        }
    }
    Ok(all.into())
}
