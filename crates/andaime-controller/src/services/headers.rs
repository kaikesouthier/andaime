//! Which headers pass between a caller and a service, and where the key goes.

use andaime_core::Mask;
use axum::http::header::{ACCEPT_ENCODING, CONNECTION, CONTENT_LENGTH, HOST};
use axum::http::{HeaderMap, HeaderName, HeaderValue};

/// Whether a header is about one connection, not about the request or the answer.
pub(super) fn of_the_connection(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "expect"
    )
}

/// Whether a header makes some servers take the request for another one than its first line says:
/// `allow` would be checked against the wrong method or path.
fn changes_the_request(name: &str) -> bool {
    matches!(
        name,
        "x-http-method" | "x-http-method-override" | "x-method-override" | "x-original-url" | "x-rewrite-url"
    )
}

/// A header's name as servers that turn it into a variable see it: `X_Api_Key` is `X-Api-Key`.
fn plain(name: &HeaderName) -> String {
    name.as_str().replace('_', "-")
}

/// The headers `connection` names: they are about the connection too.
fn named(headers: &HeaderMap) -> Vec<String> {
    let names = headers.get_all(CONNECTION).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(','));
    names.map(|n| n.trim().to_ascii_lowercase()).filter(|n| !n.is_empty()).collect()
}

/// The headers of a caller's request as the service gets them, with the key.
pub(super) fn to_service(caller: &HeaderMap, name: &HeaderName, key: &HeaderValue) -> HeaderMap {
    let named = named(caller);
    let mut out = HeaderMap::with_capacity(caller.len() + 1);
    for (header, value) in caller {
        let as_seen = plain(header);
        let dropped = of_the_connection(&as_seen)
            || changes_the_request(&as_seen)
            || named.contains(&header.as_str().to_owned())
            || as_seen == plain(name)
            // The first is the service's, the second is set with the body.
            || matches!(*header, HOST | CONTENT_LENGTH);
        if !dropped {
            out.append(header.clone(), value.clone());
        }
    }
    // An answer that is packed cannot be looked through for the key.
    out.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    let mut key = key.clone();
    key.set_sensitive(true);
    out.insert(name.clone(), key);
    out
}

/// Whether a header says something about the answer itself. The others may be about the account
/// the key is of: its name, what it has left, a session for it.
fn describes_the_answer(name: &str) -> bool {
    name.starts_with("content-")
        || matches!(
            name,
            "accept-ranges"
                | "age"
                | "allow"
                | "cache-control"
                | "date"
                | "etag"
                | "expires"
                | "last-modified"
                | "link"
                | "location"
                | "pragma"
                | "retry-after"
                | "vary"
        )
}

/// The headers of a service's answer as the caller gets them, without the key: those that describe
/// the answer, and those in `also`.
pub(super) fn to_caller(service: &HeaderMap, also: &[HeaderName], mask: &Mask) -> HeaderMap {
    let named = named(service);
    let mut out = HeaderMap::with_capacity(service.len());
    for (header, value) in service {
        let wanted = describes_the_answer(header.as_str()) || also.contains(header);
        if !wanted || of_the_connection(header.as_str()) || named.contains(&header.as_str().to_owned()) {
            continue;
        }
        let value = if mask.finds(value.as_bytes()) {
            let mut mask = mask.clone();
            let mut clean = mask.push(value.as_bytes());
            clean.append(&mut mask.finish());
            HeaderValue::from_bytes(&clean).unwrap_or_else(|_| HeaderValue::from_static("*"))
        } else {
            value.clone()
        };
        out.append(header.clone(), value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(HeaderName::from_static(name), HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn the_key_takes_the_place_of_whatever_the_caller_sent_in_its_header() {
        let caller = map(&[
            ("x-api-key", "mine"),
            ("x_api_key", "mine"),
            ("x-api-key", "again"),
            ("host", "127.0.0.1:7311"),
            ("content-length", "3"),
            ("cookie", "a=b"),
            ("authorization", "Bearer other"),
            ("accept", "application/json"),
            ("accept-encoding", "gzip"),
            ("connection", "close, X-Hop"),
            ("x-hop", "1"),
            ("transfer-encoding", "chunked"),
            ("x-http-method-override", "DELETE"),
            ("x_http_method_override", "DELETE"),
            ("x-original-url", "/admin"),
        ]);
        let sent = to_service(&caller, &HeaderName::from_static("x-api-key"), &HeaderValue::from_static("k3y"));
        let keys: Vec<_> = sent.get_all("x-api-key").iter().collect();
        assert_eq!(keys, ["k3y"]);
        assert!(!format!("{sent:?}").contains("k3y"), "the key is not printed");
        let mut names: Vec<&str> = sent.keys().map(HeaderName::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["accept", "accept-encoding", "authorization", "cookie", "x-api-key"]);
        assert_eq!(sent["accept-encoding"], "identity");
    }

    #[test]
    fn an_answer_loses_the_key_and_what_is_about_the_connection() {
        let service = map(&[
            ("x-you-sent", "key=k3y-of-the-service;"),
            ("connection", "keep-alive"),
            ("keep-alive", "timeout=5"),
            ("content-type", "text/plain"),
            ("location", "/login?key=k3y-of-the-service"),
            ("set-cookie", "session=of-the-account"),
            ("x-account", "owner@example.com"),
            ("x-credits-left", "17"),
        ]);
        let mask = Mask::new(["k3y-of-the-service"]);
        let names = |got: &HeaderMap| {
            let mut names: Vec<String> = got.keys().map(ToString::to_string).collect();
            names.sort_unstable();
            names
        };
        let got = to_caller(&service, &[], &mask);
        assert_eq!(names(&got), ["content-type", "location"]);
        assert_eq!(got["location"], "/login?key=******************");
        let got = to_caller(&service, &[HeaderName::from_static("x-you-sent")], &mask);
        assert_eq!(names(&got), ["content-type", "location", "x-you-sent"]);
        assert_eq!(got["x-you-sent"], "key=******************;");
    }
}
