//! The address of a call's service, and the head of a request that has one.

use super::Relay;
use andaime_proto::{SERVICE_PATH, is_service_name, is_service_token};
use hyper::header::CONNECTION;
use hyper::{HeaderMap, Uri};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The head of a request that reached the egress proxy, if it is meant for the relay: one with an
/// address of a call as its path, sent to the proxy as to a server. A client that sends everything
/// to its proxy writes the whole URL, which becomes that path.
pub(crate) fn for_the_relay(head: &[u8]) -> Option<Vec<u8>> {
    let end = head.windows(2).position(|w| w == b"\r\n")?;
    let (line, rest) = head.split_at_checked(end)?;
    let mut words = std::str::from_utf8(line).ok()?.split(' ');
    let (method, target, version) = (words.next()?, words.next()?, words.next()?);
    let path = target.strip_prefix(Relay::through_the_proxy().as_str()).unwrap_or(target);
    addressed(&path.parse().ok()?)?;
    let mut head = format!("{method} {path} {version}").into_bytes();
    head.extend_from_slice(rest);
    Some(head)
}

/// Where a request goes at the controller, if its path is a call's address: `/<token>/<service>`
/// and whatever follows. An absolute URL is none.
pub(super) fn addressed(uri: &Uri) -> Option<Uri> {
    if uri.scheme().is_some() || uri.authority().is_some() {
        return None;
    }
    let mut parts = uri.path().strip_prefix('/')?.splitn(3, '/');
    let (token, service) = (parts.next()?, parts.next()?);
    if !is_service_token(token) || !is_service_name(service) {
        return None;
    }
    format!("{SERVICE_PATH}{}", uri.path_and_query()?).parse().ok()
}

/// Takes out what is about one connection only: the next one has its own.
pub(super) fn without_connection(headers: &mut HeaderMap) {
    let named: Vec<String> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        .collect();
    let own = [
        "connection",
        "expect",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ];
    for name in own.into_iter().chain(named.iter().map(String::as_str)) {
        // `Connection: content-length` is no reason to forget how long the body is.
        if name != "content-length" {
            headers.remove(name);
        }
    }
}

/// A connection some of which was read already: that comes first again.
pub(crate) struct Rewound<S> {
    pub(crate) first: Vec<u8>,
    pub(crate) rest: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for Rewound<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        if self.first.is_empty() {
            return Pin::new(&mut self.rest).poll_read(cx, buf);
        }
        let n = self.first.len().min(buf.remaining());
        let now: Vec<u8> = self.first.drain(..n).collect();
        buf.put_slice(&now);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Rewound<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.rest).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.rest).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.rest).poll_shutdown(cx)
    }
}
