//! One site: who waits for it, when it may be asked again, and what it said.

use super::kept::{Page, Said, keeps};
use super::robots::{self, Rules};
use super::{No, Reader, Stop, Who, lock, web, whole_secs};
use andaime_store::now_ms;
use andaime_web::block;
use axum::body::Bytes;
use flate2::read::GzDecoder;
use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE, LOCATION, RETRY_AFTER};
use serde::{Deserialize, Serialize};
use std::io::Read as _;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

/// How long a site's `robots.txt` counts before it is read again.
const ROBOTS_KEPT_MS: i64 = 24 * 3600 * 1000;
/// The most redirects of a `robots.txt` that are followed.
const ROBOTS_MOVES: usize = 5;
/// Requests that may wait for one site: at one a second, twenty minutes.
const MOST_WAITING: u64 = 1200;
/// Requests in a row without an answer after which a site is left alone.
const MOST_SILENT: u32 = 3;
/// The largest page, unpacked.
const MOST_BYTES: usize = 32 << 20;
/// How much of an answer is looked at for a bot check or a sign-in.
const LOOKED_AT: usize = 256 << 10;
/// The longest a site that asks for a pause (`Retry-After`) gets one.
const MOST_PAUSE: Duration = Duration::from_secs(3600);
/// What is asked for: a page as a reader would have it.
const ACCEPTED: &str = "text/html,application/xhtml+xml,application/json;q=0.9,text/plain;q=0.8,*/*;q=0.5";
/// The same where only web pages are read.
const ACCEPTED_PAGES: &str = "text/html,application/xhtml+xml,text/plain;q=0.8";

/// A page that is being fetched, for all who asked for it, and whether its site was asked: when its turn
/// came, the store may have had it.
pub(super) type Asked = Shared<BoxFuture<'static, Result<(Arc<Page>, bool), No>>>;

/// Whose turn it is at a site, for every limit it is read under.
#[derive(Debug, Default)]
pub(crate) struct Turn {
    /// Who holds it is the one request on its way; the others get it in the order they came.
    line: tokio::sync::Mutex<()>,
    /// When the last request went, in Unix milliseconds; 0 when none did yet.
    last_at: AtomicI64,
}

/// What a request is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum For {
    APage,
    /// It is read whatever its type is, and does not count as a page.
    Robots,
}

pub(super) struct Site {
    pub(super) host: String,
    turn: Arc<Turn>,
    waiting: AtomicU64,
    known: Mutex<Known>,
}

/// What is known of a site. It outlives the controller.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Known {
    /// The owner's pause for this site, said when it was released.
    pub(super) every_secs: Option<u32>,
    robots: Option<RobotsText>,
    /// No request may go before this, in Unix milliseconds, however long ago the last one was.
    pub(super) not_before: i64,
    pub(super) stopped: Option<Stop>,
    /// Requests in a row that got no answer.
    pub(super) silent: u32,
    pub(super) sent: u64,
    pub(super) from_store: u64,
    pub(super) refused: u64,
    pub(super) held_back: u64,
    pub(super) robots_refused: u64,
    pub(super) failed: u64,
    pub(super) last_at: Option<i64>,
}

/// A site's `robots.txt` as it was read; empty when it has none.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RobotsText {
    at: i64,
    text: String,
}

impl Known {
    fn rules(&self, robot: &str) -> Option<Rules> {
        self.robots.as_ref().map(|r| Rules::parse(&r.text, robot))
    }

    /// The site's rules, if they were read lately enough to count.
    pub(super) fn fresh_rules(&self, robot: &str) -> Option<Rules> {
        let fresh = self.robots.as_ref().is_some_and(|r| now_ms().saturating_sub(r.at) < ROBOTS_KEPT_MS);
        self.rules(robot).filter(|_| fresh)
    }

    /// The pause its `robots.txt` asks for, as it was last read.
    pub(super) fn delay(&self, robot: &str) -> Duration {
        self.rules(robot).and_then(|rules| rules.delay).unwrap_or_default()
    }
}

/// Counts a request among those that wait, until it is dropped.
struct Waits(Arc<Site>);

impl Drop for Waits {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Site {
    pub(super) fn new(turn: Arc<Turn>, host: String, known: Known) -> Self {
        Self { host, turn, waiting: AtomicU64::new(0), known: Mutex::new(known) }
    }

    pub(super) fn known(&self) -> MutexGuard<'_, Known> {
        lock(&self.known)
    }

    /// How many requests wait for it, the one on its way included.
    pub(super) fn waiting(&self) -> u64 {
        self.waiting.load(Ordering::Relaxed)
    }
}

/// An answer, whole.
struct Answer {
    page: Page,
    /// Where it says to look again, in seconds.
    retry_after: Option<u64>,
    /// The headers a bot check is known by.
    headers: Vec<(String, String)>,
}

