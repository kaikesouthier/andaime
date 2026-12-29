//! The Brave Search API, asked with the owner's key.

use super::{by_status, get, json, retry_after, str_of};
use crate::search::{Backend, Failure, Hit, Query, Request, Response};
use serde_json::Value;
use std::time::Duration;
use url::Url;

/// The Brave Search API, with the owner's key.
pub struct Brave {
    key: String,
}

impl std::fmt::Debug for Brave {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Brave").field("key", &"[hidden]").finish()
    }
}

impl Brave {
    #[must_use]
    pub fn new(key: String) -> Self {
        Self { key }
    }
}

impl Backend for Brave {
    fn name(&self) -> &'static str {
        "brave"
    }

    fn general(&self) -> bool {
        true
    }

    fn interval(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn request(&self, query: &Query) -> Option<Request> {
        let mut url = Url::parse("https://api.search.brave.com/res/v1/web/search").ok()?;
        url.query_pairs_mut().append_pair("q", &query.with_site()).append_pair("count", "20");
        if let Some(lang) = query.language() {
            url.query_pairs_mut().append_pair("search_lang", lang);
        }
        Some(get(url, &[("Accept", "application/json"), ("X-Subscription-Token", &self.key)]))
    }

    fn parse(&self, _query: &Query, response: &Response) -> Result<Vec<Hit>, Failure> {
        match response.status {
            401 | 403 => return Err(Failure::Failed("the Brave API refused the key (HTTP 401/403)".to_owned())),
            402 => return Err(Failure::RateLimited(Some(Duration::from_secs(3600)))),
            429 => return Err(Failure::RateLimited(retry_after(response))),
            _ => {}
        }
        if let Some(f) = by_status(response, "Brave") {
            return Err(f);
        }
        let v = json(response, "Brave")?;
        let items = v.pointer("/web/results").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(items
            .iter()
            .filter_map(|i| {
                let mut text = str_of(i, "description").to_owned();
                for extra in
                    i.get("extra_snippets").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
                {
                    if text.chars().count() > 300 {
                        break;
                    }
                    text.push_str(" … ");
                    text.push_str(extra);
                }
                Hit::new(str_of(i, "title"), str_of(i, "url"), &text)
            })
            .collect())
    }
}
