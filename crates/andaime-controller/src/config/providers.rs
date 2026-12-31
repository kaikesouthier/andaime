//! `[providers]`: the AI servers, their keys, and the limits of their accounts.

mod accounts;
mod rules;

use super::budget::Prices;
use super::env::Env;
use super::{Config, ConfigError};
use accounts::Accounts;
use andaime_provider::{Lane, Limits};
use rules::validate_provider;
use serde::{Deserialize, Serialize};

/// How explicit provider keys share rate limiters: one per key (the default) or one per billing
/// account. Legacy providers with no `keys` table always keep one limiter per account.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateScope {
    /// Every key has its own limiter (independent token bucket, pause and concurrency cap).
    #[default]
    Key,
    /// Keys of one billing account share one limiter, as providers of an account do today.
    Account,
}

/// One credential and optional endpoint override of a provider's key pool
/// (`[[providers.<id>.keys]]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderKeySection {
    /// Stable key id, unique within its provider.
    pub id: String,
    /// The environment variable that holds this key; never the key itself. Falls back to the
    /// provider's `api_key_env`.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Optional endpoint override; else the provider's endpoint.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Or the environment variable that holds the endpoint override.
    #[serde(default)]
    pub base_url_env: Option<String>,
    /// Limits merged over the provider's defaults.
    #[serde(default)]
    pub limits: Option<KeyLimitsSection>,
    /// Streams this key adds to its provider's scheduler pool; defaults to the provider's.
    #[serde(default)]
    pub streams: Option<u32>,
    /// Selection weight; 1 by default.
    #[serde(default = "default_key_weight")]
    pub weight: u32,
    /// A disabled key is not built or selected.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// The budget/account this key bills to; defaults to the provider's `account`.
    #[serde(default)]
    pub billing_account: Option<String>,
}

fn default_key_weight() -> u32 {
    1
}

pub(super) fn default_enabled() -> bool {
    true
}

/// A provider key's partial limits: omitted fields inherit the provider's `limits`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeyLimitsSection {
    pub max_concurrency: Option<u32>,
    pub max_rps: Option<f64>,
    pub climb_rps: Option<f64>,
    pub burst: Option<u32>,
    pub max_tpm: Option<u64>,
    pub reserve_for_control: Option<u32>,
    pub min_rps: Option<f64>,
    pub decrease_factor: Option<f64>,
    pub recover_after_secs: Option<f64>,
    pub increase_every_secs: Option<f64>,
    pub increase_step: Option<f64>,
    pub default_pause_secs: Option<f64>,
    pub max_backoff_secs: Option<f64>,
    pub max_pause_secs: Option<f64>,
}

impl KeyLimitsSection {
    /// `base` with every field this key sets replaced.
    #[must_use]
    pub fn merge(&self, base: &Limits) -> Limits {
        Limits {
            max_concurrency: self.max_concurrency.unwrap_or(base.max_concurrency),
            max_rps: self.max_rps.unwrap_or(base.max_rps),
            climb_rps: self.climb_rps.unwrap_or(base.climb_rps),
            burst: self.burst.unwrap_or(base.burst),
            max_tpm: self.max_tpm.unwrap_or(base.max_tpm),
            reserve_for_control: self.reserve_for_control.unwrap_or(base.reserve_for_control),
            min_rps: self.min_rps.unwrap_or(base.min_rps),
            decrease_factor: self.decrease_factor.unwrap_or(base.decrease_factor),
            recover_after_secs: self.recover_after_secs.unwrap_or(base.recover_after_secs),
            increase_every_secs: self.increase_every_secs.unwrap_or(base.increase_every_secs),
            increase_step: self.increase_step.unwrap_or(base.increase_step),
            default_pause_secs: self.default_pause_secs.unwrap_or(base.default_pause_secs),
            max_backoff_secs: self.max_backoff_secs.unwrap_or(base.max_backoff_secs),
            max_pause_secs: self.max_pause_secs.unwrap_or(base.max_pause_secs),
        }
    }
}

