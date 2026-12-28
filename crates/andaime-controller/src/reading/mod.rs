//! Reading the web under one limit: the pages some projects need are fetched here, by the controller,
//! and by nothing else.
//!
//! The owner names the projects in `[reading.<name>]`. Their agents and checks have no way to a site of
//! their own then ([`NetProfile::Read`](crate::sandbox::NetProfile::Read)): `web_fetch` asks [`Reader::read`],
//! and a command asks the address in [`PAGES_ENV`], which comes to the same place ([`face`]). So it holds
//! for all of them together, on whichever worker they are, and none of it rests on what an agent does:
//!
//! - **One request at a time to a site, and a pause between two of them** ([`site`]): the owner's, or the
//!   one the site's `robots.txt` asks for where that is longer. Who comes first is served first.
//! - **A page is fetched once** ([`kept`]) and given from the store after that, to every project of the limit.
//! - **A site that refuses is left alone**: after a 429 or a 403, or when it does not connect, nothing more
//!   goes to it until the owner releases it.
//! - **`robots.txt` is kept to** ([`robots`]).
//! - **What else the owner asks for**: at most so many pages of a site ([`counted`]), nothing but web pages
//!   ([`web`]), and a refusal that no release lifts.
//! - **One name**: every request says it is of the `user_agent` the owner wrote.
//! - **A record** of each site ([`SiteRecord`]), and a line in a file for each request that went out.

mod counted;
mod face;
mod kept;
mod robots;
mod settings;
mod site;
#[cfg(test)]
mod tests;
mod told;
mod tool;
mod web;

pub use settings::ReadingSection;
pub(crate) use settings::{MAX_EVERY_SECS, of, validate};
pub(crate) use tool::web_fetch;

use crate::config::{Config, ConfigError};
use crate::run::budget::utc_day;
use andaime_proto::{Allowlist, EgressProfile, Host};
use andaime_store::{Store, now_ms};
use andaime_web::urls::{self, Resolve, SystemResolver};
use counted::Counted;
use kept::{Kept, NO_PAGE_KEPT, Page};
use serde::Serialize;
use settings::Limit;
use site::{Asked, Known, Site, Turn};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use url::Url;

/// The variable that holds the address pages are read at, in the calls and checks of the projects.
pub(crate) const PAGES_ENV: &str = "PAGES_URL";
/// What that address is called on the worker port, where the services with a hidden key have their names.
pub(crate) const PAGES: &str = "pages";
/// The one name a sandbox of such a project may ask its worker's proxy for: it never exists (RFC 2606). A
/// proxy takes no empty list.
pub(crate) const NOWHERE: &str = "pages.invalid";

/// Where the store's `meta` keeps the record of a limit.
const META: &str = "reading.";
/// The most sites that are not on the list named in the record.
const MAX_OFF_LIST: usize = 200;
/// The file of the requests that went out begins anew past this, with the one before kept.
const MAX_LOG: u64 = 32 << 20;
/// How often what changed is stored.
const SAVE_EVERY: Duration = Duration::from_secs(5);
/// How often old pages are removed.
const SWEEP_EVERY: Duration = Duration::from_secs(24 * 3600);

/// How long things may take, and how names are resolved. Tests have their own.
#[derive(Clone, Debug)]
pub(crate) struct How {
    /// To reach a site, its TLS handshake included.
    pub(crate) connect: Duration,
    /// A whole answer.
    pub(crate) answer: Duration,
    /// What the owner's seconds are multiplied with: tests are faster.
    pub(crate) second: Duration,
    /// Tests only: sites may be on this machine.
    pub(crate) private: bool,
    pub(crate) resolver: Arc<dyn Resolve>,
}

impl Default for How {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            answer: Duration::from_secs(120),
            second: Duration::from_secs(1),
            private: false,
            resolver: Arc::new(SystemResolver),
        }
    }
}

/// Who asks for a page.
#[derive(Clone, Debug)]
pub(crate) struct Who {
    pub(crate) project: String,
    /// An agent, or `gate`.
    pub(crate) by: String,
}

/// A page, and whether the site was asked for it now.
#[derive(Clone, Debug)]
pub(crate) struct Read {
    pub(crate) page: Page,
    pub(crate) from_store: bool,
}

