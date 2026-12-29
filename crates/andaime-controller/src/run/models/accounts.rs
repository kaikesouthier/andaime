//! The accounts behind the provider pools, for whoever steers by their numbers.
//!
//! Several pools can draw on one account, such as three models of one provider under the same key. Each has streams of
//! its own, so one that nobody uses looks like free room. It is none while the account itself is full.

use super::KeyStatus;
use andaime_provider::LimitTelemetry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// One account that provider pools draw on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    /// The answers it gives now.
    pub at_work: u32,
    /// How many it gives at once: what it is set to, or less where it refused more.
    pub places: u32,
    /// The pools that draw on it, by name.
    pub pools: BTreeSet<String>,
}

/// The accounts of `keys`, with the places that `limits` found for them.
pub(super) fn of(keys: &[KeyStatus], limits: &[LimitTelemetry]) -> Vec<Account> {
    let mut found: BTreeMap<&str, Account> = BTreeMap::new();
    for key in keys {
        let account = found.entry(&key.billing_account).or_insert_with(|| Account {
            name: key.billing_account.clone(),
            at_work: key.limiter.in_use,
            places: limits
                .iter()
                .find(|l| l.account == key.billing_account)
                .map_or(key.limiter.max_concurrency, |l| l.effective_concurrency),
            pools: BTreeSet::new(),
        });
        account.pools.insert(key.provider.clone());
    }
    found.into_values().collect()
}

/// The digest's lines on them: one for the accounts that the same pools draw on, and what follows from it.
pub(in crate::run) fn told(accounts: &[Account]) -> String {
    let mut groups: BTreeMap<&BTreeSet<String>, Vec<&Account>> = BTreeMap::new();
    for account in accounts {
        groups.entry(&account.pools).or_default().push(account);
    }
    let mut text = String::new();
    for (pools, accounts) in &groups {
        let named: Vec<String> = pools.iter().map(|p| format!("`{p}`")).collect();
        let busy: Vec<String> = accounts
            .iter()
            .map(|a| format!("`{}` gives {} of at most {} answers at once", a.name, a.at_work, a.places))
            .collect();
        let _ = write!(text, "- Behind {}: {}.", named.join(", "), busy.join("; "));
        if pools.len() > 1 {
            text.push_str(
                " These pools share that: a free stream in one of them is no free place, and moving work there gains \
                 nothing.",
            );
        }
        text.push('\n');
    }
    if !groups.is_empty() {
        text.push_str(
            "- What an account gives at once is found from what it refuses (429). It is the account's size, not a \
             fault: only a further account adds places, and nobody has to be told of it again.\n",
        );
    }
    text
}

#[cfg(test)]
#[path = "accounts_tests.rs"]
mod tests;
