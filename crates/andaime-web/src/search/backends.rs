//! The search backends: how each is asked and how its answer is read.

use super::{Backend, Failure, Hit, Query, Request, Response};
use crate::block;
use crate::dom::Dom;
use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

/// Results asked of each backend.
const PER_BACKEND: usize = 10;

fn get(url: Url, headers: &[(&str, &str)]) -> Request {
    Request { url, headers: headers.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect() }
}

fn json(response: &Response, who: &str) -> Result<Value, Failure> {
    serde_json::from_slice(&response.body)
        .map_err(|_| Failure::Failed(format!("{who} answered something that is not JSON")))
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn retry_after(response: &Response) -> Option<Duration> {
    response.header("retry-after").and_then(|v| v.trim().parse::<u64>().ok()).map(Duration::from_secs)
}

/// The failure an error status means, after a backend's own checks; `None` for success.
fn by_status(response: &Response, who: &str) -> Option<Failure> {
    let status = response.status;
    let page = response.text();
    if let Some(b) = block::detect(status, &response.headers, &page, "") {
        return Some(match b {
            block::Block::RateLimited => Failure::RateLimited(retry_after(response)),
            other => Failure::Refused(format!("{} (HTTP {status})", other.kind().replace('_', " "))),
        });
    }
    match status {
        200..=299 => None,
        408 | 500..=599 => Some(Failure::Failed(format!("{who} answered HTTP {status}"))),
        _ => Some(Failure::Failed(format!("{who} answered HTTP {status}"))),
    }
}

fn site_is(query: &Query, domain: &str) -> bool {
    query.site.as_deref().is_none_or(|s| s == domain || s.ends_with(&format!(".{domain}")))
}

/// DuckDuckGo's page for browsers without JavaScript (`html.duckduckgo.com/html/`).
#[derive(Clone, Copy, Debug, Default)]
pub struct DuckDuckGo;

impl Backend for DuckDuckGo {
    fn name(&self) -> &'static str {
        "duckduckgo"
    }

    fn general(&self) -> bool {
        true
    }

    fn interval(&self) -> Duration {
        Duration::from_secs(2)
    }

    fn request(&self, query: &Query) -> Option<Request> {
        let mut url = Url::parse("https://html.duckduckgo.com/html/").ok()?;
        url.query_pairs_mut().append_pair("q", &query.with_site());
        if let Some(lang) = query.language() {
            url.query_pairs_mut().append_pair("kl", &format!("wt-{lang}"));
        }
        Some(get(url, &[("Accept", "text/html")]))
    }

    fn parse(&self, _query: &Query, response: &Response) -> Result<Vec<Hit>, Failure> {
        let page = response.text();
        // It answers requests it does not like with HTTP 202 and a bot check.
        if response.status == 202 || page.contains("anomaly-modal") || page.contains("challenge-form") {
            return Err(Failure::Refused(format!("a bot check (HTTP {})", response.status)));
        }
        if let Some(f) = by_status(response, "DuckDuckGo") {
            return Err(f);
        }
        let dom = Dom::parse(&page);
        let mut hits = Vec::new();
        for result in dom.find_all(Dom::ROOT, |d, n| d.has_class(n, "result") && !d.has_class(n, "result--ad")) {
            let Some(link) = dom.find(result, |d, n| d.has_class(n, "result__a")) else { continue };
            let Some(url) = dom.attr(link, "href").and_then(ddg_target) else { continue };
            let snippet =
                dom.find(result, |d, n| d.has_class(n, "result__snippet")).map(|s| dom.text(s)).unwrap_or_default();
            hits.extend(Hit::new(&dom.text(link), &url, &snippet));
        }
        Ok(hits)
    }
}

/// Where a DuckDuckGo result link leads: its `/l/?uddg=` redirect unpacked; its own links (ads,
/// related searches) dropped.
fn ddg_target(href: &str) -> Option<String> {
    let full = if href.starts_with("//") { format!("https:{href}") } else { href.to_owned() };
    let url = Url::parse(&full).ok()?;
    let ddg = |u: &Url| u.host_str().is_some_and(|h| h == "duckduckgo.com" || h.ends_with(".duckduckgo.com"));
    if !ddg(&url) {
        return matches!(url.scheme(), "http" | "https").then(|| url.to_string());
    }
    if !url.path().starts_with("/l/") {
        return None;
    }
    let target = url.query_pairs().find(|(k, _)| k == "uddg").map(|(_, v)| v.into_owned())?;
    let target = Url::parse(&target).ok().filter(|t| matches!(t.scheme(), "http" | "https"))?;
    (!ddg(&target)).then(|| target.to_string())
}

