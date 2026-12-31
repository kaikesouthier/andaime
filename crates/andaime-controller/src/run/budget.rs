//! The paid accounts' daily dollar budgets (`[budget.<provider>]`).
//!
//! A budget caps the account its provider bills to: every provider of that account spends from
//! it, each at its own prices (cached input, uncached input and output, per million tokens). A
//! provider with explicit keys may bill different accounts per key (`billing_account`): a
//! booking made on a known key is charged to that key's account, and a legacy booking (no key, or
//! a provider without explicit keys) to the provider's account as before. Every request's
//! [`Usage`] is counted per UTC day: in memory for the budget, and in the store's `usage_daily`
//! table for every provider, so a controller restart reads the day back; the store also counts it
//! under the role that sent it (`usage_by_role`), the project it was made for (`usage_by_project`)
//! and the provider key and billing account that served it (`usage_by_key`). A restart rebuilds
//! each budgeted account's spend for the day from `usage_by_key`, falling back to the provider's
//! account for legacy rows with an empty key. Past
//! `target_dollars_per_day` the day is [`SpendState::Warn`]; at `cap_dollars_per_day` it is
//! [`SpendState::Capped`] until the next UTC day. The day only moves forward: a booking that read
//! the clock just before midnight, or a clock stepped back, counts on the day already begun.
//!
//! # Admission and its worst case
//!
//! Every request on a budgeted account asks [`Budget::reserve`] first (the `models` routes wrap
//! the account's clients for that). It is refused once the day's spend plus the reservations of
//! the requests in flight reach the cap; otherwise it reserves the most it can cost (its
//! [`Ceiling`](andaime_provider::Ceiling): every prompt byte a token at the cache-miss price,
//! plus its whole `max_tokens` of output) until its stream ends, when the session books its real
//! usage. The requests in flight therefore never pass the cap together by more than the last one
//! admitted: the day ends below the cap plus one request's reservation, a few cents at DeepSeek's
//! prices (a 300 KB prompt at $0.30 and 16k tokens of output at $1.20 per million reserve
//! $0.11). The bound loosens only by the attempts the limiter retries after a billed failure (an
//! empty reply, a cut stream: at most `MAX_ATTEMPTS - 1` more ceilings per request, booked as
//! they fail but never reserved), and the instant between a stream's end, which releases its
//! reservation, and the session's booking of it.
//!
//! # What is counted
//!
//! The budget counts Andaime's own spend, priced from the usage each response reports, never
//! from the account's balance: the account is shared with other users. Every attempt is booked
//! once, by whoever saw it end: the session (or the watchdog, the audit) for an answer whose
//! stream reached it, the limiter's [`UsageSink`] for an attempt that failed before its output or
//! was dropped while out. An attempt that reported no usage is booked at its ceiling: the whole
//! prompt uncached, and what arrived of the answer, or its whole `max_tokens` when it was cut
//! short; so an estimate only ever counts high. An attempt refused before it ran (an HTTP error
//! status, a 429, no connection) is not billed and books nothing.
//!
//! The controller has one budget for all its projects, as they spend from the same accounts: the cap
//! is theirs together. Whose a request was is known from the [`Share`](andaime_provider::Share) it was
//! made on, and stored for the owner to see; no cap reads it.
//!
//! # The balance: a floor alarm
//!
//! The account balance is read at start and at most once a day after, if the budget names a
//! `balance_url`. A failed read is logged and never stops anything. The account is shared with
//! other users, so its balance says nothing of Andaime's spend: it is shown as the account's,
//! never compared with the spend, and no spend is inferred from its drops. Its one use is the
//! floor (`balance_floor`, $15 unless set, 0 for none): a reading below it is announced once (a
//! warning event linking to the Providers page), and the Overview and `andaime status` warn while
//! the last reading stays below it.

mod account;
mod balance;
mod clock;
mod reserve;
#[cfg(test)]
mod testkit;

pub use balance::{BALANCE_EVENT, BALANCE_POLL, low_balance_title, whole_dollars};
pub use clock::{Clock, ManualClock, SystemClock, utc_day};
pub use reserve::{OverBudget, Reservation};

use super::meter::{Meter, Speed};
use super::{Spend, SpendState};
use crate::config::{Config, Env, Prices};
use account::{Account, Books, Priced};
use andaime_core::{Usage, UsageRole};
use andaime_provider::{BalanceClient, UsageSink, current_share};
use andaime_store::{Level, NewEvent, Store, StoreError};
use balance::balance_client;
use clock::{day_name, day_number};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::{mpsc, oneshot, watch};

