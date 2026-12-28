//! `[reading.<name>]` of `andaime.toml`: what the owner writes, and what it means once checked.

use crate::config::{ConfigError, invalid, is_project_id};
use andaime_proto::{Host, is_service_name};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// The longest pause between two requests to a site: an hour.
pub(crate) const MAX_EVERY_SECS: u32 = 3600;
const MAX_KEEP_DAYS: u32 = 3650;
const MAX_USER_AGENT: usize = 200;

/// `[reading.<name>]`: the projects whose agents and checks read the web together, under one limit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReadingSection {
    /// The projects it holds for, all of them together. They may be made later.
    pub projects: Vec<String>,
    /// Who every request says it is of. A site's `robots.txt` is read for the word before its first `/`.
    pub user_agent: String,
    /// The least time from one request to a site to the next. Where the site itself asks for more
    /// (`Crawl-delay`), that counts.
    pub every_secs: u32,
    /// The most pages a site is ever asked for, by all the projects together. Each request counts, one that leads
    /// on or finds nothing too; its `robots.txt` and pages from the store do not. Left out: as many as they need.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages_per_site: Option<u32>,
    /// Only web pages are read, HTML and plain text. Of anything else no more than its headers.
    pub web_pages_only: bool,
    /// A site that refused is never asked again, whoever releases it. One that wants a sign-in in place of a page
    /// counts as refusing then.
    pub refusals_are_final: bool,
    /// Sites with a longer time than that.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub hosts: BTreeMap<String, u32>,
    /// How long a page is given from the store before it is fetched again.
    pub keep_days: u32,
}

impl Default for ReadingSection {
    fn default() -> Self {
        Self {
            projects: Vec::new(),
            user_agent: andaime_web::FETCH_AGENT.to_owned(),
            every_secs: 1,
            pages_per_site: None,
            web_pages_only: false,
            refusals_are_final: false,
            hosts: BTreeMap::new(),
            keep_days: 30,
        }
    }
}

/// A checked [`ReadingSection`].
#[derive(Clone, Debug)]
pub(super) struct Limit {
    pub(super) name: String,
    pub(super) projects: BTreeSet<String>,
    pub(super) user_agent: String,
    pub(super) every: Duration,
    pub(super) pages_per_site: Option<u32>,
    pub(super) web_pages_only: bool,
    pub(super) refusals_are_final: bool,
    pub(super) hosts: BTreeMap<String, Duration>,
    pub(super) keep: Duration,
}

impl Limit {
    fn new(name: &str, section: &ReadingSection) -> Result<Self, ConfigError> {
        let key = |k: &str| format!("reading.{name}.{k}");
        if !is_service_name(name) {
            return Err(invalid(format!("reading.{name}"), "use 1 to 32 lowercase letters, digits and -"));
        }
        if section.projects.is_empty() {
            return Err(invalid(key("projects"), "name the projects that read under it, such as [\"demo\"]"));
        }
        if let Some(bad) = section.projects.iter().find(|p| !is_project_id(p)) {
            return Err(invalid(key("projects"), format!("`{bad}` is not a project's name")));
        }
        let agent = section.user_agent.trim();
        if agent.is_empty() || agent.len() > MAX_USER_AGENT || !agent.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            let why =
                format!("say who asks in 1 to {MAX_USER_AGENT} plain characters, such as `demo/1.0 (+https://…)`");
            return Err(invalid(key("user_agent"), why));
        }
        let pause = |k: String, secs: u32| {
            if (1..=MAX_EVERY_SECS).contains(&secs) {
                return Ok(Duration::from_secs(secs.into()));
            }
            Err(invalid(k, format!("must be between 1 and {MAX_EVERY_SECS} seconds")))
        };
        let mut hosts = BTreeMap::new();
        for (host, secs) in &section.hosts {
            let k = format!("reading.{name}.hosts.\"{host}\"");
            let Some(parsed) = Host::parse(host) else {
                return Err(invalid(k, "is not the name of a site, such as `docs.example.org`"));
            };
            hosts.insert(parsed.to_string(), pause(k, *secs)?);
        }
        if !(1..=MAX_KEEP_DAYS).contains(&section.keep_days) {
            return Err(invalid(key("keep_days"), format!("must be between 1 and {MAX_KEEP_DAYS}")));
        }
        if section.pages_per_site == Some(0) {
            return Err(invalid(key("pages_per_site"), "must be at least 1; leave it out for no such limit"));
        }
        Ok(Self {
            name: name.to_owned(),
            projects: section.projects.iter().cloned().collect(),
            user_agent: agent.to_owned(),
            every: pause(key("every_secs"), section.every_secs)?,
            pages_per_site: section.pages_per_site,
            web_pages_only: section.web_pages_only,
            refusals_are_final: section.refusals_are_final,
            hosts,
            keep: Duration::from_secs(u64::from(section.keep_days) * 24 * 3600),
        })
    }

    /// The word a `robots.txt` names it by.
    pub(super) fn robot(&self) -> &str {
        self.user_agent.split(['/', ' ']).next().unwrap_or_default()
    }

    /// The least time between two requests to `host`, before the site itself is asked.
    pub(super) fn every(&self, host: &str) -> Duration {
        self.hosts.get(host).copied().unwrap_or(self.every).max(self.every)
    }
}

