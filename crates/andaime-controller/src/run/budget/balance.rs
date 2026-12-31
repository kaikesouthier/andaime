//! What the provider says is left on an account: read once a day, and told when it falls too low.

use super::{Budget, Write};
use crate::config::{Config, Env, ResolvedKey};
use andaime_provider::{BalanceClient, Secret};
use andaime_store::{Level, Matter, NewEvent};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The kind of the event announcing an account balance below its floor.
pub const BALANCE_EVENT: &str = "balance";

/// How often the balance loop looks whether a day's balance check is due.
pub const BALANCE_POLL: Duration = Duration::from_secs(3600);

impl Budget {
    /// The account's balance fell below its floor: one warning, linking to the Providers page.
    fn announce_low_balance(&self, budget: &str, usd: f64, floor: f64) {
        tracing::warn!(budget, balance = usd, floor, "the account balance is below its floor");
        self.send(Write::Event(NewEvent {
            level: Level::Warn,
            kind: BALANCE_EVENT,
            subject: budget.to_owned(),
            title: low_balance_title(budget, floor),
            detail: format!(
                "${usd:.2} at the last check. The account is shared with other users: this is its balance, \
                 not Andaime's spend."
            ),
            link: "providers",
        }));
    }

    /// The provider refuses an account, or the `key` of it, that has no money. One warning per
    /// episode, naming what refused it, what the server said, and when it is checked next.
    pub(in crate::run) fn announce_unpaid(
        &self,
        provider: &str,
        key: Option<&str>,
        said: &str,
        retry_in: std::time::Duration,
    ) {
        let whose =
            key.map_or_else(|| format!("provider {provider}"), |key| format!("key {key} of provider {provider}"));
        let next = crate::run::unpaid::wait_text(retry_in);
        tracing::warn!(provider, key, said, retry_in_ms = retry_in.as_millis(), "a provider account has no money");
        self.send(Write::Event(NewEvent {
            level: Level::Warn,
            kind: "owner",
            subject: Matter::Infrastructure.to_string(),
            title: format!("The account of {whose} has no money and refuses every request"),
            detail: format!(
                "It said: {said}. Pay it, or take it out of the settings. Until then what runs on it takes its other \
                 models, if it has any. Its next check is in {next}; failed probes back off up to once an hour and \
                 are not announced again until it answers."
            ),
            link: "providers",
        }));
    }

    /// An account or key that had no money answers again: the end of its episode, for the
    /// activity feed (Info, so it raises no attention item).
    pub(in crate::run) fn announce_recovered(&self, provider: &str, key: Option<&str>) {
        let whose =
            key.map_or_else(|| format!("provider {provider}"), |key| format!("key {key} of provider {provider}"));
        tracing::info!(provider, key, "a provider account that had no money answers again");
        self.send(Write::Event(NewEvent {
            level: Level::Info,
            kind: "owner",
            subject: Matter::Infrastructure.to_string(),
            title: format!("The account of {whose} answers again"),
            detail: "It is no longer marked unpaid and can take requests again.".to_owned(),
            link: "providers",
        }));
    }

    /// When the balance of budget `name`'s account last came back, in Unix milliseconds.
    #[must_use]
    pub fn balance_checked_at(&self, name: &str) -> Option<i64> {
        self.books().accounts.values().find(|a| a.name == name).and_then(|a| a.balance_checked_at)
    }

    /// Reads the balance of every account whose check is due: at most once per UTC day each.
    /// A failure is logged and waits for the next day.
    pub async fn check_balances(&self) {
        for (account, client) in &self.balances {
            let due = {
                let mut books = self.books();
                let day = books.roll(self.clock.now_ms());
                books.accounts.get_mut(account).is_some_and(|a| {
                    let due = a.balance_day != Some(day);
                    if due {
                        a.balance_day = Some(day);
                    }
                    due
                })
            };
            if !due {
                continue;
            }
            match client.usd().await {
                Ok(Some(usd)) => {
                    tracing::info!(%account, provider = %client.id(), balance = usd, "account balance (shared)");
                    let fell = self.books().accounts.get_mut(account).and_then(|a| {
                        a.balance = Some(usd);
                        a.balance_checked_at = Some(self.clock.now_ms());
                        let floor = a.floor()?;
                        let was_below = std::mem::replace(&mut a.below_floor, usd < floor);
                        (a.below_floor && !was_below).then(|| (a.name.clone(), floor))
                    });
                    if let Some((name, floor)) = fell {
                        self.announce_low_balance(&name, usd, floor);
                    }
                    self.changes.send_modify(|n| *n = n.wrapping_add(1));
                }
                Ok(None) => tracing::warn!(%account, "the balance answer has no US dollar entry"),
                Err(e) => tracing::warn!(%account, error = %e, "could not read the balance"),
            }
        }
    }

    /// Checks balances now and then every [`BALANCE_POLL`], each at most once a day, until
    /// `shutdown`.
    pub async fn balance_loop(self: Arc<Self>, shutdown: CancellationToken) {
        if self.balances.is_empty() {
            return;
        }
        let mut tick = tokio::time::interval(BALANCE_POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                () = shutdown.cancelled() => return,
            }
            // An endpoint that does not answer must not hold up the controller's stop.
            if shutdown.run_until_cancelled(self.check_balances()).await.is_none() {
                return;
            }
        }
    }
}

/// The warning for budget `budget`'s account balance below `floor`: "the deepseek account's
/// balance is below $15".
#[must_use]
pub fn low_balance_title(budget: &str, floor: f64) -> String {
    format!("the {budget} account's balance is below ${}", whole_dollars(floor))
}

/// Dollars without cents when there are none: `15`, `12.50`.
#[must_use]
pub fn whole_dollars(usd: f64) -> String {
    if usd.fract() == 0.0 { format!("{usd:.0}") } else { format!("{usd:.2}") }
}

/// The first enabled key billing to `account`, in provider order: the endpoint and key used to
/// read that account's balance.
fn first_enabled_key(config: &Config, account: &str) -> Option<ResolvedKey> {
    for (id, p) in &config.providers {
        for key in p.resolved_keys(id) {
            if key.enabled && key.billing_account == account {
                return Some(key);
            }
        }
    }
    None
}

/// The balance client of budget `id` for `account`, or why there is none.
pub(super) fn balance_client(id: &str, config: &Config, env: &Env, account: &str) -> Result<BalanceClient, String> {
    let b = config.budget.get(id).ok_or("no budget")?;
    let key = first_enabled_key(config, account).ok_or("no enabled provider key bills this account")?;
    let base = key.base_url(env).unwrap_or_default();
    let url = b.balance_url(&base).ok_or("no balance_url")?;
    if url.starts_with('/') {
        return Err("the provider's endpoint is unset".into());
    }
    let secret = match &key.api_key_env {
        Some(name) => Some(Secret::new(env.get(name).ok_or_else(|| format!("the variable {name} is unset"))?)),
        None => None,
    };
    BalanceClient::new(id, url, secret).map_err(|e| e.to_string())
}

#[cfg(test)]
#[path = "balance_tests.rs"]
mod tests;
