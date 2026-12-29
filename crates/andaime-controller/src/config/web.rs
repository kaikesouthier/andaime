//! `[search]` and `[web]`: which services search for the agents, and what they browse through.

use super::env::{Env, is_env_name};
use super::{ConfigError, between, invalid};
use serde::{Deserialize, Serialize};

impl SearchSection {
    /// The SearXNG server or gateway to ask, if one is set.
    ///
    /// # Errors
    /// `searxng_url` is set but not an `http` or `https` URL without credentials.
    pub fn searxng(&self) -> Result<Option<url::Url>, ConfigError> {
        search_url("search.searxng_url", &self.searxng_url)
    }

    /// The variable that holds the SearXNG gateway's API key, when one is named. Never its value.
    #[must_use]
    pub fn searxng_key_var(&self) -> Option<&str> {
        let name = self.searxng_api_key_env.trim();
        (!name.is_empty()).then_some(name)
    }

    /// The SearXNG API key from `env`, when a variable is named and set.
    #[must_use]
    pub fn searxng_api_key(&self, env: &Env) -> Option<String> {
        self.searxng_key_var().and_then(|name| env.get(name))
    }

    /// Checks `[search]` as a whole.
    ///
    /// # Errors
    /// The SearXNG address is invalid, or its key's variable name is not an environment name (or
    /// is named without an address).
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.searxng()?;
        self.first.validate()?;
        if let Some(name) = self.searxng_key_var() {
            if !is_env_name(name) {
                return Err(invalid(
                    "search.searxng_api_key_env",
                    "must be an environment variable name: A-Z, 0-9 and _",
                ));
            }
            if self.searxng_url.trim().is_empty() {
                return Err(invalid(
                    "search.searxng_api_key_env",
                    "needs search.searxng_url to point at the SearXNG server or gateway",
                ));
            }
        }
        Ok(())
    }
}

/// The search service at `raw`, which stands at `key`; `None` when it is empty.
fn search_url(key: &str, raw: &str) -> Result<Option<url::Url>, ConfigError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let mut url = url::Url::parse(raw).map_err(|_| invalid(key, "must be a URL, such as http://10.0.0.5:8888"))?;
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return Err(invalid(key, "must be an http or https URL with a host"));
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return Err(invalid(key, "must have no user name, password, query or fragment"));
    }
    // The request builder accepts both a base (`http://host:8888`) and a gateway's search
    // endpoint (`http://host:8080/v1/search`), with or without a final `/`.
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(Some(url))
}

/// How a SearXNG gateway takes its API key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearxngAuth {
    /// `X-API-Key: <key>` (the usual gateway style).
    #[default]
    #[serde(rename = "x-api-key")]
    ApiKey,
    /// `Authorization: Bearer <key>`.
    #[serde(rename = "bearer")]
    Bearer,
}

/// `[web]`: the proxy the worker web tools use, named by an environment variable (its URL may
/// carry credentials, which never go in the config file or the database).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct WebSection {
    /// The variable (in the controller's env file or environment) holding the proxy URL. It may
    /// be a fixed URL, a template with `{sid}` (a fresh alphanumeric token per call) and
    /// `{ttl}` (the sticky session lifetime, seconds) for a provider that gives one exit IP per
    /// session token, or a comma-separated list of such URLs: each call is pinned to one entry
    /// by its exec id, so calls spread over the list and a retried call keeps its entry.
    pub proxy_url_env: Option<String>,
    /// Seconds a sticky proxy session lasts (`{ttl}`); at most 3600.
    pub proxy_session_ttl_secs: u32,
}

impl Default for WebSection {
    fn default() -> Self {
        Self { proxy_url_env: None, proxy_session_ttl_secs: 600 }
    }
}

impl WebSection {
    pub(super) fn validate(&self) -> Result<(), ConfigError> {
        if let Some(name) = self.proxy_url_env.as_deref().filter(|n| !is_env_name(n)) {
            return Err(invalid("web.proxy_url_env", format!("`{name}` is not an environment variable name")));
        }
        between("web.proxy_session_ttl_secs", self.proxy_session_ttl_secs, 1..=3600)
    }
}

/// The web tools' proxy, resolved from the environment once at start-up. `Debug` never shows
/// the URL or its credentials.
#[derive(Clone, Default)]
pub struct WebProxy {
    templates: Vec<String>,
    env_name: Option<String>,
    ttl_secs: u32,
}

impl std::fmt::Debug for WebProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebProxy")
            .field("configured", &!self.templates.is_empty())
            .field("ttl_secs", &self.ttl_secs)
            .finish()
    }
}

/// What the dashboard may show about the web proxy: whether one is set, where it leads, and
/// the variable that holds it; never the credentials.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WebProxySummary {
    pub configured: bool,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub env: Option<String>,
    pub session_ttl_secs: u32,
}