impl Reader {
    /// The page at `url`, asked for once however many want it, and whether this is who asked first.
    ///
    /// # Errors
    /// So many wait for the site that no more are taken.
    pub(super) fn ask(self: &Arc<Self>, site: &Arc<Site>, url: &Url, who: &Who) -> Result<(Asked, bool), No> {
        let mut all = lock(&self.asked);
        if let Some(asked) = all.get(url.as_str()) {
            return Ok((asked.clone(), false));
        }
        if site.waiting() >= MOST_WAITING {
            let secs = whole_secs(self.pause(&site.host, &site.known()).saturating_mul(60));
            return Err(No::Full { host: site.host.clone(), secs });
        }
        site.waiting.fetch_add(1, Ordering::Relaxed);
        let waits = Waits(Arc::clone(site));
        let (reader, site, address, who) = (Arc::clone(self), Arc::clone(site), url.clone(), who.clone());
        let host = site.host.clone();
        // A task of its own: a request that is out is waited for also when nobody wants its answer any more,
        // since the next one may only go after it; and one that waits is worth its turn to whoever asks again.
        let fetched = tokio::spawn(async move {
            let got = reader.fetch(&site, &address, &who).await;
            // First out of the line, then out of the list: who asks now finds the page in the store.
            drop(waits);
            lock(&reader.asked).remove(address.as_str());
            got.map(|(page, fetched)| (Arc::new(page), fetched))
        });
        let asked = fetched
            .map(move |got| got.unwrap_or_else(|e| Err(No::Failed { host, why: format!("the fetch broke off: {e}") })))
            .boxed()
            .shared();
        all.insert(url.to_string(), asked.clone());
        Ok((asked, true))
    }

    /// Fetches `url` when its turn has come.
    async fn fetch(&self, site: &Site, url: &Url, who: &Who) -> Result<(Page, bool), No> {
        let _line = site.turn.line.lock().await;
        // The world went on meanwhile: the site may have been stopped, or the page fetched just before.
        if let Some(page) = self.stored(site, url).await {
            return page.map(|page| (page, false));
        }
        self.goes(site, url)?;
        if site.known().fresh_rules(self.limit.robot()).is_none() {
            self.read_robots(site, url, who).await?;
            self.goes(site, url)?;
        }
        if let Err(e) = self.counted.count(&site.host, url).await {
            tracing::error!(reading = %self.limit.name, error = %e, "a page could not be counted, so it is not asked for");
            return Err(No::Failed { host: site.host.clone(), why: "Andaime could not count the page".to_owned() });
        }
        let page = self.send(site, url, who, For::APage).await?;
        if keeps(page.said.status) {
            self.kept.put(&page).await;
        }
        let page = if self.limit.web_pages_only { only_a_page(site, page)? } else { page };
        Ok((page, true))
    }

    /// Reads the `robots.txt` of the site `url` is on. A site without one asks for nothing.
    async fn read_robots(&self, site: &Site, url: &Url, who: &Who) -> Result<(), No> {
        let failed = |why: String| Err(No::Failed { host: site.host.clone(), why });
        let Ok(mut at) = url.join("/robots.txt") else { return failed("its robots.txt has no address".into()) };
        let mut text = String::new();
        for _ in 0..=ROBOTS_MOVES {
            let page = self.send(site, &at, who, For::Robots).await?;
            match page.said.status {
                200 => text = String::from_utf8_lossy(&page.body).into_owned(),
                300..=399 => {
                    // One that is on another site would need that site's turn: it counts as none.
                    let next = page.said.location.and_then(|l| Url::parse(&l).ok());
                    if let Some(next) = next.filter(|next| next.host() == url.host()) {
                        at = next;
                        continue;
                    }
                }
                // Not known, so nothing is read: the standard has it so.
                status @ 500.. => {
                    return failed(format!("its robots.txt answered {status}, so it is not known what may be read"));
                }
                _ => {}
            }
            break;
        }
        site.known().robots = Some(RobotsText { at: now_ms(), text });
        self.note();
        Ok(())
    }

