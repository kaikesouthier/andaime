//! `web_search`: a query sent to several search backends, free ones first, the answers merged
//! with duplicates removed.
//!
//! - **Tiers, in order.** First the free services that need no account (DuckDuckGo's HTML page,
//!   Marginalia, and the public APIs of Wikipedia, GitHub, Stack Exchange and Hacker News), all
//!   at once; then a self-hosted SearXNG or a SearXNG gateway (with an optional API key) if one is
//!   configured; then the Brave Search API if its key is set. A later tier is asked only while the
//!   merged list is short of the results asked for, or no general web engine has answered.
//! - **Polite.** Each backend has its own pace (one request every so often, shared by every
//!   agent of the controller) and a rest after a refusal or a rate limit. A backend whose turn is
//!   too far away is skipped this time.
//! - **Honest.** Requests carry [`crate::SEARCH_AGENT`]. A backend that refuses or answers with a
//!   bot check is skipped, never retried another way. Keys travel only in headers.
//! - **Merged** by reciprocal rank fusion: a page several backends found rises; specialised
//!   APIs count less than general engines, and not at all when their results do not look like
//!   they are about the query.

mod backends;
mod http;

pub use backends::{Brave, DuckDuckGo, GitHub, HackerNews, Marginalia, SearxNg, SearxNgAuth, StackExchange, Wikipedia};
pub use http::ReqwestHttp;

use crate::pace::Pacer;
use crate::render::collapse;
use async_trait::async_trait;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

/// The most results a search returns.
pub const MAX_RESULTS: usize = 20;
/// Results when the call asks for no number.
pub const DEFAULT_RESULTS: usize = 10;
/// The longest query taken, in characters.
pub const MAX_QUERY: usize = 400;
/// The longest a backend's turn may be waited for before it is skipped.
const MAX_TURN_WAIT: Duration = Duration::from_secs(8);
/// How long a backend rests after a refusal.
const REST_REFUSED: Duration = Duration::from_secs(600);
/// How long it rests after a rate limit that named no time.
const REST_LIMITED: Duration = Duration::from_secs(60);
/// The longest rest a backend's answer may ask for.
const MAX_REST: Duration = Duration::from_secs(3600);
/// Characters of a title and of a snippet shown.
const MAX_TITLE: usize = 200;
const MAX_SNIPPET: usize = 300;
/// What one backend's answer may hold. An answer is untrusted and these end up in the report, so
/// a hostile server gets no more room than a real one uses.
const MAX_URL_CHARS: usize = 2_000;
const MAX_HITS_PER_BACKEND: usize = 100;
/// Reciprocal rank fusion's usual constant.
const RRF_K: f64 = 60.0;

/// One search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    pub max_results: usize,
    /// Only results from this site (`docs.example.org`).
    pub site: Option<String>,
    /// A language for the results (`en`, `pt-BR`).
    pub lang: Option<String>,
}