/// Marginalia's public API (the shared `public` key), a search engine of the small web.
#[derive(Clone, Copy, Debug, Default)]
pub struct Marginalia;

impl Backend for Marginalia {
    fn name(&self) -> &'static str {
        "marginalia"
    }

    fn general(&self) -> bool {
        true
    }

    fn interval(&self) -> Duration {
        Duration::from_secs(2)
    }

    fn request(&self, query: &Query) -> Option<Request> {
        let mut url = Url::parse("https://api.marginalia.nu/public/search/").ok()?;
        url.path_segments_mut().ok()?.pop_if_empty().push(&query.with_site());
        url.query_pairs_mut().append_pair("count", &PER_BACKEND.to_string());
        Some(get(url, &[("Accept", "application/json")]))
    }

    fn parse(&self, _query: &Query, response: &Response) -> Result<Vec<Hit>, Failure> {
        if response.status == 503 {
            return Err(Failure::RateLimited(retry_after(response)));
        }
        if let Some(f) = by_status(response, "Marginalia") {
            return Err(f);
        }
        let v = json(response, "Marginalia")?;
        let items = v.get("results").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(items
            .iter()
            .filter_map(|i| Hit::new(str_of(i, "title"), str_of(i, "url"), str_of(i, "description")))
            .collect())
    }
}

/// Wikipedia's search API, in the query's language (English by default).
#[derive(Clone, Copy, Debug)]
pub struct Wikipedia;

impl Backend for Wikipedia {
    fn name(&self) -> &'static str {
        "wikipedia"
    }

    fn general(&self) -> bool {
        false
    }

    fn interval(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn request(&self, query: &Query) -> Option<Request> {
        if !site_is(query, "wikipedia.org") {
            return None;
        }
        let lang = query.language().unwrap_or("en");
        let mut url = Url::parse(&format!("https://{lang}.wikipedia.org/w/api.php")).ok()?;
        url.query_pairs_mut()
            .append_pair("action", "query")
            .append_pair("list", "search")
            .append_pair("srsearch", &query.text)
            .append_pair("srlimit", &PER_BACKEND.to_string())
            .append_pair("srprop", "snippet")
            .append_pair("format", "json")
            .append_pair("utf8", "1");
        Some(get(url, &[("Accept", "application/json")]))
    }

    fn parse(&self, query: &Query, response: &Response) -> Result<Vec<Hit>, Failure> {
        if let Some(f) = by_status(response, "Wikipedia") {
            return Err(f);
        }
        let v = json(response, "Wikipedia")?;
        let lang = query.language().unwrap_or("en");
        let items = v.pointer("/query/search").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(items
            .iter()
            .filter_map(|i| {
                let title = str_of(i, "title");
                let mut url = Url::parse(&format!("https://{lang}.wikipedia.org/wiki/")).ok()?;
                url.path_segments_mut().ok()?.pop_if_empty().push(&title.replace(' ', "_"));
                Hit::new(title, url.as_str(), str_of(i, "snippet"))
            })
            .collect())
    }
}

/// GitHub's repository search, without a token: 10 searches a minute, so at most one every 6 s.
#[derive(Clone, Copy, Debug, Default)]
pub struct GitHub;

impl Backend for GitHub {
    fn name(&self) -> &'static str {
        "github"
    }

    fn general(&self) -> bool {
        false
    }

    fn interval(&self) -> Duration {
        Duration::from_secs(6)
    }

    fn request(&self, query: &Query) -> Option<Request> {
        if !site_is(query, "github.com") {
            return None;
        }
        let mut url = Url::parse("https://api.github.com/search/repositories").ok()?;
        url.query_pairs_mut().append_pair("q", &query.text).append_pair("per_page", &PER_BACKEND.to_string());
        Some(get(url, &[("Accept", "application/vnd.github+json"), ("X-GitHub-Api-Version", "2022-11-28")]))
    }

    fn parse(&self, _query: &Query, response: &Response) -> Result<Vec<Hit>, Failure> {
        let exhausted = response.header("x-ratelimit-remaining").is_some_and(|r| r.trim() == "0");
        if matches!(response.status, 403 | 429) && (exhausted || response.status == 429) {
            let reset =
                response.header("x-ratelimit-reset").and_then(|r| r.trim().parse::<u64>().ok()).and_then(|at| {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
                    Some(Duration::from_secs(at.saturating_sub(now).max(1)))
                });
            return Err(Failure::RateLimited(retry_after(response).or(reset)));
        }
        if let Some(f) = by_status(response, "GitHub") {
            return Err(f);
        }
        let v = json(response, "GitHub")?;
        let items = v.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(items
            .iter()
            .filter_map(|i| {
                let mut about = str_of(i, "description").to_owned();
                let stars = i.get("stargazers_count").and_then(Value::as_u64).unwrap_or_default();
                let lang = str_of(i, "language");
                about.push_str(&format!(
                    " ({stars} stars{})",
                    if lang.is_empty() { String::new() } else { format!(", {lang}") }
                ));
                Hit::new(str_of(i, "full_name"), str_of(i, "html_url"), &about)
            })
            .collect())
    }
}

