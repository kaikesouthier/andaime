//! The checks of one `[services.<name>]`, each of the keys that belong together.

use super::{KeySource, Release, ServiceSection, parse_header_name, share};
use crate::config::{ConfigError, invalid, is_env_name, is_project_id};
use crate::services::allow::Rule;
use andaime_proto::{is_service_env, is_service_name};
use axum::http::{HeaderName, HeaderValue};
use std::collections::BTreeMap;
use std::time::Duration;
use url::Url;

/// The largest one it may name: 64 GB, for the image of a disk. A body passes through piece by piece.
const MAX_BODY_KB: u32 = 64 << 20;
const MAX_RELEASE_SECS: u32 = 3600;
const MAX_PER_MINUTE: u32 = 100_000;
const MAX_PER_DAY: u32 = 100_000_000;
const MAX_AT_ONCE: u32 = 1000;
const MAX_PLACES: usize = 256;
/// The longest `about`: it is in the instructions of every agent of the project.
const MAX_ABOUT: usize = 2000;

/// A service as the owner wrote it. Every error names the key that is wrong.
pub(super) struct Written<'a> {
    name: &'a str,
    section: &'a ServiceSection,
}

impl<'a> Written<'a> {
    pub(super) fn named(name: &'a str, section: &'a ServiceSection) -> Result<Self, ConfigError> {
        if !is_service_name(name) {
            return Err(invalid(format!("services.{name}"), "use 1 to 32 lowercase letters, digits and -"));
        }
        Ok(Self { name, section })
    }

    /// The error that says what is wrong with `key`.
    fn wrong(&self, key: &str, problem: impl Into<String>) -> ConfigError {
        invalid(format!("services.{}.{key}", self.name), problem)
    }

    pub(super) fn url(&self) -> Result<Url, ConfigError> {
        parse_url(&self.section.url).map_err(|problem| self.wrong("url", problem))
    }

    /// Who may use it, and what they are told of it.
    pub(super) fn check_users(&self) -> Result<(), ConfigError> {
        let section = self.section;
        if section.projects.is_empty() {
            return Err(self.wrong("projects", "name the projects that may use it, such as [\"demo\"]"));
        }
        if let Some(bad) = section.projects.iter().find(|p| !is_project_id(p)) {
            return Err(self.wrong("projects", format!("`{bad}` is not a project's name")));
        }
        if !is_service_env(&section.env) {
            return Err(self.wrong(
                "env",
                format!(
                    "`{}` cannot hold its address: use a variable name of A-Z, 0-9 and _ that means nothing to other \
                     programs, such as TEST_API_URL",
                    section.env
                ),
            ));
        }
        if section.about.len() > MAX_ABOUT {
            return Err(self.wrong("about", format!("at most {MAX_ABOUT} characters: every agent reads it")));
        }
        Ok(())
    }

    pub(super) fn key_source(&self) -> Result<KeySource, ConfigError> {
        key_source(self.section).map_err(|(key, problem)| self.wrong(key, problem))
    }

    /// The fingerprint of its own certificate, if it has one no authority signed.
    pub(super) fn certificate(&self, url: &Url) -> Result<Option<String>, ConfigError> {
        let Some(text) = &self.section.cert_sha256 else { return Ok(None) };
        if url.scheme() != "https" {
            return Err(self.wrong("cert_sha256", "needs an https url"));
        }
        let hex = parse_sha256(text).ok_or_else(|| {
            self.wrong("cert_sha256", "must be the SHA-256 of its certificate: 64 hex digits, with or without `:`")
        })?;
        Ok(Some(hex))
    }

    /// What may be asked of it.
    pub(super) fn rules(&self) -> Result<Vec<Rule>, ConfigError> {
        let allow = &self.section.allow;
        if allow.is_empty() {
            return Err(self.wrong("allow", "say what may be asked, such as [\"GET /v1/**\"]: nothing else passes"));
        }
        let rule = |(i, text): (usize, &String)| {
            Rule::parse(text).map_err(|problem| self.wrong(&format!("allow[{i}]"), problem))
        };
        allow.iter().enumerate().map(rule).collect()
    }

    pub(super) fn check_limits(&self) -> Result<(), ConfigError> {
        let section = self.section;
        for (key, limit, most) in [
            ("per_minute", section.per_minute, MAX_PER_MINUTE),
            ("per_day", section.per_day, MAX_PER_DAY),
            ("at_once", section.at_once, MAX_AT_ONCE),
        ] {
            if limit.is_some_and(|n| !(1..=most).contains(&n)) {
                return Err(self.wrong(key, format!("must be between 1 and {most}, or left out")));
            }
        }
        Ok(())
    }

    pub(super) fn answer_headers(&self) -> Result<Vec<HeaderName>, ConfigError> {
        let headers: Result<Vec<HeaderName>, String> =
            self.section.answer_headers.iter().map(|name| parse_header_name(name)).collect();
        headers.map_err(|problem| self.wrong("answer_headers", problem))
    }

    /// The largest request body, in bytes.
    pub(super) fn max_body(&self) -> Result<usize, ConfigError> {
        let max_body_kb = self.section.max_body_kb;
        if !(1..=MAX_BODY_KB).contains(&max_body_kb) {
            return Err(self.wrong("max_body_kb", format!("must be between 1 and {MAX_BODY_KB}")));
        }
        Ok(usize::try_from(max_body_kb).unwrap_or(usize::MAX).saturating_mul(1024))
    }

