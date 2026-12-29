//! One plain HTTP request passed on: the rest of its body one way, the host's answer the other.

use super::pipe::{Activity, Watched};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// Passes the rest of one request's body (`body` bytes) to the host, and the host's answer to
/// the client until the host is done, or nothing moved for `idle`. Whatever more the client
/// sends is read and dropped; when it closes its side, so does the proxy towards the host.
pub(super) async fn forward_one<C, U>(client: C, upstream: U, body: u64, idle: Duration)
where
    C: AsyncRead + AsyncWrite + Unpin + Send,
    U: AsyncRead + AsyncWrite + Unpin + Send,
{
    let activity = Activity::new();
    let (mut client_r, mut client_w) = tokio::io::split(Watched { inner: client, activity: &activity });
    let (mut host_r, mut host_w) = tokio::io::split(Watched { inner: upstream, activity: &activity });
    let request = async {
        if tokio::io::copy(&mut (&mut client_r).take(body), &mut host_w).await.is_err() {
            return;
        }
        let _ = tokio::io::copy(&mut client_r, &mut tokio::io::sink()).await;
        let _ = host_w.shutdown().await;
        // The answer decides when the exchange ends.
        std::future::pending::<()>().await;
    };
    let answer = async {
        if let Err(e) = forward_response(&mut host_r, &mut client_w).await {
            tracing::trace!(error = %e, "a forwarded answer ended with an error");
        }
        let _ = client_w.shutdown().await;
    };
    tokio::select! {
        () = answer => {}
        () = request => {}
        () = activity.idle_for(idle) => tracing::debug!("closed a forwarded request that sat idle"),
    }
}

/// Copies the host's answer to the client, removing the proxy's own `X-Andaime-Egress` field
/// from the response head: an origin that sends it cannot make the answer look like the proxy's
/// refusal. Everything else (the body included) passes as it is.
async fn forward_response<R, W>(from: &mut R, to: &mut W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut filter = ResponseFilter::fresh();
    let mut buf = [0u8; 8192];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            let mut tail = Vec::new();
            filter.finish(&mut tail);
            if !tail.is_empty() {
                to.write_all(&tail).await?;
            }
            break;
        }
        let out = filter.push(buf.get(..n).unwrap_or_default());
        if !out.is_empty() {
            to.write_all(&out).await?;
        }
    }
    to.flush().await
}

/// Streaming filter for one HTTP response head: drops every `X-Andaime-Egress` header field
/// (any case) and passes the rest of the head and the body through unchanged.
#[derive(Debug, Default)]
pub(super) struct ResponseFilter {
    /// The blank line ending the head has passed: everything is body.
    in_body: bool,
    /// Skipping the rest of a forbidden header line.
    skip: bool,
    /// The current line's verdict is known (not skipping): pass through.
    decided: bool,
    /// Bytes of a possible header name at the start of a line, not yet classified.
    pending: Vec<u8>,
    /// Nothing but the line's CR has been seen yet (so CRLF immediately ends the head).
    line_empty: bool,
    /// The previous line was dropped: a folded continuation of it is dropped too.
    fold: bool,
}

/// The internal header naming the egress proxy's verdict; never forwarded from an origin.
const TRUSTED_HEADER: &[u8] = b"x-andaime-egress";

impl ResponseFilter {
    /// Starts a fresh head with an empty first line.
    pub(super) fn fresh() -> Self {
        Self { line_empty: true, ..Self::default() }
    }

    fn reset_line(&mut self) {
        self.skip = false;
        self.decided = false;
        self.pending.clear();
        self.line_empty = true;
    }

    pub(super) fn push(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        for &b in data {
            if self.in_body {
                out.push(b);
                continue;
            }
            if self.skip {
                if b == b'\n' {
                    self.reset_line();
                }
                continue;
            }
            if self.decided {
                out.push(b);
                if b == b'\n' {
                    self.reset_line();
                }
                continue;
            }
            if b == b':' {
                if self.pending.eq_ignore_ascii_case(TRUSTED_HEADER) {
                    self.pending.clear();
                    self.skip = true;
                    self.fold = true;
                } else {
                    out.extend_from_slice(&self.pending);
                    self.pending.clear();
                    out.push(b);
                    self.decided = true;
                }
                self.line_empty = false;
                continue;
            }
            // A folded continuation of a dropped field goes with it.
            if self.line_empty && (b == b' ' || b == b'\t') && self.fold {
                self.skip = true;
                self.line_empty = false;
                continue;
            }
            if self.line_empty && b != b' ' && b != b'\t' && b != b'\r' && b != b'\n' {
                self.fold = false;
            }
            if b == b'\r' || b == b'\n' {
                out.extend_from_slice(&self.pending);
                self.pending.clear();
                out.push(b);
                if b == b'\n' {
                    let empty = self.line_empty;
                    self.reset_line();
                    if empty {
                        self.in_body = true;
                    }
                }
                continue;
            }
            let name_byte = b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
            if name_byte && self.pending.len() < TRUSTED_HEADER.len() + 1 {
                self.pending.push(b);
                self.line_empty = false;
            } else {
                out.extend_from_slice(&self.pending);
                self.pending.clear();
                out.push(b);
                self.decided = true;
                self.line_empty = false;
            }
        }
        out
    }

    pub(super) fn finish(&mut self, out: &mut Vec<u8>) {
        if !self.in_body && !self.skip {
            out.extend_from_slice(&self.pending);
        }
        self.pending.clear();
    }
}
