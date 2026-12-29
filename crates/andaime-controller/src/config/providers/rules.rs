//! What a provider and its keys must keep to, each mistake named by its key.

use super::{MAX_KEY_WEIGHT, MAX_POOL_STREAMS, ProviderKeySection, ProviderSection, RateScope};
use crate::config::env::is_env_name;
use crate::config::{ConfigError, between, invalid, is_id};
use andaime_provider::Limits;
use std::collections::{HashMap, HashSet};

const ID: &str = "use 1 to 32 lowercase letters, digits and -";
const VARIABLE: &str = "must be an environment variable name: A-Z, 0-9 and _";
const ONE_ADDRESS: &str = "set base_url or base_url_env, not both";
const WEB_ADDRESS: &str = "must start with https:// or http://";

/// The most streams of one provider or one key.
const MAX_STREAMS: u32 = 1024;

pub(super) fn validate_provider(id: &str, p: &ProviderSection) -> Result<(), ConfigError> {
    let at = format!("providers.{id}");
    has_an_address(&at, p)?;
    names_its_variables(&at, p)?;
    if p.model.trim().is_empty() {
        return Err(invalid(format!("{at}.model"), "must name a model"));
    }
    if p.account.as_deref().is_some_and(|account| !is_id(account)) {
        return Err(invalid(format!("{at}.account"), ID));
    }
    sizes_fit(&at, p)?;
    prices_are_numbers(&at, p)?;
    p.limits.validate().map_err(|e| invalid(format!("{at}.limits"), e.to_string()))?;
    let mut keys = KeyPool { id, provider: p, ids: HashSet::new(), streams: 0, accounts: HashMap::new() };
    for (i, key) in p.keys.iter().enumerate() {
        keys.add(i, key)?;
    }
    keys.streams_fit(&at)
}

fn is_web_address(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

/// Whether the provider at `at` says once where it is. One with keys may leave it to them.
fn has_an_address(at: &str, p: &ProviderSection) -> Result<(), ConfigError> {
    let wrong = |problem| Err(invalid(format!("{at}.base_url"), problem));
    match (p.base_url.is_empty(), &p.base_url_env) {
        (true, None) if p.keys.is_empty() => wrong("set base_url or base_url_env"),
        (false, Some(_)) => wrong(ONE_ADDRESS),
        (false, None) if !is_web_address(&p.base_url) => wrong(WEB_ADDRESS),
        _ => Ok(()),
    }
}

fn names_its_variables(at: &str, p: &ProviderSection) -> Result<(), ConfigError> {
    for (field, name) in [("base_url_env", &p.base_url_env), ("api_key_env", &p.api_key_env)] {
        if name.as_deref().is_some_and(|name| !is_env_name(name)) {
            return Err(invalid(format!("{at}.{field}"), VARIABLE));
        }
    }
    Ok(())
}

fn sizes_fit(at: &str, p: &ProviderSection) -> Result<(), ConfigError> {
    between(format!("{at}.streams"), p.streams, 1..=MAX_STREAMS)?;
    if p.context_window < 1024 {
        return Err(invalid(format!("{at}.context_window"), "must be at least 1024 tokens"));
    }
    if p.max_tokens == 0 || p.max_tokens >= p.context_window {
        return Err(invalid(format!("{at}.max_tokens"), "must be at least 1 and less than context_window"));
    }
    Ok(())
}

fn prices_are_numbers(at: &str, p: &ProviderSection) -> Result<(), ConfigError> {
    let Some(prices) = &p.prices else { return Ok(()) };
    for (field, value) in [
        ("input_cache_hit", prices.input_cache_hit),
        ("input_cache_miss", prices.input_cache_miss),
        ("output", prices.output),
    ] {
        if !(value.is_finite() && value >= 0.0) {
            return Err(invalid(format!("{at}.prices.{field}"), "must be a number, 0 or more"));
        }
    }
    Ok(())
}

/// The keys of one provider, as far as they were read.
struct KeyPool<'a> {
    id: &'a str,
    provider: &'a ProviderSection,
    ids: HashSet<&'a str>,
    /// The streams of all that are enabled.
    streams: u64,
    /// The first key on each account whose limiter they share: which one it is, and its limits.
    accounts: HashMap<String, (usize, Limits)>,
}