    /// Asks `site` for `url` once the pause since the last request is over, and holds what it says against
    /// the rules. Only who holds the site's line may call this.
    async fn send(&self, site: &Site, url: &Url, who: &Who, what: For) -> Result<Page, No> {
        let most = if what == For::Robots { robots::MOST } else { MOST_BYTES };
        loop {
            // Asked anew each time: what the site or the owner said meanwhile counts for this request already.
            let left = {
                let known = site.known();
                let pause = i64::try_from(self.pause(&site.host, &known).as_millis()).unwrap_or(i64::MAX);
                let last = known.last_at.unwrap_or_default().max(site.turn.last_at.load(Ordering::Relaxed));
                let turn = if last == 0 { 0 } else { last.saturating_add(pause) };
                turn.max(known.not_before).saturating_sub(now_ms())
            };
            let Ok(left @ 1..) = u64::try_from(left) else { break };
            tokio::time::sleep(Duration::from_millis(left)).await;
        }
        let (at, began) = (now_ms(), Instant::now());
        {
            let mut known = site.known();
            known.last_at = Some(at);
            known.sent += 1;
        }
        site.turn.last_at.store(at, Ordering::Relaxed);
        self.note();
        let got = tokio::time::timeout(self.how.answer, self.get(url, most, what)).await;
        let took = began.elapsed();
        let host = || site.host.clone();
        let log = |answer: &str, bytes: usize| self.log((site, url, who), answer, bytes, (at, took));
        let answer = match got {
            Ok(Ok(answer)) => answer,
            Ok(Err(Broke::TooLarge)) => {
                log("too large", 0);
                site.known().silent = 0;
                return Err(No::TooLarge { host: host(), most_mb: most >> 20 });
            }
            Ok(Err(Broke::NoWay(why))) => {
                log("no connection", 0);
                return Err(self.stop(site, url, format!("it does not connect ({why})"), false).await);
            }
            other => {
                let why = match other {
                    Ok(Err(Broke::Off(why))) => why,
                    _ => format!("nothing whole came within {} s", self.how.answer.as_secs()),
                };
                log("no answer", 0);
                let silent = {
                    let mut known = site.known();
                    known.failed += 1;
                    known.silent += 1;
                    known.silent
                };
                if silent >= MOST_SILENT {
                    let why = format!("{silent} requests in a row got no whole answer (the last: {why})");
                    return Err(self.stop(site, url, why, false).await);
                }
                return Err(No::Failed { host: host(), why });
            }
        };
        let Answer { page, retry_after, headers } = answer;
        let status = page.said.status;
        let dropped = page.said.dropped.as_ref().map(|what| format!("{status} dropped: {what}"));
        log(&dropped.unwrap_or_else(|| status.to_string()), page.body.len());
        site.known().silent = 0;
        // Only a page is held to the refusal and sign-in rules: a `robots.txt` that answers
        // 401, 403 or any other 4xx is unavailable, which RFC 9309 takes as allowing access;
        // a 5xx is handled in `read_robots` and blocks until it is reachable again.
        if what == For::APage {
            let start = String::from_utf8_lossy(page.body.get(..page.body.len().min(LOOKED_AT)).unwrap_or_default());
            let check = block::detect(status, &headers, &start, web::title(&start));
            let sign_in = || web::sign_in(url, &page.said, &start).filter(|_| self.limit.refusals_are_final);
            if let Some(why) = refused(status, check.as_ref()).or_else(sign_in) {
                return Err(self.stop(site, url, why, true).await);
            }
        }
        if let Some(secs) = retry_after.filter(|_| status >= 500) {
            let pause = Duration::from_secs(secs).min(MOST_PAUSE).as_millis();
            let mut known = site.known();
            known.not_before = known.not_before.max(now_ms().saturating_add(i64::try_from(pause).unwrap_or(i64::MAX)));
        }
        Ok(page)
    }

    /// Leaves `site` alone from now on: what is said to who asked. `refused`: it said no itself.
    async fn stop(&self, site: &Site, url: &Url, why: String, refused: bool) -> No {
        let stop = Stop { at: now_ms(), why, url: url.to_string(), refused };
        let for_good = self.for_good(&stop);
        {
            let mut known = site.known();
            known.refused += 1;
            known.stopped = Some(stop.clone());
        }
        tracing::warn!(reading = %self.limit.name, site = %site.host, why = %stop.why, for_good, "a site is left alone until the owner releases it, or for good");
        self.note();
        // Now: a controller that is killed must not go on asking it.
        self.save().await;
        No::Stopped { host: site.host.clone(), stop, for_good }
    }

