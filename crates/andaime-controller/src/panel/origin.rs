//! Where a request comes from: its cookie, its page, and what the browser may do with the answer.

use super::COOKIE;
use crate::packed;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::middleware;
use axum::response::Response;

pub(crate) fn eq_constant_time(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub(crate) fn cookie_value(headers: &HeaderMap) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == COOKIE && !v.is_empty()).then(|| v.to_owned())
    })
}

pub(super) async fn security_headers(req: axum::extract::Request, next: middleware::Next) -> Response {
    let api = req.uri().path().starts_with("/api/");
    // Only what is read: the answer to a change may hold a token, and whoever makes a browser ask
    // again and again must not learn it from how well it packs.
    let packs = api && req.method() == axum::http::Method::GET && packed::accepted(req.headers());
    let mut resp = next.run(req).await;
    if packs {
        resp = packed::answer(resp).await;
    }
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data:; connect-src 'self'; \
             frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        ),
    );
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::HeaderName::from_static("cross-origin-opener-policy"), HeaderValue::from_static("same-origin"));
    // Browsers ignore it over plain HTTP, so it is safe to send behind a proxy too.
    h.insert(header::STRICT_TRANSPORT_SECURITY, HeaderValue::from_static("max-age=31536000"));
    // Authenticated API answers (and the login answer) hold tokens and live state: never cache
    // them. The embedded files keep their ETag revalidation from `assets::response`, and a
    // picture, which never changes, says itself how long its reader may keep it.
    if api && !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        h.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    }
    resp
}

/// Whether a browser's `Origin` is the panel's own: its host and port match the `Host` the
/// request was sent to. A proxy in front of the panel must pass `Host` through.
pub(crate) fn same_origin(headers: &HeaderMap) -> bool {
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let (Some(origin), Some(host)) = (header(header::ORIGIN), header(header::HOST)) else { return false };
    same_origin_str(origin, host)
}

/// Same check for an already-extracted origin string (used for `Referer`).
pub(crate) fn same_origin_with_origin(origin: &str, headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else { return false };
    same_origin_str(origin, host)
}

fn same_origin_str(origin: &str, host: &str) -> bool {
    // Plain HTTP only for a panel on this machine: elsewhere the browser reaches the panel over
    // HTTPS (its own TLS or a proxy's), and a page on `http://` of the same host is not it.
    let loopback = |h: &str| {
        let name =
            h.rsplit_once(':').map_or(h, |(n, port)| if port.bytes().all(|b| b.is_ascii_digit()) { n } else { h });
        matches!(name, "localhost" | "127.0.0.1" | "[::1]")
    };
    let (authority, default_port) = if let Some(a) = origin.strip_prefix("https://") {
        (a, ":443")
    } else if let Some(a) = origin.strip_prefix("http://")
        && loopback(&host.to_ascii_lowercase())
    {
        (a, ":80")
    } else {
        return false;
    };
    let bare = |s: &str| {
        let s = s.to_ascii_lowercase();
        s.strip_suffix(default_port).map_or_else(|| s.clone(), str::to_owned)
    };
    bare(authority) == bare(host)
}