/// What `usage` costs at `prices`, in dollars. Cached prompt tokens are priced as cache hits,
/// the rest of the prompt as misses; output includes reasoning.
#[must_use]
pub fn dollars(prices: &Prices, usage: &Usage) -> f64 {
    let cached = usage.cache_read_tokens.min(usage.input_tokens);
    let missed = usage.input_tokens - cached;
    let per_million = tokens_f64(cached) * prices.input_cache_hit
        + tokens_f64(missed) * prices.input_cache_miss
        + tokens_f64(usage.output_tokens) * prices.output;
    per_million / 1_000_000.0
}

/// A token count as a float: exact below 2^53, which no day's count reaches.
#[allow(clippy::cast_precision_loss)]
fn tokens_f64(n: u64) -> f64 {
    n as f64
}

/// A write for the store, done in order by one task.
enum Write {
    Usage {
        day: String,
        provider: String,
        model: String,
        role: UsageRole,
        project: Option<String>,
        key: Option<String>,
        account: String,
        usage: Usage,
    },
    Event(NewEvent),
    Flush(oneshot::Sender<()>),
}

/// The budgets of every paid account, and the usage counter of every provider.
pub struct Budget {
    clock: Arc<dyn Clock>,
    /// The providers a budget covers, by id: the account a legacy (keyless) booking bills to, and
    /// their prices.
    providers: BTreeMap<String, Priced>,
    /// Every provider's keys, by provider then key id: the billing account each one spends from.
    /// Legacy providers without explicit keys have their one synthesized `"default"` key.
    keys: BTreeMap<String, BTreeMap<String, String>>,
    /// Every configured provider's default billing account, budgeted or not.
    defaults: BTreeMap<String, String>,
    /// The price list of each budgeted account, for a provider that names none of its own.
    account_prices: BTreeMap<String, Prices>,
    /// Every provider's billing accounts (its keys' accounts), enabled keys only.
    provider_accounts: BTreeMap<String, Vec<String>>,
    books: Mutex<Books>,
    /// Balance checks, with the account each is for.
    balances: Vec<(String, BalanceClient)>,
    writes: Option<mpsc::UnboundedSender<Write>>,
    /// Bumped when an account's state or balance changes, for the panel's live pages.
    changes: watch::Sender<u64>,
    /// What all requests used in the last minute, whoever made them.
    meter: Meter,
}

impl std::fmt::Debug for Budget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Budget")
            .field("providers", &self.providers)
            .field("books", &*self.books())
            .finish_non_exhaustive()
    }
}

impl Budget {
    /// The budgets of `config`, counted in memory only. Balance checks use the providers' keys
    /// from `env`; a provider whose endpoint or key is unset gets no balance check.
    #[must_use]
    pub fn new(config: &Config, env: &Env, clock: Arc<dyn Clock>) -> Self {
        let mut accounts = BTreeMap::new();
        let mut providers: BTreeMap<String, Priced> = BTreeMap::new();
        let mut balances = Vec::new();
        let mut provider_accounts = BTreeMap::new();
        let mut keys = BTreeMap::new();
        let mut defaults = BTreeMap::new();
        let mut account_prices = BTreeMap::new();
        for (id, p) in &config.providers {
            defaults.insert(id.clone(), p.account_id(id).to_owned());
            let resolved = p.resolved_keys(id);
            let mut accounts_of: Vec<String> =
                resolved.iter().filter(|k| k.enabled).map(|k| k.billing_account.clone()).collect();
            accounts_of.sort();
            accounts_of.dedup();
            provider_accounts.insert(id.clone(), accounts_of);
            let by_key: BTreeMap<String, String> = resolved.into_iter().map(|k| (k.id, k.billing_account)).collect();
            keys.insert(id.clone(), by_key);
        }
        for (id, b) in &config.budget {
            let Some(account) = config.budget_account(id) else { continue };
            let prices = config.providers.get(id).and_then(|p| p.prices).or_else(|| {
                config
                    .providers
                    .iter()
                    .find(|(other, _)| config.provider_bills_account(other, &account))
                    .and_then(|(_, p)| p.prices)
            });
            let Some(prices) = prices else { continue };
            if accounts.contains_key(&account) {
                tracing::warn!(budget = %id, %account, "a second budget of one account is ignored");
                continue;
            }
            // Validation prices every provider of a budgeted account; one that is not (a config
            // built in code) spends at the budget's own prices.
            for (other, q) in &config.providers {
                if !config.provider_bills_account(other, &account) {
                    continue;
                }
                let priced = Priced { account: account.clone(), prices: q.prices.unwrap_or(prices) };
                if let Some(existing) = providers.get(other) {
                    if existing.account != q.account_id(other) && q.account_id(other) == account {
                        providers.insert(other.clone(), priced);
                    }
                } else {
                    providers.insert(other.clone(), priced);
                }
            }
            if b.balance_url.is_some() {
                match balance_client(id, config, env, &account) {
                    Ok(client) => balances.push((account.clone(), client)),
                    Err(why) => tracing::warn!(budget = %id, "no balance check: {why}"),
                }
            }
            account_prices.insert(account.clone(), prices);
            accounts.insert(
                account,
                Account {
                    name: id.clone(),
                    target: b.target_dollars_per_day,
                    cap: b.cap_dollars_per_day,
                    spent: 0.0,
                    reserved: 0.0,
                    in_flight: 0,
                    balance: None,
                    balance_checked_at: None,
                    balance_day: None,
                    floor: b.balance_floor,
                    below_floor: false,
                    announced: SpendState::Normal,
                },
            );
        }
        let books = Books { day: day_number(clock.now_ms()), accounts };
        let (changes, _) = watch::channel(0);
        let meter = Meter::new(clock.now_ms());
        Self {
            clock,
            providers,
            keys,
            defaults,
            account_prices,
            provider_accounts,
            books: Mutex::new(books),
            balances,
            writes: None,
            changes,
            meter,
        }
    }