impl Query {
    /// A checked query.
    ///
    /// # Errors
    /// The message for the model: an empty query, a site that is not a host name, a language
    /// that is not a language tag.
    pub fn new(text: &str, max_results: Option<usize>, site: Option<&str>, lang: Option<&str>) -> Result<Self, String> {
        let text = collapse(text);
        if text.is_empty() {
            return Err("the query is empty".to_owned());
        }
        let text: String = text.chars().take(MAX_QUERY).collect();
        let max_results = max_results.unwrap_or(DEFAULT_RESULTS).clamp(1, MAX_RESULTS);
        let site = match site.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(s) => {
                let s = s.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/');
                let s = s.to_ascii_lowercase();
                let ok = s.len() <= 253
                    && s.contains('.')
                    && s.split('.').all(|l| {
                        !l.is_empty() && l.len() <= 63 && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    });
                if !ok {
                    return Err(format!("`{s}` is not a site's host name (such as docs.example.org)"));
                }
                Some(s)
            }
        };
        let lang = match lang.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(l) => {
                let mut parts = l.split(['-', '_']);
                let base = parts.next().unwrap_or_default();
                let region = parts.next();
                let ok = (2..=3).contains(&base.len())
                    && base.bytes().all(|b| b.is_ascii_alphabetic())
                    && region
                        .is_none_or(|r| (2..=3).contains(&r.len()) && r.bytes().all(|b| b.is_ascii_alphanumeric()))
                    && parts.next().is_none();
                if !ok {
                    return Err(format!("`{l}` is not a language tag (such as en or pt-BR)"));
                }
                Some(match region {
                    Some(r) => format!("{}-{}", base.to_ascii_lowercase(), r.to_ascii_uppercase()),
                    None => base.to_ascii_lowercase(),
                })
            }
        };
        Ok(Self { text, max_results, site, lang })
    }

    /// The query with `site:` added, for engines that take it in the query.
    #[must_use]
    pub fn with_site(&self) -> String {
        match &self.site {
            Some(site) => format!("{} site:{site}", self.text),
            None => self.text.clone(),
        }
    }

    /// The language's first part (`pt` of `pt-BR`).
    #[must_use]
    pub fn language(&self) -> Option<&str> {
        self.lang.as_deref().and_then(|l| l.split('-').next())
    }
}

/// One result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

impl Hit {
    /// A result from raw fields: an `http(s)` URL, the title and snippet cleaned of markup and
    /// cut. A missing title falls back to the URL.
    #[must_use]
    pub fn new(title: &str, url: &str, snippet: &str) -> Option<Self> {
        let parsed = Url::parse(url.trim()).ok().filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host())?;
        let url = parsed.to_string();
        let title = cut(&plain(title), MAX_TITLE);
        let title = if title.is_empty() { cut(&url, MAX_TITLE) } else { title };
        Some(Self { title, url, snippet: cut(&plain(snippet), MAX_SNIPPET) })
    }
}

/// Text from a fragment that may hold markup and entities (`<b>x</b> &amp; y`).
#[must_use]
pub fn plain(fragment: &str) -> String {
    if !fragment.contains(['<', '&']) {
        return collapse(fragment);
    }
    let dom = crate::dom::Dom::parse(fragment);
    collapse(&dom.text(crate::dom::Dom::ROOT))
}

/// `text` cut near `max` characters, at a word when one is close, with `…`.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max).collect();
    let at = head.rfind(' ').filter(|&i| head.get(..i).is_some_and(|h| h.chars().count() + 40 >= max));
    let head = at.and_then(|i| head.get(..i)).unwrap_or(&head);
    format!("{}…", head.trim_end())
}

/// Why a backend gave nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// It refused, or answered with a bot check: it rests a while.
    Refused(String),
    /// It limits our requests: it rests for the time it names, if any.
    RateLimited(Option<Duration>),
    /// Anything else: an error status, a broken answer, no connection.
    Failed(String),
}

impl Failure {
    fn describe(&self) -> String {
        match self {
            Self::Refused(why) => format!("refused: {why}"),
            Self::RateLimited(Some(d)) => format!("rate limited for {} s", d.as_secs()),
            Self::RateLimited(None) => "rate limited".to_owned(),
            Self::Failed(why) => why.clone(),
        }
    }
}

/// A request to a backend: a GET of `url` with `headers`.
#[derive(Clone, Debug)]
pub struct Request {
    pub url: Url,
    pub headers: Vec<(String, String)>,
}

/// A backend's answer.
#[derive(Clone, Debug, Default)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// The body as text (UTF-8, bad bytes replaced).
    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// How search requests reach the network: reqwest in the controller, recorded answers in tests.
#[async_trait]
pub trait Http: Send + Sync {
    /// Sends `request` and returns the answer, whatever its status.
    ///
    /// # Errors
    /// No answer: the message says why.
    async fn get(&self, request: &Request) -> Result<Response, String>;
}

