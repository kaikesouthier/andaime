//! `[services.<name>]` of `andaime.toml`: what the owner writes, and what it means once checked.

use super::allow::Rule;
use crate::config::{ConfigError, invalid, is_env_name, is_project_id};
use andaime_proto::{is_service_env, is_service_name};
use axum::http::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;
use url::Url;

/// The largest request body when the configuration names none, in KB.
const DEFAULT_BODY_KB: u32 = 1024;
/// The largest one it may name: 64 GB, for the image of a disk. A body passes through piece by piece.
const MAX_BODY_KB: u32 = 64 << 20;
const DEFAULT_RELEASE_SECS: u32 = 120;
const MAX_RELEASE_SECS: u32 = 3600;
const MAX_PER_MINUTE: u32 = 100_000;
const MAX_PER_DAY: u32 = 100_000_000;
const MAX_AT_ONCE: u32 = 1000;
const MAX_PLACES: usize = 256;
/// The longest `about`: it is in the instructions of every agent of the project.
const MAX_ABOUT: usize = 2000;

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
        let key = |k: &str| format!("services.{name}.{k}");
        if !is_service_name(name) {
            return Err(invalid(format!("services.{name}"), "use 1 to 32 lowercase letters, digits and -"));
        }
        let url = parse_url(&section.url).map_err(|problem| invalid(key("url"), problem))?;
        if section.projects.is_empty() {
            return Err(invalid(key("projects"), "name the projects that may use it, such as [\"demo\"]"));
        }
        if let Some(bad) = section.projects.iter().find(|p| !is_project_id(p)) {
            return Err(invalid(key("projects"), format!("`{bad}` is not a project's name")));
        }
        if !is_service_env(&section.env) {
            return Err(invalid(
                key("env"),
                format!(
                    "`{}` cannot hold its address: use a variable name of A-Z, 0-9 and _ that means nothing to other \
                     programs, such as TEST_API_URL",
                    section.env
                ),
            ));
        }
        if section.about.len() > MAX_ABOUT {
            return Err(invalid(key("about"), format!("at most {MAX_ABOUT} characters: every agent reads it")));
        }
        let source = key_source(section).map_err(|(k, problem)| invalid(key(k), problem))?;
        let cert_sha256 = match &section.cert_sha256 {
            None => None,
            Some(_) if url.scheme() != "https" => {
                return Err(invalid(key("cert_sha256"), "needs an https url"));
            }
            Some(text) => Some(parse_sha256(text).ok_or_else(|| {
                invalid(
                    key("cert_sha256"),
                    "must be the SHA-256 of its certificate: 64 hex digits, with or without `:`",
                )
            })?),
        };
        if section.allow.is_empty() {
            return Err(invalid(key("allow"), "say what may be asked, such as [\"GET /v1/**\"]: nothing else passes"));
        }
        let mut allow = Vec::with_capacity(section.allow.len());
        for (i, text) in section.allow.iter().enumerate() {
            allow.push(Rule::parse(text).map_err(|problem| invalid(key(&format!("allow[{i}]")), problem))?);
        }
        for (k, limit, most) in [
            ("per_minute", section.per_minute, MAX_PER_MINUTE),
            ("per_day", section.per_day, MAX_PER_DAY),
            ("at_once", section.at_once, MAX_AT_ONCE),
        ] {
            if limit.is_some_and(|n| !(1..=most).contains(&n)) {
                return Err(invalid(key(k), format!("must be between 1 and {most}, or left out")));
            }
        }
        let answer_headers: Result<Vec<HeaderName>, String> =
            section.answer_headers.iter().map(|name| parse_header_name(name)).collect();
        let answer_headers = answer_headers.map_err(|problem| invalid(key("answer_headers"), problem))?;
        if !(1..=MAX_BODY_KB).contains(&section.max_body_kb) {
            return Err(invalid(key("max_body_kb"), format!("must be between 1 and {MAX_BODY_KB}")));
        }
        check_places(&section.places).map_err(|(k, problem)| invalid(key(&k), problem))?;
        if !section.workers.is_empty() && section.places.is_empty() {
            return Err(invalid(
                key("workers"),
                format!("says who reaches [[services.{name}.places]], and there are none"),
            ));
        }
        let release = match &section.release {
            None => None,
            Some(_) if section.places.is_empty() => {
                return Err(invalid(key("release"), format!("needs [[services.{name}.places]] to tidy up")));
            }
            // `has_root`, not `is_absolute`: see `controller.data_dir`.
            Some(r) if !r.command.has_root() => {
                return Err(invalid(key("release.command"), "must be the absolute path of a program"));
            }
            Some(r) if !(1..=MAX_RELEASE_SECS).contains(&r.timeout_secs) => {
                return Err(invalid(key("release.timeout_secs"), format!("must be between 1 and {MAX_RELEASE_SECS}")));
            }
            Some(r) => {
                Some(Release { command: r.command.clone(), timeout: Duration::from_secs(r.timeout_secs.into()) })
            }
        };
        if section.helper.as_ref().is_some_and(|file| !file.has_root()) {
            return Err(invalid(key("helper"), "must be the absolute path of a file"));
        }
        Ok(Self {
            name: name.to_owned(),
            url,
            projects: section.projects.iter().cloned().collect(),
            env: section.env.clone(),
            about: section.about.trim().to_owned(),
            key: source,
            cert_sha256,
            allow,
            per_minute: section.per_minute,
            per_day: section.per_day,
            at_once: section.at_once,
            max_body: usize::try_from(section.max_body_kb).unwrap_or(usize::MAX).saturating_mul(1024),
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
mod tests {
    use super::*;
    use crate::config::Config;

    const PROXMOX: &str = r#"
[services.proxmox]
url = "https://203.0.113.7:8006"
projects = ["bookshop"]
env = "TEST_PROXMOX_URL"
about = "A real Proxmox for tests."
header_file = "/etc/andaime/services/proxmox.header"
cert_sha256 = "AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12"
allow = ["GET /api2/json/**", "POST /api2/json/nodes/*/qemu"]
per_minute = 60
[[services.proxmox.places]]
addresses = "203.0.113.20,203.0.113.21"
ids = "9100-9119"
[[services.proxmox.places]]
addresses = "203.0.113.22,203.0.113.23"
ids = "9120-9139"
[services.proxmox.release]
command = "/etc/andaime/services/proxmox-release.sh"
"#;

    const DATA: &str = r#"
[services.data]
url = "https://api.example.com/v2/"
projects = ["fieldwork"]
env = "DATA_API_URL"
header = "X-Api-Key"
key_env = "DATA_API_KEY"
allow = ["GET /count"]
at_once = 2
per_day = 2000
"#;

    fn parse(text: &str) -> Result<Config, String> {
        toml::from_str::<Config>(text).map_err(|e| e.to_string())?.validated().map_err(|e| e.to_string())
    }

    /// What is said about the configuration `text` once `from` is replaced by `to`.
    fn refused(text: &str, from: &str, to: &str) -> String {
        assert!(text.contains(from), "{from}");
        parse(&text.replacen(from, to, 1)).unwrap_err()
    }

    #[test]
    fn both_kinds_of_service_are_read() {
        let config = parse(&format!("{PROXMOX}{DATA}")).unwrap();
        let services = checked(&config.services).unwrap();
        let proxmox = &services["proxmox"];
        assert_eq!(proxmox.cert_sha256.as_deref(), Some("ab12".repeat(16).as_str()));
        assert_eq!(proxmox.key, KeySource::File("/etc/andaime/services/proxmox.header".into()));
        assert_eq!((proxmox.per_minute, proxmox.max_body), (Some(60), 1024 * 1024));
        assert_eq!(proxmox.release.as_ref().unwrap().timeout, Duration::from_secs(120));
        assert_eq!(proxmox.places.len(), 2);
        let data = &services["data"];
        let KeySource::Env { header, var, prefix } = &data.key else { panic!("a key in the environment") };
        assert_eq!((header.as_str(), var.as_str(), prefix.as_str()), ("x-api-key", "DATA_API_KEY", ""));
        assert!(data.release.is_none() && data.per_minute.is_none());
        assert_eq!((data.at_once, data.per_day), (Some(2), Some(2000)));
    }

    /// The commented services of the sample configuration, with their `#` taken off.
    #[test]
    fn the_sample_configurations_services_are_right() {
        let sample = include_str!("../../../../andaime.example.toml");
        let (_, from) = sample.split_once("\n# key. Nothing else passes.").unwrap();
        let (part, _) = from.split_once("\n\n").unwrap();
        let text: Vec<&str> = part
            .lines()
            .map(|l| l.strip_prefix("# ").unwrap_or_default())
            .filter(|l| l.starts_with(['[', ']', ' ']) || l.contains(" = "))
            .collect();
        let services = checked(&parse(&text.join("\n")).unwrap().services).unwrap();
        let (census, proxmox) = (&services["census"], &services["proxmox"]);
        assert_eq!(census.url.as_str(), "https://census.example/");
        let KeySource::Env { header, var, prefix } = &census.key else { panic!("a key in the environment") };
        assert_eq!((header.as_str(), var.as_str(), prefix.as_str()), ("x-api-key", "CENSUS_API_KEY", ""));
        let rules = |s: &Service| s.allow.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(rules(census), ["GET /api/v1/count"]);
        assert_eq!((census.at_once, census.per_day), (Some(2), Some(2000)));
        assert!(!rules(proxmox).iter().any(|r| r.contains("/access")), "{:?}", rules(proxmox));
        assert!(proxmox.cert_sha256.is_some() && proxmox.release.is_some());
        assert_eq!((proxmox.places.len(), proxmox.max_body), (2, 8 << 30));
    }

    #[test]
    fn every_error_names_its_key() {
        for (from, to, key) in [
            ("https://203.0.113.7:8006", "ftp://203.0.113.7", "services.proxmox.url"),
            ("https://203.0.113.7:8006", "https://root:pw@203.0.113.7", "services.proxmox.url"),
            ("https://203.0.113.7:8006", "http://203.0.113.7", "services.proxmox.cert_sha256"),
            ("[\"bookshop\"]", "[]", "services.proxmox.projects"),
            ("[\"bookshop\"]", "[\"Not One\"]", "services.proxmox.projects"),
            ("\"TEST_PROXMOX_URL\"", "\"PATH\"", "services.proxmox.env"),
            ("/etc/andaime/services/proxmox.header", "proxmox.header", "services.proxmox.header_file"),
            ("per_minute = 60", "header = \"X-Key\"", "services.proxmox.header"),
            ("per_minute = 60", "key_env = \"X_KEY\"", "services.proxmox.key_env"),
            ("per_minute = 60", "per_minute = 0", "services.proxmox.per_minute"),
            ("per_minute = 60", "max_body_kb = 0", "services.proxmox.max_body_kb"),
            ("per_minute = 60", "per_day = 0", "services.proxmox.per_day"),
            ("per_minute = 60", "at_once = 0", "services.proxmox.at_once"),
            ("per_minute = 60", "answer_headers = [\"Connection\"]", "services.proxmox.answer_headers"),
            ("AB:12:AB", "AB:12", "services.proxmox.cert_sha256"),
            ("GET /api2/json/**", "GET api2", "services.proxmox.allow[0]"),
            ("\"POST /api2/json/nodes/*/qemu\"", "\"/api2\"", "services.proxmox.allow[1]"),
            ("ids = \"9120-9139\"", "ids = \"9100-9119\"", "services.proxmox.places[1]"),
            ("203.0.113.22,", "203.0.113.21,", "services.proxmox.places[1]"),
            ("ids = \"9100-9119\"", "Ids = \"9100-9119\"", "services.proxmox.places[0].Ids"),
            ("ids = \"9100-9119\"", "place = \"1\"", "services.proxmox.places[0].place"),
            ("/etc/andaime/services/proxmox-release.sh", "release.sh", "services.proxmox.release.command"),
            ("proxmox-release.sh\"", "proxmox-release.sh\"\ntimeout_secs = 0", "services.proxmox.release.timeout_secs"),
        ] {
            let said = refused(PROXMOX, from, to);
            assert!(said.starts_with(&format!("{key}: ")), "{from} -> {to}: {said}");
        }
        for (from, to, key) in [
            ("header = \"X-Api-Key\"", "", "services.data.header"),
            ("key_env = \"DATA_API_KEY\"", "", "services.data.key_env"),
            ("header = \"X-Api-Key\"\nkey_env = \"DATA_API_KEY\"", "", "services.data.header_file"),
            ("\"DATA_API_KEY\"", "\"data key\"", "services.data.key_env"),
            ("X-Api-Key", "Host", "services.data.header"),
            ("X-Api-Key", "X-Api-Key: 5ecre7", "services.data.header"),
            ("X-Api-Key", "Transfer-Encoding", "services.data.header"),
            ("allow = [\"GET /count\"]", "", "services.data.allow"),
            ("[services.data]", "[services.Data]", "services.Data"),
        ] {
            let said = refused(DATA, from, to);
            assert!(said.starts_with(&format!("{key}: ")), "{from} -> {to}: {said}");
            assert!(!said.contains("5ecre7"), "{said}");
        }
        assert!(refused(DATA, "allow", "alow").contains("alow"), "an unknown key is refused");
        let no_places = format!("{DATA}[services.data.release]\ncommand = \"/bin/true\"\n");
        assert!(parse(&no_places).unwrap_err().starts_with("services.data.release: "));
    }

    #[test]
    fn a_variable_holds_one_address_per_project() {
        let same = DATA.replace("services.data", "services.other");
        let said = parse(&format!("{DATA}{same}")).unwrap_err();
        assert!(said.starts_with("services.other.env: "), "{said}");
        let elsewhere = same.replace("fieldwork", "bookshop");
        assert!(parse(&format!("{DATA}{elsewhere}")).is_ok(), "another project may use the same name");
    }
}