    /// One request, and its answer to the end.
    async fn get(&self, url: &Url, most: usize, what: For) -> Result<Answer, Broke> {
        let pages_only = self.limit.web_pages_only && what == For::APage;
        let accepted = if pages_only { ACCEPTED_PAGES } else { ACCEPTED };
        let asked = self.http.get(url.clone()).header(ACCEPT, accepted).header(ACCEPT_ENCODING, "gzip");
        let mut response = asked.send().await.map_err(|e| {
            let why = why(&e);
            if e.is_connect() { Broke::NoWay(why) } else { Broke::Off(why) }
        })?;
        let header = |name: &reqwest::header::HeaderName| {
            response.headers().get(name).map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        };
        let packed = header(&CONTENT_ENCODING).filter(|e| !e.eq_ignore_ascii_case("identity"));
        let mut said = Said {
            url: url.to_string(),
            status: response.status().as_u16(),
            location: header(&LOCATION).and_then(|l| url.join(l.trim()).ok()).map(String::from),
            content_type: header(&CONTENT_TYPE),
            dropped: None,
            at: now_ms(),
        };
        // One that leads on is followed whatever it says it is, and nobody needs what else it holds.
        let leads_on = response.status().is_redirection();
        if pages_only && !leads_on {
            said.dropped = web::no_page(said.content_type.as_deref());
        }
        let retry_after = header(&RETRY_AFTER).and_then(|v| v.trim().parse().ok());
        let named = |(name, value): (&reqwest::header::HeaderName, &reqwest::header::HeaderValue)| {
            (name.as_str().to_owned(), String::from_utf8_lossy(value.as_bytes()).into_owned())
        };
        let headers = response.headers().iter().map(named).collect();
        // A `robots.txt` is only read when it answers 200: a redirect is followed by its
        // `Location` and any other status is judged by the status alone (RFC 9309 takes a 4xx as
        // allowing and a 5xx as unknown), so a large or badly packed body cannot hold the site up.
        let unread = said.dropped.is_some() || (pages_only && leads_on) || (what == For::Robots && said.status != 200);
        if unread {
            // Unread: the connection is closed with what is still on its way.
            return Ok(Answer { page: Page { said, body: Bytes::new() }, retry_after, headers });
        }
        let mut body = Vec::new();
        while let Some(piece) = response.chunk().await.map_err(|e| Broke::Off(why(&e)))? {
            if body.len() + piece.len() > most {
                return Err(Broke::TooLarge);
            }
            let first = body.is_empty();
            body.extend_from_slice(&piece);
            if pages_only && first && packed.is_none() && web::is_binary(&body) {
                break;
            }
        }
        let mut body = match packed.as_deref() {
            None => body,
            Some(how) if how.eq_ignore_ascii_case("gzip") || how.eq_ignore_ascii_case("x-gzip") => {
                let unpacked = tokio::task::spawn_blocking(move || unpack(&body, most)).await;
                unpacked.map_err(|e| Broke::Off(e.to_string()))??
            }
            Some(how) => return Err(Broke::Off(format!("its answer is packed as `{how}`, which was not asked for"))),
        };
        if pages_only && web::is_binary(&body) {
            said.dropped = Some("a file that is no text".to_owned());
            body = Vec::new();
        }
        Ok(Answer { page: Page { said, body: Bytes::from(body) }, retry_after, headers })
    }
}

/// `page` where only web pages are read: something else is not passed on. That a page moved or is not there is
/// said all the same, without what came with it.
pub(super) fn only_a_page(site: &Site, page: Page) -> Result<Page, No> {
    let Page { said, body } = page;
    let what = said.dropped.clone().or_else(|| web::no_page(said.content_type.as_deref()));
    match what {
        None => Ok(Page { said, body }),
        Some(what) if (200..300).contains(&said.status) => Err(No::NotAPage { host: site.host.clone(), what }),
        Some(_) => Ok(Page { said, body: Bytes::new() }),
    }
}

/// Why a request has no whole answer.
enum Broke {
    /// The site was not reached.
    NoWay(String),
    /// It was, and then nothing more came, or nothing that can be read.
    Off(String),
    TooLarge,
}

fn unpack(packed: &[u8], most: usize) -> Result<Vec<u8>, Broke> {
    let mut body = Vec::new();
    let limit = u64::try_from(most).unwrap_or(u64::MAX).saturating_add(1);
    GzDecoder::new(packed)
        .take(limit)
        .read_to_end(&mut body)
        .map_err(|e| Broke::Off(format!("its answer is broken: {e}")))?;
    if body.len() > most { Err(Broke::TooLarge) } else { Ok(body) }
}

/// What an answer says that means "leave me alone", if it does.
fn refused(status: u16, check: Option<&block::Block>) -> Option<String> {
    match (status, check) {
        (429, _) => Some("it answered 429 (too many requests)".to_owned()),
        (403, _) => Some("it answered 403 (forbidden)".to_owned()),
        (_, Some(block::Block::Challenge(vendor))) => Some(format!("it answered {status} with a bot check ({vendor})")),
        _ => None,
    }
}

/// An error with its causes, without the address.
fn why(error: &reqwest::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut next: Option<&dyn std::error::Error> = std::error::Error::source(error);
    while let Some(e) = next {
        let text = e.to_string();
        if parts.last() != Some(&text) {
            parts.push(text);
        }
        next = e.source();
    }
    if parts.is_empty() { "the request failed".to_owned() } else { parts.join(": ") }
}