/// One search service.
pub trait Backend: Send + Sync {
    fn name(&self) -> &'static str;
    /// A general web engine, rather than one site's API.
    fn general(&self) -> bool;
    /// The least time between two requests to it.
    fn interval(&self) -> Duration;
    /// The request for `query`; `None` when the backend does not fit it (a site filter for
    /// another site).
    fn request(&self, query: &Query) -> Option<Request>;
    /// Its results, in its order.
    ///
    /// # Errors
    /// Why it gave none.
    fn parse(&self, query: &Query, response: &Response) -> Result<Vec<Hit>, Failure>;
}

/// The search services in their tiers, with their pace and rests.
pub struct Search {
    http: Arc<dyn Http>,
    tiers: Vec<Vec<Arc<dyn Backend>>>,
    pacer: Pacer,
    resting: Mutex<HashMap<&'static str, (Instant, String)>>,
}

/// What one backend did for a search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Hits(usize),
    Skipped(String),
}

/// A merged result and the backends that found it.
#[derive(Clone, Debug, PartialEq)]
pub struct Merged {
    pub hit: Hit,
    pub from: Vec<&'static str>,
    score: f64,
}

/// The outcome of a search.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub results: Vec<Merged>,
    /// Each backend asked (or skipped), in order.
    pub backends: Vec<(&'static str, Answer)>,
}

impl Search {
    /// `tiers` asked in order, through `http`.
    #[must_use]
    pub fn new(http: Arc<dyn Http>, tiers: Vec<Vec<Arc<dyn Backend>>>) -> Self {
        Self { http, tiers, pacer: Pacer::new(Duration::ZERO, 16), resting: Mutex::new(HashMap::new()) }
    }

    /// The standard backends: the free ones, then SearXNG (a server or a gateway) if given, then
    /// Brave with `brave_key` if given.
    #[must_use]
    pub fn standard(http: Arc<dyn Http>, searxng: Option<SearxNg>, brave_key: Option<String>) -> Self {
        let free: Vec<Arc<dyn Backend>> = vec![
            Arc::new(DuckDuckGo),
            Arc::new(Marginalia),
            Arc::new(Wikipedia),
            Arc::new(GitHub),
            Arc::new(StackExchange),
            Arc::new(HackerNews),
        ];
        let mut tiers = vec![free];
        if let Some(searxng) = searxng {
            tiers.push(vec![Arc::new(searxng)]);
        }
        if let Some(key) = brave_key {
            tiers.push(vec![Arc::new(Brave::new(key))]);
        }
        Self::new(http, tiers)
    }

    /// The same, with `first` asked before all of them: they fill in when it fails or finds too little.
    #[must_use]
    pub fn led_by(mut self, first: Option<SearxNg>) -> Self {
        if let Some(first) = first {
            self.tiers.insert(0, vec![Arc::new(first.first())]);
        }
        self
    }

