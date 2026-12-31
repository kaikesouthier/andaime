//! What is written down of what was read: the record of each site, and a line for each request.

use super::site::{Known, Site};
use super::{Reader, Stop, Who, lock};
use crate::run::budget::utc_day;
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use url::Url;

/// Where the store's `meta` keeps the record of a limit.
pub(super) const META: &str = "reading.";

/// The file of the requests that went out begins anew past this, with the one before kept.
const MAX_LOG: u64 = 32 << 20;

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
pub(super) struct Stored {
    pub(super) sites: BTreeMap<String, Known>,
    pub(super) not_listed: BTreeMap<String, u64>,
}

impl Reader {
    /// Stores what changed since the last time. One save runs at a time, from its snapshot to its write, so
    /// a snapshot taken before a stop, a release or another change cannot overwrite one taken after it.
    pub(super) async fn save(&self) {
        let _one = self.saving.lock().await;
        if !self.changed.swap(false, Ordering::Relaxed) {
            return;
        }
        let sites = lock(&self.sites).iter().map(|(host, site)| (host.clone(), site.known().clone())).collect();
        let stored = Stored { sites, not_listed: lock(&self.not_listed).clone() };
        let Ok(text) = serde_json::to_string(&stored) else { return };
        #[cfg(test)]
        {
            let gate = lock(&self.save_gate).clone();
            if let Some(gate) = gate {
                gate.pass().await;
            }
        }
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
    pub(super) fn log(
        &self,
        (site, url, who): (&Site, &Url, &Who),
        answer: &str,
        bytes: usize,
        (at, took): (i64, Duration),
    ) {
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
pub(super) fn clock(ms: i64) -> String {
    let of_day = ms.rem_euclid(24 * 3600 * 1000);
    let (secs, millis) = (of_day / 1000, of_day % 1000);
    format!("{} {:02}:{:02}:{:02}.{millis:03}", utc_day(ms), secs / 3600, secs / 60 % 60, secs % 60)
}
