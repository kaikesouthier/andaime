//! What an account may cost in a day, and who stops when it did.

use super::{Config, ConfigError, invalid};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// A provider's prices, in dollars per million tokens (`[providers.<id>.prices]`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prices {
    /// Prompt tokens served from the provider's cache.
    pub input_cache_hit: f64,
    /// Prompt tokens not in the cache.
    pub input_cache_miss: f64,
    /// Completion tokens, reasoning included.
    pub output: f64,
}

/// A paid account's daily dollar budget (`[budget.<provider id>]`): it caps the account that
/// provider bills to, whichever of the account's providers spends.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetSection {
    /// Past this the panel warns.
    pub target_dollars_per_day: f64,
    /// At this the provider's account stops for the day (UTC): its route is skipped while a
    /// role keeps any other uncapped pool route; when no route is left, masters move to the
    /// worker provider, watchdogs leave it to the rules in code, the overseer waits.
    pub cap_dollars_per_day: f64,
    /// Where the account balance is read: a full URL, or a path such as `/user/balance` added to
    /// the provider's endpoint. Asked with the provider's key at start and once a day.
    #[serde(default)]
    pub balance_url: Option<String>,
    /// Below this account balance, in dollars, the panel and `andaime status` warn; 0 turns the
    /// alarm off. The account is shared with other users, so its balance is only this floor
    /// alarm: never Andaime's spend, which the budget counts from each response's usage.
    #[serde(default = "default_balance_floor")]
    pub balance_floor: f64,
}

/// The account balance below which Andaime warns, by default, in dollars.
pub const DEFAULT_BALANCE_FLOOR: f64 = 15.0;

fn default_balance_floor() -> f64 {
    DEFAULT_BALANCE_FLOOR
}

impl BudgetSection {
    /// The balance URL for a provider whose endpoint is `base_url`.
    #[must_use]
    pub fn balance_url(&self, base_url: &str) -> Option<String> {
        let url = self.balance_url.as_deref()?.trim();
        if url.starts_with('/') {
            Some(format!("{}{url}", base_url.trim().trim_end_matches('/')))
        } else {
            Some(url.to_owned())
        }
    }
}

impl Config {
    pub(super) fn validate_budget(&self) -> Result<(), ConfigError> {
        let mut capped: HashMap<String, &str> = HashMap::new();
        for (id, b) in &self.budget {
            let key = |field: &str| format!("budget.{id}.{field}");
            let Some(account) = self.budget_account(id) else {
                return Err(self.no_budget_account(id));
            };
            if let Some(provider) = self.providers.get(id)
                && provider.prices.is_none()
            {
                return Err(invalid(format!("budget.{id}"), format!("set [providers.{id}.prices] to count dollars")));
            }
            // Every provider billing the account (through its keys included) spends its money,
            // so each must be priced.
            let billing: Vec<&String> = self
                .providers
                .iter()
                .filter(|(other, _)| self.provider_bills_account(other, &account))
                .map(|(other, _)| other)
                .collect();
            if billing.is_empty() {
                return Err(invalid(format!("budget.{id}"), format!("no provider bills to account `{account}`")));
            }
            if let Some(other) =
                billing.iter().find(|other| self.providers.get(**other).is_none_or(|p| p.prices.is_none()))
            {
                return Err(invalid(
                    format!("providers.{other}.prices"),
                    format!("must be set: the provider bills to account `{account}`, which [budget.{id}] caps"),
                ));
            }
            if let Some(first) = capped.insert(account.clone(), id) {
                return Err(invalid(
                    format!("budget.{id}"),
                    format!("account `{account}` already has [budget.{first}]: one budget per account"),
                ));
            }
            if !(b.target_dollars_per_day.is_finite() && b.target_dollars_per_day > 0.0) {
                return Err(invalid(key("target_dollars_per_day"), "must be more than 0"));
            }
            if !(b.cap_dollars_per_day.is_finite() && b.cap_dollars_per_day >= b.target_dollars_per_day) {
                return Err(invalid(key("cap_dollars_per_day"), "must be at least target_dollars_per_day"));
            }
            if let Some(url) = b.balance_url.as_deref().map(str::trim)
                && !(url.starts_with('/') || url.starts_with("https://") || url.starts_with("http://"))
            {
                return Err(invalid(key("balance_url"), "must be an http(s) URL, or a path starting with /"));
            }
            if !(b.balance_floor.is_finite() && b.balance_floor >= 0.0) {
                return Err(invalid(key("balance_floor"), "must be 0 (no alarm) or more"));
            }
        }
        Ok(())
    }

