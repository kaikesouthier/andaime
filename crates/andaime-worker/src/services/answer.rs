//! The relay's answers: its own, the controller's as they come, and files of the package mirror.

use crate::packages::{Missed, Served};
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::{CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use hyper::{Response, StatusCode};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::{OwnedSemaphorePermit, mpsc};

/// An answer of the relay itself, as short JSON like the controller's.
#[derive(Debug)]
pub(super) struct Refusal {
    pub(super) status: StatusCode,
    pub(super) code: &'static str,
    pub(super) error: String,
}

impl Refusal {
    pub(super) fn response(self) -> Response<Answer> {
        let body = serde_json::json!({"error": self.error, "code": self.code, "from": "andaime"}).to_string();
        let mut response = Response::new(Answer::Own(Some(body.into())));
        *response.status_mut() = self.status;
        response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if self.status == StatusCode::SERVICE_UNAVAILABLE {
            response.headers_mut().insert(RETRY_AFTER, HeaderValue::from_static("5"));
        }
        response
    }
}

/// Why the body of an answer broke off.
type Broken = Box<dyn std::error::Error + Send + Sync>;

/// The body of an answer: the relay's own, or the controller's as it comes.
pub(crate) enum Answer {
    Own(Option<Bytes>),
    Passed {
        body: Incoming,
        _permit: OwnedSemaphorePermit,
    },
    /// A file of the package mirror as it is read, and how much of it is left, if that is known.
    Mirrored {
        pieces: mpsc::Receiver<Result<Bytes, Missed>>,
        left: Option<u64>,
    },
}

impl From<Served> for Answer {
    fn from(served: Served) -> Self {
        match served {
            Served::Whole(bytes) => Self::Own(Some(bytes)),
            Served::Pieces(pieces, length) => Self::Mirrored { pieces, left: length },
        }
    }
}

impl Body for Answer {
    type Data = Bytes;
    type Error = Broken;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Broken>>> {
        match self.get_mut() {
            Self::Own(bytes) => Poll::Ready(bytes.take().map(|b| Ok(Frame::data(b)))),
            Self::Passed { body, .. } => Pin::new(body).poll_frame(cx).map_err(Broken::from),
            Self::Mirrored { pieces, left } => pieces.poll_recv(cx).map(|piece| {
                let piece = piece?.map_err(Broken::from);
                if let (Some(left), Ok(piece)) = (left.as_mut(), &piece) {
                    *left = left.saturating_sub(piece.len() as u64);
                }
                Some(piece.map(Frame::data))
            }),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Own(bytes) => bytes.is_none(),
            Self::Passed { body, .. } => body.is_end_stream(),
            Self::Mirrored { left, .. } => *left == Some(0),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Own(bytes) => SizeHint::with_exact(bytes.as_ref().map_or(0, |b| b.len() as u64)),
            Self::Passed { body, .. } => body.size_hint(),
            Self::Mirrored { left, .. } => left.map_or_else(SizeHint::default, SizeHint::with_exact),
        }
    }
}