    /// The budgets of `config`, with today's usage read back from `store`, and every later
    /// request's usage written to it. Must run inside a Tokio runtime: it starts the task that
    /// writes.
    ///
    /// # Errors
    /// Today's usage could not be read.
    pub async fn load(
        config: &Config,
        env: &Env,
        store: Store,
        clock: Arc<dyn Clock>,
    ) -> Result<Arc<Self>, StoreError> {
        let mut budget = Self::new(config, env, clock);
        let day = day_name(budget.books().day);
        let rows = store.usage_by_key_on(&day).await?;
        {
            let mut books = budget.books();
            for row in rows {
                let usage = Usage {
                    input_tokens: row.input,
                    output_tokens: row.output,
                    reasoning_tokens: 0,
                    cache_read_tokens: row.cached,
                };
                // Legacy rows and empty keys fall back to the provider's account as before.
                if row.key.is_empty() {
                    let Some(p) = budget.providers.get(&row.provider) else { continue };
                    if let Some(a) = books.accounts.get_mut(&p.account) {
                        a.spent += dollars(&p.prices, &usage);
                    }
                    continue;
                }
                let account = if row.account.is_empty() {
                    budget
                        .key_account(&row.provider, &row.key)
                        .map(str::to_owned)
                        .or_else(|| budget.providers.get(&row.provider).map(|p| p.account.clone()))
                } else {
                    Some(row.account)
                };
                let Some(account) = account else { continue };
                let Some(prices) = budget.prices_for(&row.provider, &account) else { continue };
                if let Some(a) = books.accounts.get_mut(&account) {
                    a.spent += dollars(&prices, &usage);
                }
            }
            for (account, a) in &mut books.accounts {
                a.announced = a.state();
                tracing::info!(%account, budget = %a.name, %day, dollars = a.spent, state = ?a.announced, "budget loaded");
            }
        }
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(write_loop(store, rx));
        budget.writes = Some(tx);
        Ok(Arc::new(budget))
    }

    /// [`new`](Self::new), with the usage it books for a test to add up.
    #[cfg(test)]
    pub(crate) fn listened(config: &Config, env: &Env, clock: Arc<dyn Clock>) -> (Arc<Self>, Booked) {
        let mut budget = Self::new(config, env, clock);
        let (tx, rx) = mpsc::unbounded_channel();
        budget.writes = Some(tx);
        (Arc::new(budget), Booked(rx))
    }

    fn books(&self) -> MutexGuard<'_, Books> {
        self.books.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The billing account of `key` of `provider`, when the configuration names such a key.
    fn key_account(&self, provider: &str, key: &str) -> Option<&str> {
        self.keys.get(provider).and_then(|keys| keys.get(key)).map(String::as_str)
    }

    /// What `provider`'s usage on `account` costs: the provider's prices, or the account's budget
    /// prices when the provider names none.
    fn prices_for(&self, provider: &str, account: &str) -> Option<Prices> {
        self.providers.get(provider).map(|p| p.prices).or_else(|| self.account_prices.get(account).copied())
    }

    fn send(&self, write: Write) {
        if let Some(tx) = &self.writes
            && tx.send(write).is_err()
        {
            tracing::warn!("the usage writer has stopped; usage is counted in memory only");
        }
    }

