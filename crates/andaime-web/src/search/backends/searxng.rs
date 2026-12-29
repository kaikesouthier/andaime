//! SearXNG, or a gateway that answers in its form: the owner's own search service.

use super::{by_status, json, str_of};
use crate::search::{Backend, Failure, Hit, Query, Request, Response};
use serde_json::Value;
use std::time::Duration;
use url::Url;

/// How many results more than asked for the service that is asked first is to give.
const SPARE: usize = 5;

/// How a SearXNG gateway takes the API key: the `X-API-Key` header (the usual gateway style) or
/// `Authorization: Bearer`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearxNgAuth {
    #[default]
    ApiKey,
    Bearer,
}

/// A SearXNG instance, or a gateway in front of one, through its JSON API.
///
/// A direct searched instance needs `search.formats: json` and no key (`searxng_url` pointing at
/// its base or its `/search`). A gateway may want an API key, sent only in a header and never in
/// the URL; its address may point at its `/search` endpoint (such as `/v1/search`) and is used as
/// given instead of having `search` appended.
#[derive(Clone)]
pub struct SearxNg {
    base: Url,
    key: Option<String>,
    auth: SearxNgAuth,
    /// Asked before every other service: a search API of the owner's that answers in SearXNG's form.
    first: bool,
}

impl std::fmt::Debug for SearxNg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearxNg")
            .field("base", &self.base)
            .field("key", &self.key.as_ref().map(|_| "[hidden]"))
            .field("auth", &self.auth)
            .finish()
    }
}

impl SearxNg {
    #[must_use]
    pub fn new(base: Url) -> Self {
        Self { base, key: None, auth: SearxNgAuth::ApiKey, first: false }
    }

    /// The service every search asks first ([`crate::search::Search::led_by`]).
    #[must_use]
    pub fn first(mut self) -> Self {
        self.first = true;
        self
    }

    /// Sends `key` with each request, in the header `auth` names. A blank key is ignored, so a
    /// gateway configured without its env var asks like a direct instance.
    #[must_use]
    pub fn with_key(mut self, key: &str, auth: SearxNgAuth) -> Self {
        let key = key.trim();
        self.key = (!key.is_empty()).then(|| key.to_owned());
        self.auth = auth;
        self
    }

    /// The endpoint to ask: the base as given when its path already ends in `search` (a gateway's
    /// `/v1/search`), otherwise its `/search` (a direct SearXNG server).
    fn endpoint(&self) -> Option<Url> {
        let mut url = self.base.clone();
        let path = url.path().trim_end_matches('/').to_owned();
        if path.ends_with("/search") {
            url.set_path(&path);
        } else {
            url.set_path(&format!("{path}/search"));
        }
        Some(url)
    }

    fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![("Accept".to_owned(), "application/json".to_owned())];
        if let Some(key) = self.key.as_deref().filter(|k| k.bytes().all(|b| b.is_ascii_graphic())) {
            match self.auth {
                SearxNgAuth::ApiKey => headers.push(("X-API-Key".to_owned(), key.to_owned())),
                SearxNgAuth::Bearer => headers.push(("Authorization".to_owned(), format!("Bearer {key}"))),
            }
        }
        headers
    }
}

impl Backend for SearxNg {
    fn name(&self) -> &'static str {
        if self.first { "first" } else { "searxng" }
    }

    fn general(&self) -> bool {
        true
    }

    /// 60 requests a minute at most, the usual gateway limit: one a second. The service that is asked
    /// first is asked by every agent, and says itself when that is too often.
    fn interval(&self) -> Duration {
        if self.first { Duration::from_millis(200) } else { Duration::from_secs(1) }
    }

    fn request(&self, query: &Query) -> Option<Request> {
        let mut url = self.endpoint()?;
        url.query_pairs_mut().append_pair("q", &query.with_site()).append_pair("format", "json");
        if let Some(lang) = &query.lang {
            url.query_pairs_mut().append_pair("language", lang);
        }
        if self.first {
            // A few to spare: one that is found twice must not send the search on to the others.
            url.query_pairs_mut().append_pair("count", &(query.max_results + SPARE).to_string());
        }
        Some(Request { url, headers: self.headers() })
    }

    fn parse(&self, _query: &Query, response: &Response) -> Result<Vec<Hit>, Failure> {
        match response.status {
            401 => {
                return Err(Failure::Failed(format!(
                    "refused the API key (HTTP 401): check the key named by search.{}",
                    if self.first { "first.api_key_env" } else { "searxng_api_key_env" }
                )));
            }
            403 if self.key.is_some() => {
                return Err(Failure::Failed(
                    "refused the request (HTTP 403): check the API key and its permissions".to_owned(),
                ));
            }
            403 => {
                return Err(Failure::Failed(
                    "refused JSON output (HTTP 403): add `json` to search.formats in its settings.yml".to_owned(),
                ));
            }
            _ => {}
        }
        if let Some(f) = by_status(response, "SearXNG") {
            return Err(f);
        }
        let v = json(response, "SearXNG")?;
        let items = v
            .get("results")
            .and_then(Value::as_array)
            .ok_or_else(|| Failure::Failed("the SearXNG answer has no results list".to_owned()))?;
        Ok(items
            .iter()
            .filter_map(|i| {
                let content = str_of(i, "content");
                let snippet = if content.is_empty() { str_of(i, "snippet") } else { content };
                Hit::new(str_of(i, "title"), str_of(i, "url"), snippet)
            })
            .collect())
    }
}