/// The most streams all enabled keys of one provider may add up to.
pub const MAX_POOL_STREAMS: u32 = 4096;
/// The largest selection weight of one key.
pub const MAX_KEY_WEIGHT: u32 = 1024;

/// A provider key resolved against its provider's defaults. Legacy providers (no `keys` table)
/// resolve to one synthesized key with `id = "default"` that keeps today's account names.
#[derive(Clone, Debug)]
pub struct ResolvedKey {
    pub provider: String,
    pub id: String,
    pub api_key_env: Option<String>,
    pub base_url: String,
    pub base_url_env: Option<String>,
    pub limits: Limits,
    pub streams: u32,
    pub weight: u32,
    pub enabled: bool,
    pub billing_account: String,
    /// True for the synthesized single key of a provider without a `keys` table.
    pub legacy: bool,
}

impl ResolvedKey {
    /// The endpoint: the key's own override, else its provider's.
    #[must_use]
    pub fn base_url(&self, env: &Env) -> Option<String> {
        if !self.base_url.is_empty() {
            return Some(self.base_url.clone());
        }
        self.base_url_env.as_deref().and_then(|name| env.get(name))
    }

    /// The name of the limiter serving this key under `scope`. Legacy keys and account-scope
    /// pools keep the billing account's name; per-key limiters are named `provider/key`.
    #[must_use]
    pub fn limiter_name(&self, scope: RateScope) -> String {
        if self.legacy || scope == RateScope::Account {
            self.billing_account.clone()
        } else {
            format!("{}/{}", self.provider, self.id)
        }
    }
}

/// An OpenAI-compatible model provider.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderSection {
    /// The endpoint, such as `https://api.example.com/v1`.
    pub base_url: String,
    /// Or the environment variable that holds it.
    pub base_url_env: Option<String>,
    /// The environment variable that holds the key; never the key itself.
    pub api_key_env: Option<String>,
    pub model: String,
    /// A fast model for watchdogs, if the provider has one.
    pub fast_model: Option<String>,
    pub accepts_images: bool,
    /// Send assistant reasoning back as `reasoning_content` (DeepSeek's thinking mode within a
    /// tool loop needs it; most other providers reject the field). Off by default; DeepSeek's
    /// own API gets it without this setting.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub send_reasoning: bool,
    /// The lane that mostly uses it; the panel groups by it.
    pub lane: Lane,
    /// The provider account it bills to; the provider's id if unset. Every provider of one
    /// account shares one limiter, because the provider limits the account as a whole, so
    /// they must declare the same `limits`.
    pub account: Option<String>,
    pub limits: Limits,
    /// API streams the scheduler hands out for the account: its pool size. Providers of one
    /// account must declare the same.
    pub streams: u32,
    /// The models' context window, in tokens.
    pub context_window: u32,
    /// The answer size asked for, in tokens.
    pub max_tokens: u32,
    /// Dollars per million tokens: needed to budget the provider.
    pub prices: Option<Prices>,
    /// Explicit credentials/endpoints of one logical provider. Empty keeps the legacy single-key
    /// behaviour (one limiter and one scheduler pool per account).
    pub keys: Vec<ProviderKeySection>,
    /// How explicit keys share limiters; ignored when `keys` is empty.
    pub rate_scope: RateScope,
}

impl Default for ProviderSection {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            base_url_env: None,
            api_key_env: None,
            model: String::new(),
            fast_model: None,
            accepts_images: false,
            send_reasoning: false,
            lane: Lane::Bulk,
            account: None,
            limits: Limits::default(),
            streams: 4,
            context_window: 65_536,
            max_tokens: 8_192,
            prices: None,
            keys: Vec::new(),
            rate_scope: RateScope::Key,
        }
    }
}

impl ProviderSection {
    /// The account whose limiter this provider uses.
    #[must_use]
    pub fn account_id<'a>(&'a self, provider_id: &'a str) -> &'a str {
        self.account.as_deref().unwrap_or(provider_id)
    }