/// Why there is no page. Each is said to whoever asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum No {
    /// The address is not one that is read.
    Url(String),
    /// The project was started so shortly ago that its sites are not known yet.
    NotYet,
    NotListed {
        host: String,
        sites: Vec<String>,
    },
    /// The site is left alone.
    Stopped {
        host: String,
        stop: Stop,
        /// No release lifts it.
        for_good: bool,
    },
    /// It was asked for as many pages as it may be.
    Spent {
        host: String,
        most: u32,
    },
    /// Only web pages are read, and this is none.
    NotAPage {
        host: String,
        what: String,
    },
    /// Its `robots.txt` asks robots not to read this.
    Robots {
        host: String,
        path: String,
    },
    /// Others are first. It is fetched meanwhile.
    Waiting {
        host: String,
        before: u64,
        secs: u64,
        every: u64,
    },
    /// So many wait that this one was not taken.
    Full {
        host: String,
        secs: u64,
    },
    /// No whole answer came.
    Failed {
        host: String,
        why: String,
    },
    TooLarge {
        host: String,
        most_mb: usize,
    },
}

/// Why a site is left alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Stop {
    /// Since when, in Unix milliseconds.
    pub at: i64,
    /// Such as `it answered 429 (too many requests)`.
    pub why: String,
    /// What was asked for then.
    pub url: String,
    /// Whether the site itself said no. Else it did not connect, or answered nothing.
    #[serde(default)]
    pub refused: bool,
}

/// The sites of a release.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Released {
    /// They are asked again.
    pub(crate) again: Vec<String>,
    /// They refused, and that is final here.
    pub(crate) closed: Vec<String>,
}

/// A site in the record of a limit.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SiteRecord {
    pub host: String,
    /// Requests that went to it, that for its `robots.txt` included.
    pub sent: u64,
    /// Pages given from the store.
    pub from_store: u64,
    /// Requests the site itself refused, with a 429 or a 403, or by not connecting.
    pub refused: u64,
    /// Requests that did not go to it: it was stopped, or had been asked for as many pages as it may be.
    pub held_back: u64,
    /// Requests that did not go to it: its `robots.txt` asks robots not to read that page.
    pub robots: u64,
    /// Requests that got no whole answer.
    pub failed: u64,
    /// Requests that wait for their turn now.
    pub waiting: u64,
    /// The pages it was asked for, where the limit says how many that may be at most ([`Record::pages_per_site`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<u32>,
    /// The seconds between two requests to it, and those its `robots.txt` asks for.
    pub every_secs: f64,
    pub crawl_delay_secs: Option<f64>,
    pub last_at: Option<i64>,
    /// Since it is left alone, and why.
    pub stopped: Option<Stop>,
}

/// The record of a limit.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Record {
    pub name: String,
    pub projects: Vec<String>,
    pub user_agent: String,
    /// The most pages a site is asked for.
    pub pages_per_site: Option<u32>,
    pub web_pages_only: bool,
    pub refusals_are_final: bool,
    pub sites: Vec<SiteRecord>,
    /// How often sites that are on no project's list were asked for. None of it went out.
    pub not_listed: BTreeMap<String, u64>,
}

/// What of a limit outlives the controller.
#[derive(Default, Serialize, serde::Deserialize)]
#[serde(default)]
struct Stored {
    sites: BTreeMap<String, Known>,
    not_listed: BTreeMap<String, u64>,
}

/// Every limit of the configuration.
#[derive(Default)]
pub(crate) struct Reading {
    readers: Vec<Arc<Reader>>,
}

impl Reading {
    /// The limits of `config`, with what was known of the sites before.
    ///
    /// # Errors
    /// The configuration is wrong, or a client cannot be built.
    pub(crate) async fn open(config: &Config, store: &Store, how: &How) -> Result<Self, ConfigError> {
        let mut readers = Vec::new();
        let turns = Turns::default();
        for limit in settings::checked(&config.reading)? {
            let key = format!("reading.{}", limit.name);
            let reader = Reader::open(limit, &config.controller.data_dir, store.clone(), how.clone(), &turns).await;
            readers.push(Arc::new(reader.map_err(|problem| ConfigError::Invalid { key, problem })?));
        }
        Ok(Self { readers })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.readers.is_empty()
    }

    /// The one `project` reads with.
    pub(crate) fn of(&self, project: &str) -> Option<&Arc<Reader>> {
        self.readers.iter().find(|r| r.limit.projects.contains(project))
    }