    /// Counts one request's usage: against the billing account of `provider`'s selected `key` if
    /// one is given and known, else against the provider's own account as before, if a budget
    /// covers it; and in the store's daily usage for every provider, there under `role`, its
    /// key and billing account as well; and for the project on whose share this is called
    /// ([`on_share`](andaime_provider::on_share)), if any. A key on an unbudgeted account is
    /// recorded under that account and never charged to another key's budget.
    pub fn record(&self, role: UsageRole, provider: &str, model: &str, key: Option<&str>, usage: &Usage) {
        self.meter.add(self.clock.now_ms(), usage);
        let (day, change, account) = {
            let mut books = self.books();
            // The clock is read under the lock, so the day counted never goes back.
            let day = books.roll(self.clock.now_ms());
            let (account, change) = match key.and_then(|k| self.key_account(provider, k)) {
                Some(account) => {
                    let change = self.prices_for(provider, account).and_then(|prices| {
                        let a = books.accounts.get_mut(account)?;
                        a.spent += dollars(&prices, usage);
                        let state = a.state();
                        (state != a.announced).then(|| {
                            a.announced = state;
                            (a.name.clone(), state, a.spent, a.target, a.cap)
                        })
                    });
                    (account.to_owned(), change)
                }
                None => match self.providers.get(provider) {
                    Some(p) => {
                        let change = books.accounts.get_mut(&p.account).and_then(|a| {
                            a.spent += dollars(&p.prices, usage);
                            let state = a.state();
                            (state != a.announced).then(|| {
                                a.announced = state;
                                (a.name.clone(), state, a.spent, a.target, a.cap)
                            })
                        });
                        (p.account.clone(), change)
                    }
                    None => (self.defaults.get(provider).cloned().unwrap_or_default(), None),
                },
            };
            (day_name(day), change, account)
        };
        let share = current_share();
        let project = Some(share.name()).filter(|name| !name.is_empty()).map(ToString::to_string);
        let (provider, model) = (provider.to_owned(), model.to_owned());
        let key = key.map(str::to_owned);
        self.send(Write::Usage { day, provider, model, role, project, key, account, usage: *usage });
        if let Some((name, state, spent, target, cap)) = change {
            self.announce(&name, state, spent, target, cap);
            self.changes.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    /// How much all projects together read and write now.
    #[must_use]
    pub fn speed(&self) -> Speed {
        self.meter.speed(self.clock.now_ms())
    }

    fn announce(&self, budget: &str, state: SpendState, spent: f64, target: f64, cap: f64) {
        let (level, title, detail) = match state {
            SpendState::Normal => return,
            SpendState::Warn => (
                Level::Warn,
                format!("{budget} spend is past its daily target"),
                format!("${spent:.2} today, target ${target:.2}, cap ${cap:.2}"),
            ),
            SpendState::Capped => (
                Level::Bad,
                format!("{budget} reached its daily cap"),
                format!(
                    "${spent:.2} today, cap ${cap:.2}: roles on this account move to their fallback or stop until \
                     00:00 UTC; roles on other providers are unaffected"
                ),
            ),
        };
        tracing::warn!(budget, state = ?state, dollars = spent, target, cap, "budget state changed");
        self.send(Write::Event(NewEvent {
            level,
            kind: "budget",
            subject: budget.to_owned(),
            title,
            detail,
            link: "",
        }));
    }

    /// Whether a budget covers `provider`'s account(s).
    #[must_use]
    pub fn is_budgeted(&self, provider: &str) -> bool {
        self.providers.contains_key(provider)
    }

    /// Whether a budget caps `account` (a legacy account or a key's billing account).
    #[must_use]
    pub fn is_budgeted_account(&self, account: &str) -> bool {
        self.books().accounts.contains_key(account)
    }

    /// Whether one more request on `account` may start now (its spend and reservations are
    /// below the cap).
    #[must_use]
    pub fn account_admits(&self, account: &str) -> bool {
        let mut books = self.books();
        books.roll(self.clock.now_ms());
        books.accounts.get(account).is_none_or(Account::admits)
    }

    /// Where one billing account's day stands; [`SpendState::Normal`] when not budgeted.
    #[must_use]
    pub fn account_state(&self, account: &str) -> SpendState {
        let mut books = self.books();
        books.roll(self.clock.now_ms());
        books.accounts.get(account).map_or(SpendState::Normal, Account::state)
    }

    /// Why `account` cannot admit a request now, when it cannot.
    #[must_use]
    pub fn over_budget_for_account(&self, account: &str) -> Option<OverBudget> {
        let mut books = self.books();
        books.roll(self.clock.now_ms());
        let a = books.accounts.get(account)?;
        (!a.admits()).then(|| OverBudget { budget: a.name.clone() })
    }

    /// Where the day of `provider`'s account(s) stands; [`SpendState::Normal`] for a provider no
    /// budget covers. A provider with keys on several billing accounts is capped only when every
    /// one of its accounts is capped.
    #[must_use]
    pub fn state(&self, provider: &str) -> SpendState {
        let mut books = self.books();
        books.roll(self.clock.now_ms());
        if let Some(accounts) = self.provider_accounts.get(provider) {
            let mut any_budgeted = false;
            let mut all_capped = true;
            let mut any_warn = false;
            for account in accounts {
                match books.accounts.get(account) {
                    Some(a) => {
                        any_budgeted = true;
                        match a.state() {
                            SpendState::Capped => {}
                            SpendState::Warn => {
                                all_capped = false;
                                any_warn = true;
                            }
                            SpendState::Normal => all_capped = false,
                        }
                    }
                    None => all_capped = false,
                }
            }
            if !any_budgeted {
                return SpendState::Normal;
            }
            if all_capped {
                return SpendState::Capped;
            }
            return if any_warn { SpendState::Warn } else { SpendState::Normal };
        }
        let Some(p) = self.providers.get(provider) else { return SpendState::Normal };
        books.accounts.get(&p.account).map_or(SpendState::Normal, Account::state)
    }

    /// Every budgeted account's day, by account.
    #[must_use]
    pub fn spend(&self) -> Vec<Spend> {
        let mut books = self.books();
        let day = day_name(books.roll(self.clock.now_ms()));
        books
            .accounts
            .values()
            .map(|a| Spend {
                provider: a.name.clone(),
                day: day.clone(),
                dollars: a.spent,
                target: a.target,
                cap: a.cap,
                balance: a.balance,
                balance_shared: true,
                balance_floor: a.floor(),
                state: a.state(),
            })
            .collect()
    }

    /// Changes each time an account's state (normal, warn, capped) or balance changes.
    #[must_use]
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Waits until every usage and event recorded so far is in the store.
    pub async fn flush(&self) {
        let Some(tx) = &self.writes else { return };
        let (done, wait) = oneshot::channel();
        if tx.send(Write::Flush(done)).is_ok() {
            let _ = wait.await;
        }
    }
}

/// The usage of attempts the provider limiter retried or failed itself counts like any other,
/// under the key that served them.
impl UsageSink for Budget {
    fn book(&self, role: UsageRole, provider: &str, model: &str, key: Option<&str>, usage: &Usage) {
        self.record(role, provider, model, key, usage);
    }
}

async fn write_loop(store: Store, mut rx: mpsc::UnboundedReceiver<Write>) {
    while let Some(write) = rx.recv().await {
        match write {
            Write::Usage { day, provider, model, role, project, key, account, usage } => {
                let project = project.as_deref();
                if let Err(e) = store
                    .add_usage(&day, &provider, &model, role.as_str(), project, key.as_deref(), Some(&account), &usage)
                    .await
                {
                    tracing::warn!(%provider, %model, %role, error = %e, "could not store usage");
                }
            }
            Write::Event(event) => {
                if let Err(e) = store.add_event(event).await {
                    tracing::warn!(error = %e, "could not record a budget event");
                }
            }
            Write::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// What a [`Budget::listened`] booked.
#[cfg(test)]
pub(crate) struct Booked(mpsc::UnboundedReceiver<Write>);

#[cfg(test)]
impl Booked {
    /// The requests and the prompt tokens of each project since the last call.
    pub(crate) fn by_project(&mut self) -> Vec<(String, u64, u64)> {
        let mut projects: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        while let Ok(write) = self.0.try_recv() {
            if let Write::Usage { project: Some(project), usage, .. } = write {
                let (requests, input) = projects.entry(project).or_default();
                *requests += 1;
                *input += usage.input_tokens;
            }
        }
        projects.into_iter().map(|(project, (requests, input))| (project, requests, input)).collect()
    }

    /// Every event announced since the last call: level, kind, subject, title and detail.
    pub(crate) fn events(&mut self) -> Vec<(Level, &'static str, String, String, String)> {
        let mut said = Vec::new();
        while let Ok(write) = self.0.try_recv() {
            if let Write::Event(event) = write {
                said.push((event.level, event.kind, event.subject, event.title, event.detail));
            }
        }
        said
    }
}

#[cfg(test)]
mod tests;
