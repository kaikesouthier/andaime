//! Clones, fetches and pushes of the workers over HTTP, through `git http-backend`.

use super::{MAX_STDERR, Repos, valid_project};
use crate::serve::Peer;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_util::io::ReaderStream;

/// A clone, fetch or push gets this long.
const BACKEND_TIMEOUT: Duration = Duration::from_secs(1800);
/// The most a push may send.
const MAX_REQUEST_BYTES: u64 = 1 << 30;
/// What git answers is passed on in pieces of up to so many bytes: all that a pipe holds. With small
/// ones a few checkouts of a large project keep a processor busy with nothing but reading.
const PIECE: usize = 64 * 1024;
/// The CGI header block of `git http-backend`, at most.
const MAX_CGI_HEAD: usize = 16 * 1024;

/// One request for the git backend.
pub struct GitRequest {
    pub worker: String,
    pub peer: Peer,
    pub method: Method,
    /// After `/v1/git`: `/<project>.git/info/refs`.
    pub path: String,
    pub query: Option<String>,
    pub headers: HeaderMap,
    pub body: Body,
}

impl Repos {
    /// Serves one smart-HTTP request (`info/refs`, `git-upload-pack`, `git-receive-pack`) for
    /// `worker` through `git http-backend`. Anything else is 404: the dumb protocol is off.
    pub async fn http(&self, req: GitRequest) -> Response {
        let Some(path_info) = smart_path(&req.method, &req.path, req.query.as_deref()) else {
            return (StatusCode::NOT_FOUND, "not a git smart-HTTP path").into_response();
        };
        let project =
            path_info.trim_start_matches('/').split_once(".git/").map(|(p, _)| p.to_owned()).unwrap_or_default();
        if self.existing(&project).is_err() {
            return (StatusCode::NOT_FOUND, "no such repository").into_response();
        }
        let Ok(permit) = Arc::clone(&self.backends).acquire_owned().await else {
            return (StatusCode::SERVICE_UNAVAILABLE, "shutting down").into_response();
        };
        let mut cmd = self.command(None);
        cmd.arg("http-backend")
            .stdin(Stdio::piped())
            .env("GIT_PROJECT_ROOT", &self.root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("PATH_INFO", &path_info)
            .env("REQUEST_METHOD", req.method.as_str())
            .env("QUERY_STRING", req.query.as_deref().unwrap_or(""))
            .env("REMOTE_USER", &req.worker)
            .env("REMOTE_ADDR", req.peer.addr.ip().to_string());
        for (header, var) in [
            ("content-type", "CONTENT_TYPE"),
            ("content-length", "CONTENT_LENGTH"),
            ("content-encoding", "HTTP_CONTENT_ENCODING"),
            ("git-protocol", "GIT_PROTOCOL"),
        ] {
            if let Some(v) = req.headers.get(header).and_then(|v| v.to_str().ok()).filter(|v| v.len() <= 256) {
                cmd.env(var, v);
            }
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "could not start git http-backend");
                return (StatusCode::INTERNAL_SERVER_ERROR, "git is not available").into_response();
            }
        };
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return (StatusCode::INTERNAL_SERVER_ERROR, "git http-backend has no pipes").into_response();
        };
        tokio::spawn(feed(req.body, stdin));
        let worker = req.worker.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let mut err = Vec::new();
            let mut stderr = stderr.take(u64::try_from(MAX_STDERR).unwrap_or(u64::MAX));
            let read = async {
                let _ = stderr.read_to_end(&mut err).await;
                child.wait().await
            };
            match tokio::time::timeout(BACKEND_TIMEOUT, read).await {
                Ok(Ok(status)) if status.success() => {}
                Ok(Ok(status)) => {
                    let message = String::from_utf8_lossy(&err);
                    tracing::warn!(%worker, %status, error = %message.trim(), "git http-backend failed");
                }
                Ok(Err(e)) => tracing::warn!(%worker, error = %e, "could not wait for git http-backend"),
                Err(_) => {
                    tracing::warn!(%worker, "git http-backend took too long; stopping it");
                    let _ = child.kill().await;
                }
            }
        });
        let mut out = BufReader::new(stdout);
        match cgi_head(&mut out).await {
            Ok((status, headers)) => {
                let mut res = Response::new(Body::from_stream(ReaderStream::with_capacity(out, PIECE)));
                *res.status_mut() = status;
                *res.headers_mut() = headers;
                res
            }
            Err(e) => {
                tracing::warn!(error = %e, "git http-backend answered badly");
                (StatusCode::BAD_GATEWAY, "git http-backend answered badly").into_response()
            }
        }
    }
}

/// The `PATH_INFO` for a smart-HTTP request, or `None` for anything else.
fn smart_path(method: &Method, path: &str, query: Option<&str>) -> Option<String> {
    let rest = path.strip_prefix('/')?;
    let (project, action) = rest.split_once(".git/")?;
    if !valid_project(project) {
        return None;
    }
    let ok = match action {
        "info/refs" => {
            *method == Method::GET && matches!(query, Some("service=git-upload-pack" | "service=git-receive-pack"))
        }
        "git-upload-pack" | "git-receive-pack" => *method == Method::POST,
        _ => false,
    };
    ok.then(|| format!("/{project}.git/{action}"))
}

/// Copies the request body into git's input, up to [`MAX_REQUEST_BYTES`].
async fn feed(body: Body, mut stdin: tokio::process::ChildStdin) {
    let mut stream = body.into_data_stream();
    let mut sent: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else { return };
        sent = sent.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if sent > MAX_REQUEST_BYTES {
            tracing::warn!("a push was larger than {MAX_REQUEST_BYTES} bytes; cut off");
            return;
        }
        if stdin.write_all(&chunk).await.is_err() {
            return;
        }
    }
    let _ = stdin.shutdown().await;
}

/// Reads the CGI header block: the status and the headers to pass on.
async fn cgi_head<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R) -> std::io::Result<(StatusCode, HeaderMap)> {
    let bad = |what: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, what.to_owned());
    let mut status = StatusCode::OK;
    let mut headers = HeaderMap::new();
    let mut read = 0usize;
    let mut line = String::new();
    loop {
        line.clear();
        let n = r.read_line(&mut line).await?;
        read += n;
        if n == 0 {
            return Err(bad("the header block ended early"));
        }
        if read > MAX_CGI_HEAD {
            return Err(bad("the header block is too long"));
        }
        let l = line.trim_end_matches(['\r', '\n']);
        if l.is_empty() {
            return Ok((status, headers));
        }
        let (name, value) = l.split_once(':').ok_or_else(|| bad("a header line has no colon"))?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("status") {
            let code = value.split_whitespace().next().unwrap_or_default();
            status =
                code.parse::<u16>().ok().and_then(|c| StatusCode::from_u16(c).ok()).ok_or_else(|| bad("bad status"))?;
        } else {
            let name = HeaderName::from_bytes(name.trim().as_bytes()).map_err(|_| bad("bad header name"))?;
            let value = HeaderValue::from_str(value).map_err(|_| bad("bad header value"))?;
            headers.append(name, value);
        }
    }
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;