    /// Stores what changed and removes old pages, until `stop`.
    pub(crate) async fn tend(&self, stop: tokio_util::sync::CancellationToken) {
        let mut save = tokio::time::interval(SAVE_EVERY);
        let mut sweep = tokio::time::interval(SWEEP_EVERY);
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                _ = save.tick() => for reader in &self.readers { reader.save().await },
                _ = sweep.tick() => for reader in &self.readers { reader.kept.sweep().await },
            }
        }
        for reader in &self.readers {
            reader.save().await;
        }
    }
}

/// The turns of every site, whichever limits it is read under: it sees one address that asks.
pub(crate) type Turns = Arc<Mutex<HashMap<String, Arc<Turn>>>>;

/// One limit: the sites, the pages and the only client that asks for them.
pub(crate) struct Reader {
    limit: Limit,
    how: How,
    http: reqwest::Client,
    kept: Kept,
    counted: Counted,
    store: Store,
    log: PathBuf,
    /// One line at a time goes into it.
    logging: Mutex<()>,
    sites: Mutex<HashMap<String, Arc<Site>>>,
    turns: Turns,
    /// The pages that are being fetched or wait for it, by address: who asks for one of them gets the same.
    asked: Mutex<HashMap<String, Asked>>,
    /// The sites each project may read.
    allowed: Mutex<HashMap<String, Arc<Allowlist>>>,
    not_listed: Mutex<BTreeMap<String, u64>>,
    /// Whether something is not stored yet.
    changed: AtomicBool,
}

impl std::fmt::Debug for Reader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reader").field("limit", &self.limit).finish_non_exhaustive()
    }
}

fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Reader {
    async fn open(limit: Limit, data_dir: &Path, store: Store, how: How, turns: &Turns) -> Result<Self, String> {
        let dir = data_dir.join("reading").join(&limit.name);
        std::fs::create_dir_all(&dir).map_err(|e| format!("its folder cannot be made: {e}"))?;
        let stored = store.meta(&format!("{META}{}", limit.name)).await.map_err(|e| e.to_string())?;
        let stored: Stored = stored.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        let own = Arc::new(if how.private { HashSet::new() } else { urls::own_addresses() });
        let http = reqwest::Client::builder()
            .user_agent(&limit.user_agent)
            // Past no proxy of the environment, and a page that moved is asked for as any other: with the
            // turn, the list and the rules of the site it moved to.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .http1_only()
            .connect_timeout(how.connect)
            .dns_resolver(Arc::new(Names { resolver: Arc::clone(&how.resolver), own, private: how.private }))
            .build()
            .map_err(|e| e.to_string())?;
        let counted = Counted::open(dir.join("pages.tsv"), limit.pages_per_site)
            .map_err(|e| format!("the pages its sites were asked for cannot be counted: {e}"))?;
        let reader = Self {
            // Where every request counts, one that found nothing is not made again the next day.
            kept: Kept::new(dir.join("pages"), limit.keep, limit.pages_per_site.map_or(NO_PAGE_KEPT, |_| limit.keep)),
            counted,
            log: dir.join("requests.tsv"),
            logging: Mutex::default(),
            limit,
            how,
            http,
            store,
            sites: Mutex::default(),
            turns: Arc::clone(turns),
            asked: Mutex::default(),
            allowed: Mutex::default(),
            not_listed: Mutex::new(stored.not_listed),
            changed: AtomicBool::new(false),
        };
        // The last requests of a controller that was killed may not be stored: the first of this one waits as
        // long as if one had just gone.
        for (host, mut known) in stored.sites {
            let pause = i64::try_from(reader.pause(&host, &known).as_millis()).unwrap_or(i64::MAX);
            known.not_before = known.not_before.max(now_ms().saturating_add(pause));
            let site = Arc::new(Site::new(reader.turn(&host), host.clone(), known));
            lock(&reader.sites).insert(host, site);
        }
        Ok(reader)
    }

    /// The sites `project` may read from now on, as its settings name them. A project without a network has none.
    pub(crate) fn allow(&self, project: &str, sites: &[String]) {
        if sites.is_empty() {
            lock(&self.allowed).insert(project.to_owned(), Arc::default());
            return;
        }
        let list = EgressProfile { name: PAGES.to_owned(), allow: sites.to_vec() }.allowlist();
        match list {
            Ok(list) => drop(lock(&self.allowed).insert(project.to_owned(), Arc::new(list))),
            Err(e) => {
                tracing::error!(%project, error = %e, "a project's sites cannot be read; it reads none");
                lock(&self.allowed).remove(project);
            }
        }
    }

    /// The least time between two requests to `host`: the owner's, or the site's own where that is longer.
    fn pause(&self, host: &str, known: &Known) -> Duration {
        let own = known.every_secs.map_or(Duration::ZERO, |secs| Duration::from_secs(secs.into()));
        let asked = self.limit.every(host).max(own).max(known.delay(self.limit.robot()));
        asked.mul_f64(self.how.second.as_secs_f64())
    }

    fn site(&self, host: &str) -> Arc<Site> {
        let mut sites = lock(&self.sites);
        let new = || Arc::new(Site::new(self.turn(host), host.to_owned(), Known::default()));
        Arc::clone(sites.entry(host.to_owned()).or_insert_with(new))
    }

    fn turn(&self, host: &str) -> Arc<Turn> {
        Arc::clone(lock(&self.turns).entry(host.to_owned()).or_default())
    }

    /// Whether `stop` stands whatever the owner releases.
    const fn for_good(&self, stop: &Stop) -> bool {
        self.limit.refusals_are_final && stop.refused
    }

    /// What the store has at `url`, and says to who asks for it.
    async fn stored(&self, site: &Site, url: &Url) -> Option<Result<Page, No>> {
        let page = self.kept.get(url.as_str()).await?;
        if !self.limit.web_pages_only {
            // It was dropped when only web pages were read: now it is one to fetch.
            return page.said.dropped.is_none().then_some(Ok(page));
        }
        Some(site::only_a_page(site, page))
    }

    fn note(&self) {
        self.changed.store(true, Ordering::Relaxed);
    }

    /// The page at `url` for `who`: from the store, or from its site when its turn has come. It waits for that
    /// for `wait`; past it the page is fetched all the same, for whoever asks next.
    ///
    /// # Errors
    /// Why there is none, for who asked.
    pub(crate) async fn read(self: &Arc<Self>, url: &Url, who: &Who, wait: Duration) -> Result<Read, No> {
        let mut url = url.clone();
        url.set_fragment(None);
        urls::check_url(&url, self.how.private).map_err(|e| No::Url(e.to_string()))?;
        let host = url.host_str().and_then(Host::parse).ok_or_else(|| No::Url("the URL has no host".into()))?;
        let port = url.port_or_known_default().unwrap_or_default();
        let list = lock(&self.allowed).get(&who.project).cloned().ok_or(No::NotYet)?;
        let name = host.to_string();
        if list.find(&host, port).is_none() {
            self.off_list(&name);
            return Err(No::NotListed { host: name, sites: list.rules().iter().map(ToString::to_string).collect() });
        }
        let site = self.site(&name);
        if let Some(page) = self.stored(&site, &url).await {
            let page = page?;
            site.known().from_store += 1;
            self.note();
            return Ok(Read { page, from_store: true });
        }
        self.goes(&site, &url)?;
        let (asked, first) = self.ask(&site, &url, who)?;
        match tokio::time::timeout(wait, asked).await {
            Ok(Ok((page, fetched))) => {
                let from_store = !(first && fetched);
                if from_store {
                    site.known().from_store += 1;
                    self.note();
                }
                Ok(Read { page: (*page).clone(), from_store })
            }
            Ok(Err(no)) => Err(no),
            Err(_) => {
                let (before, every) = (site.waiting().saturating_sub(1), self.pause(&name, &site.known()));
                let turns = u32::try_from(before).unwrap_or(u32::MAX).saturating_add(1);
                let secs = whole_secs(every.saturating_mul(turns));
                Err(No::Waiting { host: name, before, secs, every: whole_secs(every) })
            }
        }
    }

    /// Whether a request for `url` may still go to `site`: it is not left alone, was not asked for as many pages as
    /// it may be, and does not ask robots to stay away, as far as that is known.
    fn goes(&self, site: &Site, url: &Url) -> Result<(), No> {
        let mut known = site.known();
        if let Some(stop) = known.stopped.clone() {
            known.held_back += 1;
            self.note();
            let for_good = self.for_good(&stop);
            return Err(No::Stopped { host: site.host.clone(), stop, for_good });
        }
        if let Some(most) = self.counted.spent(&site.host) {
            known.held_back += 1;
            self.note();
            return Err(No::Spent { host: site.host.clone(), most });
        }
        let path = path_of(url);
        if known.fresh_rules(self.limit.robot()).is_some_and(|rules| !rules.allow(&path)) {
            known.robots_refused += 1;
            self.note();
            return Err(No::Robots { host: site.host.clone(), path });
        }
        Ok(())
    }

    fn off_list(&self, host: &str) {
        let mut off = lock(&self.not_listed);
        if off.len() < MAX_OFF_LIST || off.contains_key(host) {
            *off.entry(host.to_owned()).or_default() += 1;
            self.note();
        }
    }

    /// Lets requests go to `host` again, or to every site that is left alone; from now on at most one in
    /// `every_secs`, where that is said. A site that refused stays as it is where that is final.
    pub(crate) async fn release(&self, host: Option<&str>, every_secs: Option<u32>) -> Released {
        let sites: Vec<Arc<Site>> = lock(&self.sites).values().cloned().collect();
        let mut released = Released::default();
        for site in sites {
            let mut known = site.known();
            let named = host.is_some_and(|h| h == site.host);
            if !(named || (host.is_none() && known.stopped.is_some())) {
                continue;
            }
            if known.stopped.as_ref().is_some_and(|stop| self.for_good(stop)) {
                released.closed.push(site.host.clone());
                continue;
            }
            known.stopped = None;
            known.silent = 0;
            if every_secs.is_some() {
                known.every_secs = every_secs;
            }
            released.again.push(site.host.clone());
        }
        released.again.sort();
        released.closed.sort();
        self.note();
        self.save().await;
        tracing::info!(reading = %self.limit.name, sites = %released.again.join(", "), ?every_secs, "sites are read again");
        released
    }

    /// Stores what changed since the last time.
    async fn save(&self) {
        if !self.changed.swap(false, Ordering::Relaxed) {
            return;
        }
        let sites = lock(&self.sites).iter().map(|(host, site)| (host.clone(), site.known().clone())).collect();
        let stored = Stored { sites, not_listed: lock(&self.not_listed).clone() };
        let Ok(text) = serde_json::to_string(&stored) else { return };
        if let Err(e) = self.store.set_meta(&format!("{META}{}", self.limit.name), &text).await {
            tracing::warn!(reading = %self.limit.name, error = %e, "the record of what was read could not be stored");
            self.note();
        }
    }

    /// The record as it is now.
    pub(crate) fn record(&self) -> Record {
        let sites: Vec<Arc<Site>> = lock(&self.sites).values().cloned().collect();
        let mut sites: Vec<SiteRecord> = sites
            .iter()
            .map(|site| {
                let (waiting, known) = (site.waiting(), site.known().clone());
                let delay = known.delay(self.limit.robot());
                SiteRecord {
                    host: site.host.clone(),
                    sent: known.sent,
                    from_store: known.from_store,
                    refused: known.refused,
                    held_back: known.held_back,
                    robots: known.robots_refused,
                    failed: known.failed,
                    waiting,
                    pages: self.counted.of(&site.host).map(|(asked, _)| asked),
                    every_secs: self.pause(&site.host, &known).as_secs_f64(),
                    crawl_delay_secs: (!delay.is_zero()).then_some(delay.as_secs_f64()),
                    last_at: known.last_at,
                    stopped: known.stopped,
                }
            })
            .collect();
        sites.sort_by(|a, b| b.sent.cmp(&a.sent).then_with(|| a.host.cmp(&b.host)));
        Record {
            name: self.limit.name.clone(),
            projects: self.limit.projects.iter().cloned().collect(),
            user_agent: self.limit.user_agent.clone(),
            pages_per_site: self.limit.pages_per_site,
            web_pages_only: self.limit.web_pages_only,
            refusals_are_final: self.limit.refusals_are_final,
            sites,
            not_listed: lock(&self.not_listed).clone(),
        }
    }

    /// Every request that went out, one a line: when, the site, what it answered, how many bytes, in how many
    /// milliseconds, for which project, asked by whom, and the address.
    ///
    /// # Errors
    /// The file cannot be read.
    pub(crate) async fn requests(&self) -> std::io::Result<Vec<u8>> {
        let mut all = Vec::new();
        for file in [self.log.with_extension("old.tsv"), self.log.clone()] {
            match tokio::fs::read(&file).await {
                Ok(text) => all.extend(text),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(all)
    }

    /// Which of `pages` never gave anybody a page, nor led on to another: nobody asked for it, or its site gave
    /// something else. What was read longest ago may no longer be in the file, but then it is in the store.
    ///
    /// # Errors
    /// The file cannot be read.
    pub(crate) async fn never_opened(&self, pages: Vec<String>) -> std::io::Result<Vec<String>> {
        if pages.is_empty() {
            return Ok(pages);
        }
        let all = self.requests().await?;
        let missing = tokio::task::spawn_blocking(move || {
            let text = String::from_utf8_lossy(&all);
            let opened: HashSet<&str> = text
                .lines()
                .filter_map(|line| {
                    let mut fields = line.split('\t').skip(2);
                    let answer = fields.next()?;
                    answer.starts_with(['2', '3']).then(|| fields.nth(4)).flatten()
                })
                .collect();
            let asked = |page: &String| {
                let mut url = Url::parse(page).ok()?;
                url.set_fragment(None);
                Some(url.to_string())
            };
            let missing = pages.into_iter().map(|page| (asked(&page), page));
            missing.filter(|(url, _)| !url.as_deref().is_some_and(|url| opened.contains(url))).collect::<Vec<_>>()
        })
        .await
        .map_err(std::io::Error::other)?;
        let mut never = Vec::new();
        for (url, page) in missing {
            let kept = match &url {
                Some(url) => self.kept.get(url).await,
                None => None,
            };
            if !kept.is_some_and(|page| (200..400).contains(&page.said.status) && page.said.dropped.is_none()) {
                never.push(page);
            }
        }
        Ok(never)
    }

    /// Writes a request that went out into the file.
    fn log(&self, (site, url, who): (&Site, &Url, &Who), answer: &str, bytes: usize, (at, took): (i64, Duration)) {
        let _one = lock(&self.logging);
        let time = clock(at);
        let line = format!(
            "{time}\t{}\t{answer}\t{bytes}\t{}\t{}\t{}\t{url}\n",
            site.host,
            took.as_millis(),
            who.project,
            who.by
        );
        let wrote = (|| {
            if std::fs::metadata(&self.log).is_ok_and(|m| m.len() > MAX_LOG) {
                std::fs::rename(&self.log, self.log.with_extension("old.tsv"))?;
            }
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&self.log)?;
            file.write_all(line.as_bytes())
        })();
        if let Err(e) = wrote {
            tracing::warn!(reading = %self.limit.name, error = %e, "a request could not be written down");
        }
    }
}

/// `ms` as `2026-12-28 00:31:05.250`, in UTC.
fn clock(ms: i64) -> String {
    let of_day = ms.rem_euclid(24 * 3600 * 1000);
    let (secs, millis) = (of_day / 1000, of_day % 1000);
    format!("{} {:02}:{:02}:{:02}.{millis:03}", utc_day(ms), secs / 3600, secs / 60 % 60, secs % 60)
}

/// The path of `url` with its query, as `robots.txt` is held against it.
fn path_of(url: &Url) -> String {
    url.query().map_or_else(|| url.path().to_owned(), |query| format!("{}?{query}", url.path()))
}

/// The whole seconds that cover `time`, one at least.
fn whole_secs(time: Duration) -> u64 {
    u64::try_from(time.as_millis().div_ceil(1000)).unwrap_or(u64::MAX).max(1)
}

/// Looks names up for the client, and gives it only addresses the whole world can reach: a site on the list
/// must not lead into the controller's own network.
struct Names {
    resolver: Arc<dyn Resolve>,
    own: Arc<HashSet<IpAddr>>,
    private: bool,
}

impl reqwest::dns::Resolve for Names {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let (resolver, own, private) = (Arc::clone(&self.resolver), Arc::clone(&self.own), self.private);
        Box::pin(async move {
            let host = name.as_str();
            let ips = resolver.resolve(host).await?;
            urls::check_resolved(host, &ips, &own, private)?;
            let addrs: Vec<SocketAddr> = ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect();
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}
