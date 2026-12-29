//! What bills to one account shares its limiter, so it must agree on what the account allows.

use super::{ProviderSection, ResolvedKey};
use crate::config::{ConfigError, invalid};
use andaime_provider::Limits;
use std::collections::HashMap;

/// Who bills to each account, as far as the providers were read.
#[derive(Default)]
pub(super) struct Accounts<'a> {
    /// The first provider without keys of its own, by account.
    providers: HashMap<&'a str, (&'a str, &'a ProviderSection)>,
    /// The first of the keys that share their account's limiter, by account: its place and its limits.
    keys: HashMap<String, (String, Limits)>,
}

impl<'a> Accounts<'a> {
    /// Adds provider `id`, which has no keys of its own.
    pub(super) fn add_provider(&mut self, id: &'a str, p: &'a ProviderSection) -> Result<(), ConfigError> {
        let account = p.account_id(id);
        let Some((first, other)) = self.providers.get(account) else {
            self.providers.insert(account, (id, p));
            return Ok(());
        };
        if other.limits != p.limits {
            return Err(invalid(
                format!("providers.{id}.limits"),
                format!("must equal providers.{first}.limits: both bill to account `{account}`"),
            ));
        }
        if other.streams != p.streams {
            return Err(invalid(
                format!("providers.{id}.streams"),
                format!("must equal providers.{first}.streams: both bill to account `{account}`"),
            ));
        }
        Ok(())
    }

    /// Adds the keys of provider `id`, which share one limiter per billing account: so those billing the same
    /// account (including across providers, and legacy providers on it) must agree on limits.
    pub(super) fn add_keys(&mut self, id: &str, p: &ProviderSection) -> Result<(), ConfigError> {
        for (i, key) in p.resolved_keys(id).into_iter().enumerate() {
            if key.enabled {
                self.add_key(format!("providers.{id}.keys[{i}]"), key)?;
            }
        }
        Ok(())
    }

    fn add_key(&mut self, at: String, key: ResolvedKey) -> Result<(), ConfigError> {
        let account = key.billing_account;
        if self.providers.get(account.as_str()).is_some_and(|(_, p)| p.limits != key.limits) {
            return Err(invalid(
                format!("{at}.limits"),
                format!("must equal the limits of account `{account}`: keys with rate_scope account share its limiter"),
            ));
        }
        match self.keys.get(&account) {
            Some((first, limits)) if *limits != key.limits => Err(invalid(
                format!("{at}.limits"),
                format!("must equal {first}.limits: both bill to account `{account}` with rate_scope account"),
            )),
            Some(_) => Ok(()),
            None => {
                self.keys.insert(account, (at, key.limits));
                Ok(())
            }
        }
    }
}
