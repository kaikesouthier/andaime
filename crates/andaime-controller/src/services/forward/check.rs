//! A request held against the rules and the limits of its service, and what is sent of it.

use super::Refusal;
use super::under_way::Moved;
use crate::services::allow::Path;
use crate::services::key::Key;
use crate::services::{Ready, Services, headers};
use andaime_store::{ExecRow, now_ms};
use axum::body::Bytes;
use axum::extract::Request;
use axum::http::header::{CONTENT_LENGTH, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use futures::StreamExt;
use std::sync::Arc;
use tokio::sync::OwnedSemaphorePermit;

/// The largest body whose length its sender does not say: it is held in memory until it is whole.
const MAX_HELD: usize = 16 << 20;

/// A request that may be passed on.
pub(super) struct Checked {
    /// Held until its answer has ended.
    pub(super) turn: Option<OwnedSemaphorePermit>,
    pub(super) url: url::Url,
    pub(super) key: Key,
    pub(super) headers: HeaderMap,
    pub(super) body: reqwest::Body,
    pub(super) moved: Moved,
}

impl Services {
    /// Holds a request against the rules, and makes what is sent of it.
    pub(super) async fn check(
        &self,
        ready: &Ready,
        call: &ExecRow,
        below: &str,
        request: Request,
    ) -> Result<Checked, Refusal> {
        let service = &ready.service;
        let path = Path::parse(below).map_err(|problem| {
            Refusal::new(StatusCode::BAD_REQUEST, "bad_path", format!("{problem}: write the path plainly"))
        })?;
        let method = request.method();
        if !service.allow.iter().any(|rule| rule.allows(method, &path)) {
            return Err(Refusal {
                allowed: Some(service.allow.iter().map(ToString::to_string).collect()),
                ..Refusal::new(
                    StatusCode::FORBIDDEN,
                    "not_allowed",
                    format!("{method} {} is not allowed on `{}`", path.sent(), service.name),
                )
            });
        }
        let url = target(&service.url, &path, request.uri().query()).ok_or_else(|| {
            Refusal::new(StatusCode::BAD_REQUEST, "bad_path", "the path does not stay what it is in a URL")
        })?;
        let too_large = || {
            Refusal::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                format!("a request to `{}` may have at most {} KB", service.name, service.max_body / 1024),
            )
        };
        let length = request.headers().get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
        if length.is_some_and(|n| n > service.max_body) {
            return Err(too_large());
        }
        let key = service.key.read(&self.env).await.map_err(|problem| {
            tracing::warn!(service = %service.name, %problem, "a service cannot be used: it has no key");
            let text = format!("`{}` has no key now: only the owner can fix that", service.name);
            Refusal::new(StatusCode::SERVICE_UNAVAILABLE, "no_key", text)
        })?;
        let (head, body) = request.into_parts();
        let mut headers = headers::to_service(&head.headers, &key.name, &key.value);
        let moved = Moved::now();
        let body = match length {
            Some(0) => reqwest::Body::from(Bytes::new()),
            Some(_) => {
                let moved = moved.clone();
                reqwest::Body::wrap_stream(body.into_data_stream().inspect(move |_| moved.note()))
            }
            // Its sender did not say how long it is, and not every service takes one like that.
            None => {
                let most = service.max_body.min(MAX_HELD);
                let whole = tokio::time::timeout(self.times.answer, axum::body::to_bytes(body, most));
                let slow =
                    |_| Refusal::new(StatusCode::REQUEST_TIMEOUT, "body_too_slow", "the body did not end in time");
                let too_long = |_| {
                    if most == service.max_body {
                        return too_large();
                    }
                    let text = format!(
                        "a body of more than {} KB has to say how long it is: send it with Content-Length",
                        most / 1024
                    );
                    Refusal::new(StatusCode::LENGTH_REQUIRED, "length_required", text)
                };
                whole.await.map_err(slow)?.map_err(too_long)?.into()
            }
        };
        if let Some(n) = length {
            headers.insert(CONTENT_LENGTH, HeaderValue::from(n));
        }
        // Last: only a request that nothing but the service itself can refuse now counts.
        let turn = self.within_limits(ready, call).await?;
        Ok(Checked { turn, url, key, headers, body, moved })
    }

    /// Counts a request against the limits of its service, and holds its turn among those on their
    /// way.
    async fn within_limits(&self, ready: &Ready, call: &ExecRow) -> Result<Option<OwnedSemaphorePermit>, Refusal> {
        let service = &ready.service;
        let over = |code, limit: String, secs: u64| {
            let text = format!("`{}` takes {limit} from all its users together; ask again in {secs} s", service.name);
            Refusal::new(StatusCode::TOO_MANY_REQUESTS, code, text).retry_after(secs)
        };
        let mut turn = None;
        if let Some(turns) = &ready.client.turns {
            turn = Arc::clone(turns).try_acquire_owned().ok();
            if turn.is_none() {
                let waited = tokio::time::timeout(self.times.turn, Arc::clone(turns).acquire_owned()).await;
                let most = service.at_once.unwrap_or_default();
                let waited = waited.ok().and_then(Result::ok);
                turn = Some(waited.ok_or_else(|| over("too_many_at_once", format!("{most} requests at once"), 5))?);
                // Its call may have ended meanwhile.
                self.open_call(&call.id, &call.worker_id).await?;
            }
        }
        ready.client.take(service.per_minute).map_err(|secs| {
            over("too_many", format!("{} requests a minute", service.per_minute.unwrap_or_default()), secs)
        })?;
        self.counts.take_today(&service.name, service.per_day, now_ms()).map_err(|secs| {
            let most = service.per_day.unwrap_or_default();
            over("too_many_today", format!("{most} requests a day (from midnight UTC)"), secs)
        })?;
        if service.per_day.is_some() {
            // Before it goes: a controller that is killed must not start the day again.
            self.counts.save(&self.store).await;
        }
        Ok(turn)
    }
}

/// `path` below the address of the service, if a URL keeps it as it was checked.
fn target(service: &url::Url, path: &Path, query: Option<&str>) -> Option<url::Url> {
    let whole = format!("{}{}", service.path().trim_end_matches('/'), path.sent());
    let mut url = service.clone();
    url.set_path(&whole);
    url.set_query(query);
    (url.path() == whole && url.host() == service.host()).then_some(url)
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn the_path_goes_below_the_address_of_the_service() {
        let target = |base: &str, path: &str, query: Option<&str>| {
            target(&base.parse().unwrap(), &Path::parse(path).unwrap(), query).map(|u| u.to_string())
        };
        assert_eq!(target("https://h:8006", "/a/b", Some("c=d")).unwrap(), "https://h:8006/a/b?c=d");
        assert_eq!(target("https://h/v2/", "/a%3Bb", None).unwrap(), "https://h/v2/a%3Bb");
        assert_eq!(target("https://h/v2", "", None).unwrap(), "https://h/v2/");
    }
}