/// Checks `[reading]` as a whole.
///
/// # Errors
/// The first key that is wrong, in any of them.
pub(crate) fn validate(sections: &BTreeMap<String, ReadingSection>) -> Result<(), ConfigError> {
    checked(sections).map(drop)
}

/// Every limit. A project is under one of them at most.
pub(super) fn checked(sections: &BTreeMap<String, ReadingSection>) -> Result<Vec<Limit>, ConfigError> {
    let mut limits: Vec<Limit> = Vec::new();
    for (name, section) in sections {
        let limit = Limit::new(name, section)?;
        if let Some(other) = limits.iter().find(|o| !o.projects.is_disjoint(&limit.projects)) {
            let both = other.projects.intersection(&limit.projects).next().map_or("", String::as_str);
            let why = format!("`{both}` reads under [reading.{}] already", other.name);
            return Err(invalid(format!("reading.{name}.projects"), why));
        }
        limits.push(limit);
    }
    Ok(limits)
}

/// The limit `project` reads under, if it is under one.
pub(crate) fn of<'s>(sections: &'s BTreeMap<String, ReadingSection>, project: &str) -> Option<&'s str> {
    sections.iter().find(|(_, s)| s.projects.iter().any(|p| p == project)).map(|(name, _)| name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(text: &str) -> Result<Vec<Limit>, String> {
        #[derive(Deserialize)]
        struct File {
            reading: BTreeMap<String, ReadingSection>,
        }
        let file: File = toml::from_str(text).map_err(|e| e.to_string())?;
        checked(&file.reading).map_err(|e| e.to_string())
    }

    #[test]
    fn what_the_owner_writes() {
        let limits = section(
            "[reading.tables]\nprojects = ['a', 'b']\nuser_agent = 'TableBot/1.0 (+https://example.org/about)'\n\
             [reading.tables.hosts]\n'API.example.org' = 60\n",
        )
        .unwrap();
        let limit = &limits[0];
        assert_eq!((limit.robot(), limit.projects.len()), ("TableBot", 2));
        assert_eq!(limit.every("api.example.org"), Duration::from_secs(60));
        assert_eq!(limit.every("example.org"), Duration::from_secs(1));
        let usual = section("[reading.x]\nprojects = ['a']").unwrap().remove(0);
        assert_eq!((usual.robot(), usual.pages_per_site, usual.web_pages_only), ("andaime-fetch", None, false));
        let strict =
            "[reading.x]\nprojects = ['a']\npages_per_site = 20\nweb_pages_only = true\nrefusals_are_final = true";
        let strict = section(strict).unwrap().remove(0);
        assert_eq!((strict.pages_per_site, strict.web_pages_only, strict.refusals_are_final), (Some(20), true, true));
    }

    #[test]
    fn what_is_wrong_is_named() {
        for (text, says) in [
            ("[reading.x]\n", "reading.x.projects"),
            ("[reading.X]\nprojects = ['a']", "reading.X"),
            ("[reading.x]\nprojects = ['A b']", "not a project's name"),
            ("[reading.x]\nprojects = ['a']\nevery_secs = 0", "reading.x.every_secs"),
            ("[reading.x]\nprojects = ['a']\nuser_agent = ''", "reading.x.user_agent"),
            ("[reading.x]\nprojects = ['a']\nkeep_days = 0", "reading.x.keep_days"),
            ("[reading.x]\nprojects = ['a']\npages_per_site = 0", "reading.x.pages_per_site"),
            ("[reading.x]\nprojects = ['a']\nhosts = { 'https://a.org' = 2 }", "not the name of a site"),
            ("[reading.x]\nprojects = ['a']\nhosts = { 'a.org' = 4000 }", "between 1 and 3600"),
            ("[reading.x]\nprojects = ['a']\nper_day = 3", "unknown field"),
            (
                "[reading.x]\nprojects = ['a']\n[reading.y]\nprojects = ['b', 'a']",
                "`a` reads under [reading.x] already",
            ),
        ] {
            let problem = section(text).unwrap_err();
            assert!(problem.contains(says), "{text}: {problem}");
        }
    }
}
