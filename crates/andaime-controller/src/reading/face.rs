//! What a command asks: `$PAGES_URL/https://example.org/page` answers as the site itself would.

use super::kept::{self, Page};
use super::{No, PAGES, Reader, Who, stored};
use axum::body::Body;
use axum::http::header::{AGE, ALLOW, CONTENT_TYPE, HeaderName, HeaderValue, LOCATION, RETRY_AFTER};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// How long a command waits for a page's turn before it is told to ask again.
const WAIT: Duration = Duration::from_secs(60);
/// Says whether a page comes from its site or from the store.
const FROM: HeaderName = HeaderName::from_static("x-andaime-page");

impl Reader {
    /// Answers a request for what stands `below` the address of the call with `token`.
    pub(crate) async fn answer(
        self: &Arc<Self>,
        who: &Who,
        token: &str,
        (method, below, query): (&Method, &str, Option<&str>),
        headers: &HeaderMap,
    ) -> Response {
        if !matches!(*method, Method::GET | Method::HEAD) {
            let mut response = said(StatusCode::METHOD_NOT_ALLOWED, "only_reads", "pages are only read: use GET", None);
            response.headers_mut().insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
            return response;
        }
        let Some(url) = address(below, query) else {
            let text =
                format!("put the whole address of a page behind it: ${}/https://example.org/page", super::PAGES_ENV);
            return said(StatusCode::BAD_REQUEST, "no_address", &text, None);
        };
        let only_stored = stored::is_asked_for(headers);
        let read = if only_stored { self.stored_only(&url, who).await } else { self.read(&url, who, WAIT).await };
        match read {
            Ok(read) => passed(read.page, read.from_store, token, *method == Method::HEAD),
            Err(no) => {
                tracing::info!(reading = %self.limit.name, by = %who.by, code = no.code(), "a page was not read");
                let later = no.later();
                let status = StatusCode::from_u16(no.status()).unwrap_or(StatusCode::FORBIDDEN);
                said(status, no.code(), &no.told(), later)
            }
        }
    }
}

/// The address of the page a request is for. Some programs make one `/` of two.
fn address(below: &str, query: Option<&str>) -> Option<Url> {
    let raw = below.trim_start_matches('/');
    let (scheme, rest) = raw.split_once(':').filter(|(scheme, _)| matches!(*scheme, "http" | "https"))?;
    let mut url = Url::parse(&format!("{scheme}://{}", rest.trim_start_matches('/'))).ok()?;
    if query.is_some() {
        url.set_query(query);
    }
    Some(url)
}

/// A page as its site gave it. One that moved leads to the same place through here.
fn passed(page: Page, from_store: bool, token: &str, head: bool) -> Response {
    let secs = kept::age(&page).as_secs();
    let Page { said, body } = page;
    let mut response = Response::new(if head { Body::empty() } else { Body::from(body) });
    *response.status_mut() = StatusCode::from_u16(said.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let moved = said.location.map(|to| format!("/{token}/{PAGES}/{to}"));
    for (name, value) in [(CONTENT_TYPE, said.content_type), (LOCATION, moved)] {
        if let Some(value) = value.and_then(|v| HeaderValue::from_str(&v).ok()) {
            response.headers_mut().insert(name, value);
        }
    }
    response
        .headers_mut()
        .insert(FROM, HeaderValue::from_static(if from_store { "from the store" } else { "from the site" }));
    response.headers_mut().insert(AGE, HeaderValue::from(secs));
    response
}

/// An answer that is not the site's.
fn said(status: StatusCode, code: &str, error: &str, later: Option<u64>) -> Response {
    let mut response = (status, axum::Json(json!({"error": error, "code": code, "from": "andaime"}))).into_response();
    if let Some(secs) = later {
        response.headers_mut().insert(RETRY_AFTER, HeaderValue::from(secs));
    }
    response
}

impl No {
    /// A word for programs.
    pub(crate) const fn code(&self) -> &'static str {
        match self {
            Self::Url(_) => "bad_address",
            Self::NotYet => "try_again",
            Self::NotListed { .. } => "not_on_the_list",
            Self::Stopped { .. } => "refused_by_the_site",
            Self::Spent { .. } => "no_pages_left",
            Self::NotAPage { .. } => "not_a_web_page",
            Self::Robots { .. } => "robots_txt",
            Self::Waiting { .. } | Self::Full { .. } => "wait",
            Self::Failed { .. } => "no_answer",
            Self::TooLarge { .. } => "too_large",
            Self::NotStored { .. } => "not_in_the_store",
        }
    }

    const fn status(&self) -> u16 {
        match self {
            Self::Url(_) => 400,
            Self::NotListed { .. } | Self::Stopped { .. } | Self::Spent { .. } | Self::Robots { .. } => 403,
            Self::NotAPage { .. } => 415,
            Self::NotYet | Self::Waiting { .. } | Self::Full { .. } => 503,
            Self::Failed { .. } => 502,
            Self::TooLarge { .. } => 413,
            Self::NotStored { .. } => 504,
        }
    }

    /// In how many seconds asking again is worth it, where it is.
    const fn later(&self) -> Option<u64> {
        match self {
            Self::NotYet => Some(5),
            Self::Waiting { secs, .. } | Self::Full { secs, .. } => Some(*secs),
            _ => None,
        }
    }

    /// Whether the page is on its way: nothing is wrong, it is only too early.
    pub(crate) const fn only_waits(&self) -> bool {
        self.later().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_behind_ours() {
        for (below, query, url) in [
            ("/https://example.org/a%20b/c", None, "https://example.org/a%20b/c"),
            ("/https:/example.org/a", Some("x=1&y=%2F"), "https://example.org/a?x=1&y=%2F"),
            ("/http://example.org:8080", None, "http://example.org:8080/"),
        ] {
            assert_eq!(address(below, query).unwrap().as_str(), url);
        }
        for below in ["", "/", "/example.org/a", "/ftp://example.org/", "/file:///etc/passwd", "/https://"] {
            assert_eq!(address(below, None), None, "{below}");
        }
    }
}