    /// The endpoint: `base_url`, else the value of the variable `base_url_env` names.
    #[must_use]
    pub fn base_url(&self, env: &Env) -> Option<String> {
        if !self.base_url.is_empty() {
            return Some(self.base_url.clone());
        }
        self.base_url_env.as_deref().and_then(|name| env.get(name))
    }

    /// Whether assistant reasoning goes back as `reasoning_content` to the provider at
    /// `base_url`: when configured, or for DeepSeek's own API (`api.deepseek.com`), whose
    /// thinking mode requires it whenever tools are offered. Third-party servers serving
    /// DeepSeek models may reject the field, so they must set `send_reasoning = true`.
    #[must_use]
    pub fn sends_reasoning(&self, base_url: &str) -> bool {
        self.send_reasoning || is_deepseek_api(base_url)
    }

    /// Every key of this provider, with the provider's defaults merged in. A provider without a
    /// `keys` table yields its one legacy key, whose limiter and scheduler names stay the
    /// billing account's id exactly as before.
    #[must_use]
    pub fn resolved_keys(&self, provider_id: &str) -> Vec<ResolvedKey> {
        let default_account = self.account_id(provider_id).to_owned();
        if self.keys.is_empty() {
            return vec![ResolvedKey {
                provider: provider_id.to_owned(),
                id: "default".to_owned(),
                api_key_env: self.api_key_env.clone(),
                base_url: self.base_url.clone(),
                base_url_env: self.base_url_env.clone(),
                limits: self.limits.clone(),
                streams: self.streams,
                weight: 1,
                enabled: true,
                billing_account: default_account,
                legacy: true,
            }];
        }
        self.keys
            .iter()
            .map(|k| {
                let endpoint_override = k.base_url.is_some() || k.base_url_env.is_some();
                let (base_url, base_url_env) = if endpoint_override {
                    (k.base_url.clone().unwrap_or_default(), k.base_url_env.clone())
                } else {
                    (self.base_url.clone(), self.base_url_env.clone())
                };
                ResolvedKey {
                    provider: provider_id.to_owned(),
                    id: k.id.clone(),
                    api_key_env: k.api_key_env.clone().or_else(|| self.api_key_env.clone()),
                    base_url,
                    base_url_env,
                    limits: k.limits.as_ref().map_or_else(|| self.limits.clone(), |l| l.merge(&self.limits)),
                    streams: k.streams.unwrap_or(self.streams),
                    weight: k.weight,
                    enabled: k.enabled,
                    billing_account: k.billing_account.clone().unwrap_or_else(|| default_account.clone()),
                    legacy: false,
                }
            })
            .collect()
    }

    /// The distinct billing accounts this provider's enabled keys bill to, sorted.
    #[must_use]
    pub fn billing_accounts(&self, provider_id: &str) -> Vec<String> {
        let mut accounts: Vec<String> =
            self.resolved_keys(provider_id).into_iter().filter(|k| k.enabled).map(|k| k.billing_account).collect();
        accounts.sort();
        accounts.dedup();
        accounts
    }
}

/// Whether `base_url` points at DeepSeek's own API: `deepseek.com` or a host under it.
fn is_deepseek_api(base_url: &str) -> bool {
    let Ok(url) = url::Url::parse(base_url.trim()) else { return false };
    let Some(host) = url.host_str() else { return false };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "deepseek.com" || host.ends_with(".deepseek.com")
}

impl Config {
    /// Checks every provider, and that those that bill to one account agree on what it allows.
    pub(super) fn validate_providers(&self) -> Result<(), ConfigError> {
        let mut accounts = Accounts::default();
        for (id, p) in &self.providers {
            validate_provider(id, p)?;
            // Explicit key pools validate their own merged limits (and account-scope keys
            // sharing a billing account must agree on them; checked below).
            if p.keys.is_empty() {
                accounts.add_provider(id, p)?;
            }
        }
        for (id, p) in &self.providers {
            if !p.keys.is_empty() && p.rate_scope == RateScope::Account {
                accounts.add_keys(id, p)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "providers_tests.rs"]
mod tests;