impl<'a> KeyPool<'a> {
    /// Checks key `i`, by itself and beside those before it.
    fn add(&mut self, i: usize, key: &'a ProviderKeySection) -> Result<(), ConfigError> {
        let at = format!("providers.{}.keys[{i}]", self.id);
        if !is_id(&key.id) {
            return Err(invalid(format!("{at}.id"), ID));
        }
        if !self.ids.insert(key.id.as_str()) {
            return Err(invalid(format!("{at}.id"), format!("`{}` is used twice", key.id)));
        }
        self.has_an_address(&at, key)?;
        self.has_a_secret(&at, key)?;
        if key.billing_account.as_deref().is_some_and(|account| !is_id(account)) {
            return Err(invalid(format!("{at}.billing_account"), ID));
        }
        between(format!("{at}.weight"), key.weight, 1..=MAX_KEY_WEIGHT)?;
        let streams = key.streams.unwrap_or(self.provider.streams);
        between(format!("{at}.streams"), streams, 1..=MAX_STREAMS)?;
        let usual = &self.provider.limits;
        let limits = key.limits.as_ref().map_or_else(|| usual.clone(), |own| own.merge(usual));
        limits.validate().map_err(|e| invalid(format!("{at}.limits"), e.to_string()))?;
        if key.enabled {
            self.streams = self.streams.saturating_add(u64::from(streams));
        }
        if self.provider.rate_scope == RateScope::Account {
            self.agrees_on_limits(i, key, limits)?;
        }
        Ok(())
    }

    /// Whether the key at `at` says once where it is, or its provider does.
    fn has_an_address(&self, at: &str, key: &ProviderKeySection) -> Result<(), ConfigError> {
        let wrong = |problem| Err(invalid(format!("{at}.base_url"), problem));
        match (&key.base_url, &key.base_url_env) {
            (Some(_), Some(_)) => wrong(ONE_ADDRESS),
            (Some(url), None) if !is_web_address(url) => wrong(WEB_ADDRESS),
            (None, Some(name)) if !is_env_name(name) => Err(invalid(format!("{at}.base_url_env"), VARIABLE)),
            (None, None) if self.provider.base_url.is_empty() && self.provider.base_url_env.is_none() => {
                wrong("set base_url or base_url_env on the key or the provider")
            }
            _ => Ok(()),
        }
    }

    /// Whether the key at `at` names the variable that holds it, or its provider does.
    fn has_a_secret(&self, at: &str, key: &ProviderKeySection) -> Result<(), ConfigError> {
        let wrong = |problem| Err(invalid(format!("{at}.api_key_env"), problem));
        match &key.api_key_env {
            Some(name) if !is_env_name(name) => wrong(VARIABLE),
            None if self.provider.api_key_env.is_none() => wrong("set api_key_env on the key or the provider"),
            _ => Ok(()),
        }
    }

    /// Whether key `i` has the `limits` of those that bill to its account: they share one limiter.
    fn agrees_on_limits(&mut self, i: usize, key: &ProviderKeySection, limits: Limits) -> Result<(), ConfigError> {
        let id = self.id;
        let account = key.billing_account.as_deref().unwrap_or_else(|| self.provider.account_id(id));
        match self.accounts.get(account) {
            Some((first, theirs)) if *theirs != limits => Err(invalid(
                format!("providers.{id}.keys[{i}].limits"),
                format!(
                    "must equal providers.{id}.keys[{first}].limits: both bill to account `{account}` with rate_scope account"
                ),
            )),
            Some(_) => Ok(()),
            None => {
                self.accounts.insert(account.to_owned(), (i, limits));
                Ok(())
            }
        }
    }

    fn streams_fit(&self, at: &str) -> Result<(), ConfigError> {
        if self.streams > u64::from(MAX_POOL_STREAMS) {
            return Err(invalid(
                format!("{at}.streams"),
                format!("the enabled keys' streams add up to {}: at most {MAX_POOL_STREAMS}", self.streams),
            ));
        }
        Ok(())
    }
}