/// Stack Exchange's search (Stack Overflow), without a key: a daily quota per address, and a
/// `backoff` it may ask for.
#[derive(Clone, Copy, Debug, Default)]
pub struct StackExchange;

impl Backend for StackExchange {
    fn name(&self) -> &'static str {
        "stackexchange"
    }

    fn general(&self) -> bool {
        false
    }

    fn interval(&self) -> Duration {
        Duration::from_secs(2)
    }

    fn request(&self, query: &Query) -> Option<Request> {
        if !site_is(query, "stackoverflow.com") {
            return None;
        }
        let mut url = Url::parse("https://api.stackexchange.com/2.3/search/advanced").ok()?;
        url.query_pairs_mut()
            .append_pair("order", "desc")
            .append_pair("sort", "relevance")
            .append_pair("q", &query.text)
            .append_pair("site", "stackoverflow")
            .append_pair("pagesize", &PER_BACKEND.to_string());
        Some(get(url, &[("Accept", "application/json")]))
    }

    fn parse(&self, _query: &Query, response: &Response) -> Result<Vec<Hit>, Failure> {
        let v = serde_json::from_slice::<Value>(&response.body).unwrap_or(Value::Null);
        // Throttled: HTTP 400 with error_id 502, or the quota is gone.
        if v.get("error_id").and_then(Value::as_u64) == Some(502)
            || v.get("quota_remaining").and_then(Value::as_u64) == Some(0)
        {
            return Err(Failure::RateLimited(Some(Duration::from_secs(3600))));
        }
        if let Some(f) = by_status(response, "Stack Exchange") {
            return Err(f);
        }
        if v.is_null() {
            return Err(Failure::Failed("Stack Exchange answered something that is not JSON".to_owned()));
        }
        let items = v.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(items
            .iter()
            .filter_map(|i| {
                let score = i.get("score").and_then(Value::as_i64).unwrap_or_default();
                let answers = i.get("answer_count").and_then(Value::as_u64).unwrap_or_default();
                let answered =
                    if i.get("is_answered").and_then(Value::as_bool) == Some(true) { ", answered" } else { "" };
                let tags: Vec<&str> = i
                    .get("tags")
                    .and_then(Value::as_array)
                    .map(|t| t.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let about = format!("score {score}, {answers} answers{answered}; tags: {}", tags.join(", "));
                Hit::new(str_of(i, "title"), str_of(i, "link"), &about)
            })
            .collect())
    }
}

/// Hacker News stories, through Algolia's public search API.
#[derive(Clone, Copy, Debug, Default)]
pub struct HackerNews;

impl Backend for HackerNews {
    fn name(&self) -> &'static str {
        "hackernews"
    }

    fn general(&self) -> bool {
        false
    }

    fn interval(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn request(&self, query: &Query) -> Option<Request> {
        if !site_is(query, "news.ycombinator.com") {
            return None;
        }
        let mut url = Url::parse("https://hn.algolia.com/api/v1/search").ok()?;
        url.query_pairs_mut()
            .append_pair("query", &query.text)
            .append_pair("tags", "story")
            .append_pair("hitsPerPage", &PER_BACKEND.to_string());
        Some(get(url, &[("Accept", "application/json")]))
    }

    fn parse(&self, _query: &Query, response: &Response) -> Result<Vec<Hit>, Failure> {
        if let Some(f) = by_status(response, "Hacker News") {
            return Err(f);
        }
        let v = json(response, "Hacker News")?;
        let items = v.get("hits").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(items
            .iter()
            .filter_map(|i| {
                let id = str_of(i, "objectID");
                let thread = format!("https://news.ycombinator.com/item?id={id}");
                let url = Some(str_of(i, "url")).filter(|u| !u.is_empty()).unwrap_or(&thread);
                let points = i.get("points").and_then(Value::as_u64).unwrap_or_default();
                let comments = i.get("num_comments").and_then(Value::as_u64).unwrap_or_default();
                let about = format!("{points} points, {comments} comments on Hacker News: {thread}");
                Hit::new(str_of(i, "title"), url, &about)
            })
            .collect())
    }
}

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

    /// The service every search asks first ([`super::Search::led_by`]).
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