impl WebProxy {
    #[must_use]
    pub fn new(web: &WebSection, env: &Env) -> Self {
        let templates = web
            .proxy_url_env
            .as_deref()
            .and_then(|name| env.get(name))
            .map(|value| {
                value.split([',', ';']).map(str::trim).filter(|part| !part.is_empty()).map(str::to_owned).collect()
            })
            .unwrap_or_default();
        Self { templates, env_name: web.proxy_url_env.clone(), ttl_secs: web.proxy_session_ttl_secs }
    }

    /// The proxy URL for one web call, keyed by the exec id: a list entry is chosen by the key
    /// (the same exec sent again keeps its exit IP), `{sid}` is derived from the key and `{ttl}`
    /// is the session lifetime. `None` when no proxy is configured.
    #[must_use]
    pub fn for_call(&self, key: &str) -> Option<String> {
        use sha2::{Digest as _, Sha256};
        if self.templates.is_empty() {
            return None;
        }
        let digest = Sha256::digest(key.as_bytes());
        // A letter first: identifiers like this are commonly expected to start with one (and
        // this proxy rejects several all-numeric starts), then the exec id's hash.
        let sid = format!("an{}", hex::encode(digest.get(..8).unwrap_or_default()));
        let index = usize::from(digest.get(8).copied().unwrap_or(0)) % self.templates.len();
        let template = self.templates.get(index)?;
        Some(template.replace("{sid}", &sid).replace("{ttl}", &self.ttl_secs.to_string()))
    }

    /// What the panel may show.
    #[must_use]
    pub fn summary(&self) -> WebProxySummary {
        let mut out = WebProxySummary {
            configured: !self.templates.is_empty(),
            host: None,
            port: None,
            env: self.env_name.clone(),
            session_ttl_secs: self.ttl_secs,
        };
        if let Some(url) = self.templates.first() {
            let after = url.split("://").nth(1).unwrap_or(url);
            let authority = after.split(['/', '?', '#']).next().unwrap_or(after);
            let hostport = authority.rsplit('@').next().unwrap_or(authority);
            let (host, port) = hostport.rsplit_once(':').map_or((hostport, None), |(h, p)| (h, p.parse().ok()));
            if !host.is_empty() {
                out.host = Some(host.to_owned());
            }
            out.port = port;
        }
        out
    }
}

/// `[search]`: the backends `web_search` asks beyond the free ones (DuckDuckGo, Marginalia,
/// Wikipedia, GitHub, Stack Exchange, Hacker News). The SearXNG server or gateway's key and the
/// Brave Search API key are named by environment variable here and resolved by [`Env`]; neither
/// key is ever written in this file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SearchSection {
    /// A self-hosted SearXNG with its JSON API on (`http://10.0.0.5:8888`), or a gateway's search
    /// endpoint (`http://10.0.0.5:8080/v1/search`): asked when the free services gave too little.
    /// Empty: none.
    pub searxng_url: String,
    /// The environment variable that holds the SearXNG gateway's API key (`SEARXNG_API_KEY`).
    /// Empty: no key (a direct SearXNG server needs none).
    pub searxng_api_key_env: String,
    /// The header the gateway expects the key in, when one is set.
    pub searxng_auth: SearxngAuth,
    /// `[search.first]`: a search service of the owner's, asked before all others.
    pub first: FirstSearch,
}

/// `[search.first]`: a service that answers in SearXNG's form and is asked before the free ones, which
/// then only fill in. Its key travels as `Authorization: Bearer`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FirstSearch {
    /// Its address, such as `https://search.example.org`, or its endpoint. Empty: none.
    pub url: String,
    /// The environment variable that holds its key. Empty: it needs none.
    pub api_key_env: String,
}

impl FirstSearch {
    /// Where it is, if there is one.
    ///
    /// # Errors
    /// The address is not an `http` or `https` URL without credentials.
    pub fn address(&self) -> Result<Option<url::Url>, ConfigError> {
        search_url("search.first.url", &self.url)
    }

    /// The variable that holds its key, when one is named. Never its value.
    #[must_use]
    pub fn key_var(&self) -> Option<&str> {
        Some(self.api_key_env.trim()).filter(|name| !name.is_empty())
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let there = self.address()?.is_some();
        match self.key_var() {
            Some(name) if !is_env_name(name) => {
                Err(invalid("search.first.api_key_env", "must be an environment variable name: A-Z, 0-9 and _"))
            }
            Some(_) if !there => Err(invalid("search.first.api_key_env", "needs search.first.url")),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
#[path = "web_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "web_proxy_tests.rs"]
mod proxy_tests;
