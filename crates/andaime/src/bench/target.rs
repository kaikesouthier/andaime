//! The providers to measure, each with its models, its client and its account's limiter.

use andaime_controller::config::{Config, Env};
use andaime_provider::{Limiter, OpenAiClient, OpenAiConfig, Secret};
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::sync::Arc;

/// One provider to measure.
pub(crate) struct Target {
    pub(super) provider: String,
    pub(super) account: String,
    pub(super) host: String,
    pub(super) models: Vec<String>,
    pub(super) client: Arc<OpenAiClient>,
    pub(super) limiter: Arc<Limiter>,
}

/// The providers to measure, from the config: `only` picks some (default all), `models`
/// replaces each one's own. Every provider of one account shares one limiter.
pub(crate) fn targets(cfg: &Config, env: &Env, only: &[String], models: &[String]) -> Result<Vec<Target>> {
    if cfg.providers.is_empty() {
        bail!("andaime.toml has no [providers]: pass --config with the providers to measure");
    }
    if let Some(unknown) = only.iter().find(|id| !cfg.providers.contains_key(*id)) {
        let known: Vec<&str> = cfg.providers.keys().map(String::as_str).collect();
        bail!("no provider {unknown:?} in andaime.toml (it has {})", known.join(", "));
    }
    let mut limiters: BTreeMap<String, Arc<Limiter>> = BTreeMap::new();
    let mut out = Vec::new();
    for (id, p) in cfg.providers.iter().filter(|(id, _)| only.is_empty() || only.contains(id)) {
        let base_url = p.base_url(env).with_context(|| match &p.base_url_env {
            Some(name) => format!("providers.{id}: the variable {name} (its base_url_env) is not set"),
            None => format!("providers.{id}: no base_url"),
        })?;
        let api_key = match &p.api_key_env {
            Some(name) => Some(Secret::new(
                env.get(name)
                    .with_context(|| format!("providers.{id}: the variable {name} (its api_key_env) is not set"))?,
            )),
            None => None,
        };
        let client = OpenAiClient::new(OpenAiConfig {
            api_key,
            send_reasoning: p.sends_reasoning(&base_url),
            ..OpenAiConfig::new(id.clone(), base_url.clone())
        })
        .with_context(|| format!("providers.{id}"))?;
        let account = p.account_id(id).to_owned();
        let limiter = if let Some(limiter) = limiters.get(&account) {
            Arc::clone(limiter)
        } else {
            let limiter =
                Limiter::new(account.clone(), p.limits.clone()).with_context(|| format!("providers.{id}.limits"))?;
            limiters.insert(account.clone(), Arc::clone(&limiter));
            limiter
        };
        let models = if models.is_empty() {
            std::iter::once(p.model.clone()).chain(p.fast_model.clone()).filter(|m| !m.is_empty()).collect()
        } else {
            models.to_vec()
        };
        let host = reqwest::Url::parse(&base_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| u.port().map_or_else(|| h.to_owned(), |port| format!("{h}:{port}"))))
            .unwrap_or_else(|| "?".to_owned());
        out.push(Target { provider: id.clone(), account, host, models, client: Arc::new(client), limiter });
    }
    Ok(out)
}