    /// Why `[budget.<id>]` names no billing account: a missing provider, a provider whose keys
    /// bill elsewhere (suggesting the accounts to budget), or only disabled keys billing `id`.
    fn no_budget_account(&self, id: &str) -> ConfigError {
        if let Some(p) = self.providers.get(id)
            && !p.keys.is_empty()
        {
            let accounts = p.billing_accounts(id);
            if accounts.is_empty() {
                return invalid(
                    format!("budget.{id}"),
                    format!("providers.{id} has no enabled keys: enable a key or remove the budget"),
                );
            }
            let choices: Vec<String> = accounts.iter().map(|account| format!("[budget.{account}]")).collect();
            return invalid(
                format!("budget.{id}"),
                format!(
                    "`{id}` is not a billing account of providers.{id}'s keys ({}): write one of {}",
                    accounts.join(", "),
                    choices.join(" or ")
                ),
            );
        }
        let disabled: Vec<&str> = self
            .providers
            .iter()
            .filter(|(provider, p)| {
                p.resolved_keys(provider).into_iter().any(|key| !key.enabled && key.billing_account == id)
            })
            .map(|(provider, _)| provider.as_str())
            .collect();
        if !disabled.is_empty() {
            return invalid(
                format!("budget.{id}"),
                format!(
                    "only disabled keys of providers.{} bill to account `{id}`: enable a key or remove the budget",
                    disabled.join(", ")
                ),
            );
        }
        invalid(format!("budget.{id}"), format!("there is no [providers.{id}] to budget"))
    }

    /// The billing account a `[budget.<name>]` caps: the provider `name`'s account as before, or
    /// a billing account named by one of the providers' keys.
    #[must_use]
    pub fn budget_account(&self, name: &str) -> Option<String> {
        if let Some(p) = self.providers.get(name) {
            let accounts = p.billing_accounts(name);
            if accounts.len() == 1 {
                return accounts.into_iter().next();
            }
            let default = p.account_id(name);
            if accounts.iter().any(|a| a == default) {
                return Some(default.to_owned());
            }
            if accounts.iter().any(|a| a == name) {
                return Some(name.to_owned());
            }
            return None;
        }
        for (id, p) in &self.providers {
            if p.billing_accounts(id).iter().any(|a| a == name) {
                return Some(name.to_owned());
            }
        }
        None
    }

    /// Every budget name and the billing account it caps.
    #[must_use]
    pub fn budget_accounts(&self) -> BTreeMap<String, String> {
        self.budget.keys().filter_map(|id| self.budget_account(id).map(|account| (id.clone(), account))).collect()
    }

    /// Whether any `[budget]` caps `account`.
    #[must_use]
    pub fn is_account_budgeted(&self, account: &str) -> bool {
        self.budget_accounts().values().any(|a| a == account)
    }

    /// Whether a provider (through its legacy account or any of its keys) bills to `account`.
    #[must_use]
    pub fn provider_bills_account(&self, provider: &str, account: &str) -> bool {
        self.providers.get(provider).is_some_and(|p| p.billing_accounts(provider).iter().any(|a| a == account))
    }

    /// The account `provider` bills to, if a `[budget]` caps it.
    #[must_use]
    pub fn budgeted_account<'a>(&'a self, provider: &'a str) -> Option<&'a str> {
        let p = self.providers.get(provider)?;
        if p.keys.is_empty() {
            let account = p.account_id(provider);
            return self.is_account_budgeted(account).then_some(account);
        }
        for key in &p.keys {
            if !key.enabled {
                continue;
            }
            let account = key.billing_account.as_deref().unwrap_or_else(|| p.account_id(provider));
            if self.is_account_budgeted(account) {
                return Some(account);
            }
        }
        None
    }

    /// Whether a `[budget]` caps any account `provider` bills to.
    #[must_use]
    pub fn is_budgeted(&self, provider: &str) -> bool {
        self.budgeted_account(provider).is_some()
    }
}

#[cfg(test)]
#[path = "budget_tests.rs"]
mod tests;