    /// The backends' names, tier by tier.
    #[must_use]
    pub fn backends(&self) -> Vec<Vec<&'static str>> {
        self.tiers.iter().map(|t| t.iter().map(|b| b.name()).collect()).collect()
    }

    /// Runs `query` through the tiers.
    pub async fn search(&self, query: &Query) -> Report {
        let mut report = Report::default();
        let mut found: Vec<(&'static str, bool, Vec<Hit>)> = Vec::new();
        for tier in &self.tiers {
            let asked = futures::future::join_all(tier.iter().map(|b| self.ask(b.as_ref(), query))).await;
            for (backend, answer) in tier.iter().zip(asked) {
                match answer {
                    Ok(hits) => {
                        report.backends.push((backend.name(), Answer::Hits(hits.len())));
                        found.push((backend.name(), backend.general(), hits));
                    }
                    Err(why) => report.backends.push((backend.name(), Answer::Skipped(why))),
                }
            }
            report.results = merge(query, &found);
            let general = found.iter().any(|(_, general, hits)| *general && !hits.is_empty());
            if report.results.len() >= query.max_results && general {
                break;
            }
        }
        report
    }

    /// One backend's results, or why it gave none.
    async fn ask(&self, backend: &dyn Backend, query: &Query) -> Result<Vec<Hit>, String> {
        let name = backend.name();
        let Some(request) = backend.request(query) else {
            return Err("does not cover this site".to_owned());
        };
        if let Some(why) = self.resting(name) {
            return Err(why);
        }
        let turn = self
            .pacer
            .turn(name, backend.interval(), MAX_TURN_WAIT)
            .await
            .map_err(|_| "busy: asked too often lately".to_owned())?;
        let response = self.http.get(&request).await;
        drop(turn);
        let response = response?;
        let failure = match backend.parse(query, &response) {
            Ok(mut hits) => {
                hits.retain(|h| h.url.len() <= MAX_URL_CHARS);
                hits.truncate(MAX_HITS_PER_BACKEND);
                return Ok(hits);
            }
            Err(f) => f,
        };
        let rest = match &failure {
            Failure::Refused(_) => Some(REST_REFUSED),
            Failure::RateLimited(d) => Some(d.unwrap_or(REST_LIMITED).min(MAX_REST)),
            Failure::Failed(_) => None,
        };
        let why = failure.describe();
        if let Some(rest) = rest {
            tracing::info!(backend = name, rest_secs = rest.as_secs(), why = %why, "a search backend rests");
            self.resting
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(name, (Instant::now() + rest, why.clone()));
        }
        Err(why)
    }

    /// Why `name` rests now, if it does.
    fn resting(&self, name: &str) -> Option<String> {
        let mut resting = self.resting.lock().unwrap_or_else(PoisonError::into_inner);
        let (until, why) = resting.get(name)?.clone();
        if until <= Instant::now() {
            resting.remove(name);
            return None;
        }
        Some(format!("resting {} s more after: {why}", until.saturating_duration_since(Instant::now()).as_secs()))
    }
}

/// What makes two URLs one page: the host without `www.`, no fragment, no tracking parameters,
/// no trailing slash, either scheme.
#[must_use]
pub fn canonical(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw) else { return raw.to_owned() };
    url.set_fragment(None);
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| {
            let k = k.to_ascii_lowercase();
            !k.starts_with("utm_") && !matches!(k.as_str(), "gclid" | "fbclid" | "msclkid" | "ref_src" | "ref")
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
    let host = url.host_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_owned();
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = url.path().trim_end_matches('/').to_owned();
    match url.query() {
        Some(q) => format!("{host}{port}{path}?{q}"),
        None => format!("{host}{port}{path}"),
    }
}

/// Words of the query that say what it is about: three letters or more, not filler or an
/// operator (`site:`, `-word`), lower case. Empty for a script without spaces between words.
fn terms(query: &str) -> Vec<String> {
    const FILLER: &[&str] = &[
        "the", "and", "for", "with", "how", "what", "why", "when", "which", "who", "are", "does", "from", "into",
        "that", "this", "best", "using", "use", "can", "you", "not", "about", "site",
    ];
    if query.chars().any(is_cjk) {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for word in query.split_whitespace() {
        let bare = word.strip_prefix('-').unwrap_or(word);
        if ["site:", "lang:", "after:", "before:", "filetype:"].iter().any(|p| bare.starts_with(p)) {
            continue;
        }
        if word.starts_with('-') && bare.chars().next().is_some_and(char::is_alphanumeric) {
            continue;
        }
        for piece in word.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            let piece = piece.to_lowercase();
            if piece.chars().count() >= 3 && !FILLER.contains(&piece.as_str()) && !out.contains(&piece) {
                out.push(piece);
            }
        }
    }
    out
}