    /// Its places, and the workers that reach them.
    pub(super) fn check_places(&self) -> Result<(), ConfigError> {
        let section = self.section;
        check_places(&section.places).map_err(|(key, problem)| self.wrong(&key, problem))?;
        if !section.workers.is_empty() && section.places.is_empty() {
            return Err(self
                .wrong("workers", format!("says who reaches [[services.{}.places]], and there are none", self.name)));
        }
        Ok(())
    }

    /// The program that tidies up a place, if there is one.
    pub(super) fn release(&self) -> Result<Option<Release>, ConfigError> {
        let Some(r) = &self.section.release else { return Ok(None) };
        if self.section.places.is_empty() {
            return Err(self.wrong("release", format!("needs [[services.{}.places]] to tidy up", self.name)));
        }
        // `has_root`, not `is_absolute`: see `controller.data_dir`.
        if !r.command.has_root() {
            return Err(self.wrong("release.command", "must be the absolute path of a program"));
        }
        if !(1..=MAX_RELEASE_SECS).contains(&r.timeout_secs) {
            return Err(self.wrong("release.timeout_secs", format!("must be between 1 and {MAX_RELEASE_SECS}")));
        }
        Ok(Some(Release { command: r.command.clone(), timeout: Duration::from_secs(r.timeout_secs.into()) }))
    }

    pub(super) fn check_helper(&self) -> Result<(), ConfigError> {
        if self.section.helper.as_ref().is_some_and(|file| !file.has_root()) {
            return Err(self.wrong("helper", "must be the absolute path of a file"));
        }
        Ok(())
    }
}

fn parse_url(text: &str) -> Result<Url, &'static str> {
    let url = Url::parse(text.trim()).map_err(|_| "must be a URL, such as https://203.0.113.7:8006")?;
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return Err("must be an http or https URL with a host");
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return Err("must have no user name, password, query or fragment: the key goes into a header");
    }
    Ok(url)
}

/// `ab:12…` or `ab12…` in any case, as lowercase hex.
fn parse_sha256(text: &str) -> Option<String> {
    let hex: String = text.trim().chars().filter(|c| *c != ':').map(|c| c.to_ascii_lowercase()).collect();
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hex)
}

type Wrong<K> = (K, String);

fn key_source(section: &ServiceSection) -> Result<KeySource, Wrong<&'static str>> {
    let wrong = |k, problem: &str| Err((k, problem.to_owned()));
    if let Some(file) = &section.header_file {
        return match () {
            () if section.header.is_some() => wrong("header", "is in header_file already: use one of the two"),
            () if section.key_env.is_some() => {
                wrong("key_env", "the key is in header_file already: use one of the two")
            }
            () if section.key_prefix.is_some() => wrong("key_prefix", "belongs into header_file, before the key"),
            () if !file.has_root() => wrong("header_file", "must be an absolute path"),
            () => Ok(KeySource::File(file.clone())),
        };
    }
    let Some(var) = &section.key_env else {
        return match section.header {
            Some(_) => wrong("key_env", "name the environment variable that holds the key"),
            None => wrong("header_file", "say where the key is: header_file, or header and key_env"),
        };
    };
    if !is_env_name(var) {
        return wrong("key_env", "must be an environment variable name: A-Z, 0-9 and _");
    }
    let Some(header) = &section.header else {
        return wrong("header", "name the header the key goes into, such as X-Api-Key");
    };
    let header = parse_header_name(header).map_err(|problem| ("header", problem))?;
    let prefix = section.key_prefix.clone().unwrap_or_default();
    if !prefix.is_empty() && HeaderValue::from_str(&prefix).is_err() {
        return wrong("key_prefix", "may hold only plain characters");
    }
    Ok(KeySource::Env { header, var: var.clone(), prefix })
}

fn check_places(places: &[BTreeMap<String, String>]) -> Result<(), Wrong<String>> {
    if places.len() > MAX_PLACES {
        return Err(("places".into(), format!("at most {MAX_PLACES}")));
    }
    for (i, place) in places.iter().enumerate() {
        if place.is_empty() {
            return Err((format!("places[{i}]"), "say what the place has, such as ids = \"9100-9119\"".into()));
        }
        for (name, value) in place {
            let word = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
            let plain =
                name.starts_with(|c: char| c.is_ascii_lowercase()) && name.len() <= 32 && name.bytes().all(word);
            if !plain || matches!(name.as_str(), "place" | "until") {
                return Err((
                    format!("places[{i}].{name}"),
                    "use a name of lowercase letters, digits and _ that is not `place` or `until`".into(),
                ));
            }
            if value.is_empty() || value.len() > 1000 || value.chars().any(char::is_control) {
                return Err((format!("places[{i}].{name}"), "must be one line of 1 to 1000 characters".into()));
            }
        }
        if let Some(j) = places.iter().take(i).position(|other| share(other, place)) {
            return Err((format!("places[{i}]"), format!("shares a value with places[{j}]: each is for one caller")));
        }
    }
    Ok(())
}
