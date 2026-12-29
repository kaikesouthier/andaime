//! `[services.<name>]` of `andaime.toml`: what the owner writes, and what it means once checked.

mod written;

use super::allow::Rule;
use crate::config::{ConfigError, invalid};
use axum::http::HeaderName;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;
use url::Url;
use written::Written;

/// The largest request body when the configuration names none, in KB.
const DEFAULT_BODY_KB: u32 = 1024;
const DEFAULT_RELEASE_SECS: u32 = 120;

/// `[services.<name>]`: a service agents and checks may use without seeing its key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServiceSection {
    /// The service's address, such as `https://203.0.113.7:8006`.
    pub url: String,
    /// The projects that may use it.
    pub projects: Vec<String>,
    /// The variable that holds its address in agents' calls and in the checks.
    pub env: String,
    /// What the agents are told about it.
    pub about: String,
    /// A file with the key as one line, `Name: value`. Read on every use, so a new key is used
    /// without a restart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header_file: Option<PathBuf>,
    /// Or: the name of the key's header,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// the environment variable that holds the key,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    /// and what stands before the key in the header, such as `Bearer `.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_prefix: Option<String>,
    /// SHA-256 of the service's own certificate, for one no authority signed. Only it is taken.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cert_sha256: Option<String>,
    /// What may be asked: `METHOD /path`, with `*` for any method or one segment of the path, and
    /// `**` for the rest of it.
    pub allow: Vec<String>,
    /// How many requests a minute, of all its users together.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_minute: Option<u32>,
    /// How many a day, from midnight to midnight UTC, of all its users together.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_day: Option<u32>,
    /// How many at once, of all its users together. More wait a while for their turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at_once: Option<u32>,
    /// The largest request body.
    pub max_body_kb: u32,
    /// Headers of its answers the callers get besides those that describe the answer itself. The
    /// others stay behind: some name the account the key is of.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub answer_headers: Vec<String>,
    /// Things only one caller may use at a time: whatever keys and values describe one.
    pub places: Vec<BTreeMap<String, String>>,
    /// The workers that reach what is made in a place, where not all do. None named: all.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub workers: Vec<String>,
    /// The program that tidies up a place once its caller is done.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<ReleaseSection>,
    /// A file any caller may have: a program or library that does the usual with the service, so that
    /// not every agent writes one. Read on every use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub helper: Option<PathBuf>,
}

impl Default for ServiceSection {
    fn default() -> Self {
        Self {
            url: String::new(),
            projects: Vec::new(),
            env: String::new(),
            about: String::new(),
            header_file: None,
            header: None,
            key_env: None,
            key_prefix: None,
            cert_sha256: None,
            allow: Vec::new(),
            per_minute: None,
            per_day: None,
            at_once: None,
            max_body_kb: DEFAULT_BODY_KB,
            answer_headers: Vec::new(),
            places: Vec::new(),
            workers: Vec::new(),
            release: None,
            helper: None,
        }
    }
}

/// `[services.<name>.release]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReleaseSection {
    /// The program, without arguments.
    pub command: PathBuf,
    /// How long it may take.
    pub timeout_secs: u32,
}

impl Default for ReleaseSection {
    fn default() -> Self {
        Self { command: PathBuf::new(), timeout_secs: DEFAULT_RELEASE_SECS }
    }
}

/// Where a service's key is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum KeySource {
    File(PathBuf),
    Env { header: HeaderName, var: String, prefix: String },
}

/// The program that tidies up a place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Release {
    pub(super) command: PathBuf,
    pub(super) timeout: Duration,
}

/// A checked [`ServiceSection`].
#[derive(Clone, Debug)]
pub(super) struct Service {
    pub(super) name: String,
    pub(super) url: Url,
    pub(super) projects: BTreeSet<String>,
    pub(super) env: String,
    pub(super) about: String,
    pub(super) key: KeySource,
    /// Lowercase hex.
    pub(super) cert_sha256: Option<String>,
    pub(super) allow: Vec<Rule>,
    pub(super) per_minute: Option<u32>,
    pub(super) per_day: Option<u32>,
    pub(super) at_once: Option<u32>,
    pub(super) max_body: usize,
    pub(super) answer_headers: Vec<HeaderName>,
    pub(super) places: Vec<BTreeMap<String, String>>,
    pub(super) workers: BTreeSet<String>,
    pub(super) release: Option<Release>,
    pub(super) helper: Option<PathBuf>,
}

impl Service {
    /// The service `name` as `section` describes it.
    ///
    /// # Errors
    /// The first key that is wrong.
    pub(super) fn new(name: &str, section: &ServiceSection) -> Result<Self, ConfigError> {
        let written = Written::named(name, section)?;
        let url = written.url()?;
        written.check_users()?;
        let key = written.key_source()?;
        let cert_sha256 = written.certificate(&url)?;
        let allow = written.rules()?;
        written.check_limits()?;
        let answer_headers = written.answer_headers()?;
        let max_body = written.max_body()?;
        written.check_places()?;
        let release = written.release()?;
        written.check_helper()?;
        Ok(Self {
            name: name.to_owned(),
            url,
            projects: section.projects.iter().cloned().collect(),
            env: section.env.clone(),
            about: section.about.trim().to_owned(),
            key,
            cert_sha256,
            allow,
            per_minute: section.per_minute,
            per_day: section.per_day,
            at_once: section.at_once,
            max_body,
            answer_headers,
            places: section.places.clone(),
            workers: section.workers.iter().cloned().collect(),
            release,
            helper: section.helper.clone(),
        })
    }
}

/// Checks `[services]` as a whole.
///
/// # Errors
/// The first key that is wrong, in any of them.
pub(crate) fn validate(sections: &BTreeMap<String, ServiceSection>) -> Result<(), ConfigError> {
    checked(sections).map(drop)
}

/// Every service, by name.
pub(super) fn checked(sections: &BTreeMap<String, ServiceSection>) -> Result<BTreeMap<String, Service>, ConfigError> {
    let mut services: BTreeMap<String, Service> = BTreeMap::new();
    for (name, section) in sections {
        let service = Service::new(name, section)?;
        // One variable cannot hold two addresses.
        if let Some(other) =
            services.values().find(|o| o.env == service.env && !o.projects.is_disjoint(&service.projects))
        {
            return Err(invalid(
                format!("services.{name}.env"),
                format!("`{}` holds the address of `{}` already, in the same project", service.env, other.name),
            ));
        }
        services.insert(name.clone(), service);
    }
    Ok(services)
}

/// The name of a header that is about a request or an answer, such as one that carries a key.
pub(super) fn parse_header_name(name: &str) -> Result<HeaderName, String> {
    // Not repeated: a whole `Name: key` could stand there by mistake.
    let parsed = HeaderName::from_bytes(name.trim().as_bytes())
        .map_err(|_| "must be a header's name alone, such as X-Api-Key".to_owned())?;
    if super::headers::of_the_connection(parsed.as_str()) || matches!(parsed.as_str(), "host" | "content-length") {
        return Err(format!("`{name}` belongs to the connection and cannot be used here"));
    }
    Ok(parsed)
}

/// Whether two places have something in common: a value of the same name, or one of the values
/// in a list with commas.
pub(super) fn share(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> bool {
    a.iter().any(|(name, value)| {
        b.get(name).is_some_and(|other| {
            value.split(',').map(str::trim).any(|x| !x.is_empty() && other.split(',').any(|y| y.trim() == x))
        })
    })
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