/// Chinese, Japanese or Korean script.
fn is_cjk(c: char) -> bool {
    matches!(
        c,
        '\u{3040}'..='\u{30ff}'
            | '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{ac00}'..='\u{d7af}'
    )
}

/// Whether `hits` look like they are about `query`: one of the first five holds a quarter of the
/// query's significant words (at most three are needed, so a long question is not held to a long
/// list). Nothing to judge counts as on topic.
fn on_topic(query: &str, hits: &[Hit]) -> bool {
    let terms = terms(query);
    if terms.is_empty() || hits.is_empty() {
        return true;
    }
    let need = terms.len().min(12).div_ceil(4).max(1);
    hits.iter().take(5).any(|h| {
        let text = format!("{} {} {}", h.title, h.url, h.snippet).to_lowercase();
        terms.iter().filter(|t| text.contains(t.as_str())).count() >= need
    })
}

/// The backends' results as one list: reciprocal rank fusion, duplicates (by [`canonical`] URL)
/// joined, cut to the query's number. A result keeps the title and snippet of the backend that
/// ranked it best.
fn merge(query: &Query, found: &[(&'static str, bool, Vec<Hit>)]) -> Vec<Merged> {
    let mut by_url: HashMap<String, usize> = HashMap::new();
    let mut merged: Vec<Merged> = Vec::new();
    for (name, general, hits) in found {
        let weight = match (*general, on_topic(&query.text, hits)) {
            (true, _) => 1.0,
            (false, true) => 0.6,
            (false, false) => continue,
        };
        for (rank, hit) in hits.iter().enumerate() {
            let score = weight / (RRF_K + rank as f64 + 1.0);
            let key = canonical(&hit.url);
            if let Some(m) = by_url.get(&key).and_then(|&i| merged.get_mut(i)) {
                m.score += score;
                if !m.from.contains(name) {
                    m.from.push(name);
                }
                if m.hit.snippet.chars().count() < hit.snippet.chars().count() {
                    m.hit.snippet.clone_from(&hit.snippet);
                }
            } else {
                by_url.insert(key, merged.len());
                merged.push(Merged { hit: hit.clone(), from: vec![name], score });
            }
        }
    }
    merged.sort_by(|a, b| b.score.total_cmp(&a.score));
    merged.truncate(query.max_results);
    merged
}

/// The report as the model reads it.
#[must_use]
pub fn render(query: &Query, report: &Report) -> String {
    let mut out = format!("Search: \"{}\"", query.text);
    if let Some(site) = &query.site {
        let _ = write!(out, " (site: {site})");
    }
    if let Some(lang) = &query.lang {
        let _ = write!(out, " (language: {lang})");
    }
    out.push('\n');
    let answered: Vec<String> = report
        .backends
        .iter()
        .filter_map(|(n, a)| match a {
            Answer::Hits(k) => Some(format!("{n} ({k})")),
            Answer::Skipped(_) => None,
        })
        .collect();
    let skipped: Vec<String> = report
        .backends
        .iter()
        .filter_map(|(n, a)| match a {
            Answer::Skipped(why) => Some(format!("{n} ({why})")),
            Answer::Hits(_) => None,
        })
        .collect();
    let _ = writeln!(out, "Answered: {}", if answered.is_empty() { "none".to_owned() } else { answered.join(", ") });
    if !skipped.is_empty() {
        let _ = writeln!(out, "Skipped: {}", skipped.join("; "));
    }
    if report.results.is_empty() {
        out.push_str("\nNo results. Try other words, a shorter query, or no site filter.\n");
        return out;
    }
    for (i, m) in report.results.iter().enumerate() {
        let _ = write!(out, "\n{}. {}\n   {}\n", i + 1, m.hit.title, m.hit.url);
        if !m.hit.snippet.is_empty() {
            let _ = writeln!(out, "   {}", m.hit.snippet);
        }
        let _ = writeln!(out, "   [{}]", m.from.join(", "));
    }
    out
}

#[cfg(test)]
mod tests;
