//! The paid accounts' daily dollar budgets (`[budget.<provider>]`).
//!
//! A budget caps the account its provider bills to: every provider of that account spends from
//! it, each at its own prices (cached input, uncached input and output, per million tokens).
//! Every request's [`Usage`] is counted per UTC day: in memory for the budget, and in the store's
//! `usage_daily` table for every provider, so a controller restart reads the day back; the store
//! also counts it under the role that sent it (`usage_by_role`) and the project it was made for
//! (`usage_by_project`), which the budget never reads. Past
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

use crate::config::{Config, Env, Prices, ResolvedKey};
use crate::run::meter::{Meter, Speed};
use crate::run::{Spend, SpendState};
use andaime_core::{Usage, UsageRole};
use andaime_provider::{BalanceClient, Secret, UsageSink, current_share};
use andaime_store::{Level, Matter, NewEvent, Store, StoreError};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

/// The kind of the event announcing an account balance below its floor.
pub const BALANCE_EVENT: &str = "balance";

/// How often the balance loop looks whether a day's balance check is due.
pub const BALANCE_POLL: Duration = Duration::from_secs(3600);

const MS_PER_DAY: i64 = 86_400_000;

/// Wall-clock time in milliseconds since the Unix epoch. Injected so tests can move the day.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

/// The system's clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        andaime_store::now_ms()
    }
}

/// A clock that moves only when told: for tests.
#[derive(Debug, Default)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    #[must_use]
    pub fn new(now_ms: i64) -> Arc<Self> {
        Arc::new(Self(AtomicI64::new(now_ms)))
    }

    pub fn set(&self, now_ms: i64) {
        self.0.store(now_ms, Ordering::SeqCst);
    }

    pub fn advance(&self, by: Duration) {
        let ms = i64::try_from(by.as_millis()).unwrap_or(i64::MAX);
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// The UTC day of a Unix time in milliseconds, as `YYYY-MM-DD`.
#[must_use]
pub fn utc_day(ms: i64) -> String {
    day_name(day_number(ms))
}

/// The UTC day of a Unix time in milliseconds, in days since 1970-01-01.
fn day_number(ms: i64) -> i64 {
    ms.div_euclid(MS_PER_DAY)
}

/// The `days`-th day since 1970-01-01, as `YYYY-MM-DD`.
fn day_name(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Year, month and day of the `days`-th day since 1970-01-01, in the proleptic Gregorian
/// calendar (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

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

/// Why a request was refused: its account's day is at its cap.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the {budget} budget for today is used up")]
pub struct OverBudget {
    /// The budget's name (`[budget.<name>]`).
    pub budget: String,
}

/// A provider a budget covers: the account it bills to, and its prices.
#[derive(Clone, Debug)]
struct Priced {
    account: String,
    prices: Prices,
}

/// One budgeted account's day.
#[derive(Debug)]
struct Account {
    /// The budget's name: the provider `[budget.<name>]` names.
    name: String,
    target: f64,
    cap: f64,
    /// Dollars booked today.
    spent: f64,
    /// Dollars reserved by the requests in flight, and how many they are.
    reserved: f64,
    in_flight: u32,
    /// The account's balance at the last check: shared with other users, never Andaime's spend.
    balance: Option<f64>,
    /// When the provider last answered a balance check, in Unix milliseconds.
    balance_checked_at: Option<i64>,
    /// The day the balance was last asked for, in days since the epoch.
    balance_day: Option<i64>,
    /// Below this balance Andaime warns; 0 for never.
    floor: f64,
    /// Whether the last balance read was below the floor, so each fall below it is announced once.
    below_floor: bool,
    /// The state last announced, so each change is announced once.
    announced: SpendState,
}

impl Account {
    /// A new day starts from zero. Reservations stay: their requests are still running, and
    /// book on the new day.
    fn new_day(&mut self) {
        self.spent = 0.0;
        self.announced = SpendState::Normal;
    }

    fn state(&self) -> SpendState {
        if self.spent >= self.cap {
            SpendState::Capped
        } else if self.spent > self.target {
            SpendState::Warn
        } else {
            SpendState::Normal
        }
    }

    /// Whether one more request may start: the spend and every reservation are below the cap.
    fn admits(&self) -> bool {
        self.spent + self.reserved < self.cap
    }

    /// The floor, if it is set.
    fn floor(&self) -> Option<f64> {
        (self.floor > 0.0).then_some(self.floor)
    }

    fn release(&mut self, dollars: f64) {
        self.in_flight = self.in_flight.saturating_sub(1);
        // Exactly zero once nothing is in flight, so rounding never piles up.
        self.reserved = if self.in_flight == 0 { 0.0 } else { (self.reserved - dollars).max(0.0) };
    }
}

/// The day counted and every account's state in it, under one lock.
#[derive(Debug)]
struct Books {
    /// The UTC day counted, in days since the epoch. It only moves forward.
    day: i64,
    /// By account.
    accounts: BTreeMap<String, Account>,
}

impl Books {
    /// Moves to the clock's day when it is later than the one counted, and returns the day
    /// counted. A clock reading of an earlier day counts on the current one.
    fn roll(&mut self, now_ms: i64) -> i64 {
        let today = day_number(now_ms);
        if today > self.day {
            self.day = today;
            self.accounts.values_mut().for_each(Account::new_day);
        }
        self.day
    }
}

/// A write for the store, done in order by one task.
enum Write {
    Usage { day: String, provider: String, model: String, role: UsageRole, project: Option<String>, usage: Usage },
    Event(NewEvent),
    Flush(oneshot::Sender<()>),
}

/// The budgets of every paid account, and the usage counter of every provider.
pub struct Budget {
    clock: Arc<dyn Clock>,
    /// The providers a budget covers, by id.
    providers: BTreeMap<String, Priced>,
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
        for (id, p) in &config.providers {
            let mut keys: Vec<String> =
                p.resolved_keys(id).into_iter().filter(|k| k.enabled).map(|k| k.billing_account).collect();
            keys.sort();
            keys.dedup();
            provider_accounts.insert(id.clone(), keys);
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
        Self { clock, providers, provider_accounts, books: Mutex::new(books), balances, writes: None, changes, meter }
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
        let rows = store.usage_on(&day).await?;
        {
            let mut books = budget.books();
            for row in rows {
                let Some(p) = budget.providers.get(&row.provider) else { continue };
                let usage = Usage {
                    input_tokens: row.input,
                    output_tokens: row.output,
                    reasoning_tokens: 0,
                    cache_read_tokens: row.cached,
                };
                if let Some(a) = books.accounts.get_mut(&p.account) {
                    a.spent += dollars(&p.prices, &usage);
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

    fn send(&self, write: Write) {
        if let Some(tx) = &self.writes
            && tx.send(write).is_err()
        {
            tracing::warn!("the usage writer has stopped; usage is counted in memory only");
        }
    }

    /// Counts one request's usage: against its account's budget if it has one, and in the
    /// store's daily usage for every provider, there under `role` as well; and for the project on
    /// whose share this is called ([`on_share`](andaime_provider::on_share)), if any.
    pub fn record(&self, role: UsageRole, provider: &str, model: &str, usage: &Usage) {
        self.meter.add(self.clock.now_ms(), usage);
        let (day, change) = {
            let mut books = self.books();
            // The clock is read under the lock, so the day counted never goes back.
            let day = books.roll(self.clock.now_ms());
            let change = self.providers.get(provider).and_then(|p| {
                let a = books.accounts.get_mut(&p.account)?;
                a.spent += dollars(&p.prices, usage);
                let state = a.state();
                (state != a.announced).then(|| {
                    a.announced = state;
                    (a.name.clone(), state, a.spent, a.target, a.cap)
                })
            });
            (day_name(day), change)
        };
        let share = current_share();
        let project = Some(share.name()).filter(|name| !name.is_empty()).map(ToString::to_string);
        let (provider, model) = (provider.to_owned(), model.to_owned());
        self.send(Write::Usage { day, provider, model, role, project, usage: *usage });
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

    /// Admits one request of `provider` that may read `prompt_tokens` and write `output_tokens`:
    /// what that costs at most (the prompt as uncached input) is reserved until the returned
    /// [`Reservation`] is dropped. A provider no budget covers is always admitted.
    ///
    /// # Errors
    /// The account's spend and reservations have reached its cap.
    pub fn reserve(
        self: &Arc<Self>,
        provider: &str,
        prompt_tokens: u64,
        output_tokens: u64,
    ) -> Result<Reservation, OverBudget> {
        let Some(p) = self.providers.get(provider) else { return Ok(Reservation::none()) };
        let mut books = self.books();
        books.roll(self.clock.now_ms());
        let Some(a) = books.accounts.get_mut(&p.account) else { return Ok(Reservation::none()) };
        if !a.admits() {
            return Err(OverBudget { budget: a.name.clone() });
        }
        let most = Usage { input_tokens: prompt_tokens, output_tokens, ..Usage::default() };
        let held = dollars(&p.prices, &most);
        a.reserved += held;
        a.in_flight = a.in_flight.saturating_add(1);
        Ok(Reservation { budget: Some(Arc::clone(self)), account: p.account.clone(), dollars: held })
    }

    fn release(&self, account: &str, dollars: f64) {
        if let Some(a) = self.books().accounts.get_mut(account) {
            a.release(dollars);
        }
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

    /// The provider refuses an account, or the `key` of it, that has no money.
    pub(super) fn announce_unpaid(&self, provider: &str, key: Option<&str>, said: &str) {
        let whose =
            key.map_or_else(|| format!("provider {provider}"), |key| format!("key {key} of provider {provider}"));
        tracing::warn!(provider, key, said, "a provider account has no money");
        self.send(Write::Event(NewEvent {
            level: Level::Warn,
            kind: "owner",
            subject: Matter::Infrastructure.to_string(),
            title: format!("The account of {whose} has no money and refuses every request"),
            detail: format!(
                "It said: {said}. Pay it, or take it out of the settings. Until then what runs on it takes its other \
                 models, if it has any. It is tried again once an hour."
            ),
            link: "providers",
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

    /// Admits one request of `provider` billing to `account`: reserves the most it can cost
    /// from that billing account's budget, if one covers it. The key pool uses this when keys
    /// of one provider may bill different accounts.
    ///
    /// # Errors
    /// The account's spend and reservations have reached its cap.
    pub fn reserve_account(
        self: &Arc<Self>,
        account: &str,
        provider: &str,
        prompt_tokens: u64,
        output_tokens: u64,
    ) -> Result<Reservation, OverBudget> {
        let Some(p) = self.providers.get(provider) else { return Ok(Reservation::none()) };
        let mut books = self.books();
        books.roll(self.clock.now_ms());
        let Some(a) = books.accounts.get_mut(account) else { return Ok(Reservation::none()) };
        if !a.admits() {
            return Err(OverBudget { budget: a.name.clone() });
        }
        let most = Usage { input_tokens: prompt_tokens, output_tokens, ..Usage::default() };
        let held = dollars(&p.prices, &most);
        a.reserved += held;
        a.in_flight = a.in_flight.saturating_add(1);
        Ok(Reservation { budget: Some(Arc::clone(self)), account: account.to_owned(), dollars: held })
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

    /// When the balance of budget `name`'s account last came back, in Unix milliseconds.
    #[must_use]
    pub fn balance_checked_at(&self, name: &str) -> Option<i64> {
        self.books().accounts.values().find(|a| a.name == name).and_then(|a| a.balance_checked_at)
    }

    /// Changes each time an account's state (normal, warn, capped) or balance changes.
    #[must_use]
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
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

    /// Waits until every usage and event recorded so far is in the store.
    pub async fn flush(&self) {
        let Some(tx) = &self.writes else { return };
        let (done, wait) = oneshot::channel();
        if tx.send(Write::Flush(done)).is_ok() {
            let _ = wait.await;
        }
    }
}

/// The usage of attempts the provider limiter retried or failed itself counts like any other.
impl UsageSink for Budget {
    fn book(&self, role: UsageRole, provider: &str, model: &str, usage: &Usage) {
        self.record(role, provider, model, usage);
    }
}

/// What one admitted request holds of its account's budget until it is dropped.
#[must_use = "the reservation is released when it is dropped"]
pub struct Reservation {
    budget: Option<Arc<Budget>>,
    account: String,
    dollars: f64,
}

impl Reservation {
    /// A reservation of nothing, for a provider no budget covers.
    fn none() -> Self {
        Self { budget: None, account: String::new(), dollars: 0.0 }
    }

    /// The dollars held.
    #[must_use]
    pub fn dollars(&self) -> f64 {
        self.dollars
    }
}

impl std::fmt::Debug for Reservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reservation").field("account", &self.account).field("dollars", &self.dollars).finish()
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(budget) = self.budget.take() {
            budget.release(&self.account, self.dollars);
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
fn balance_client(id: &str, config: &Config, env: &Env, account: &str) -> Result<BalanceClient, String> {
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

async fn write_loop(store: Store, mut rx: mpsc::UnboundedReceiver<Write>) {
    while let Some(write) = rx.recv().await {
        match write {
            Write::Usage { day, provider, model, role, project, usage } => {
                let project = project.as_deref();
                if let Err(e) = store.add_usage(&day, &provider, &model, role.as_str(), project, &usage).await {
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

    /// The kind, the subject and the title of what was announced since the last call.
    pub(crate) fn announced(&mut self) -> Vec<(&'static str, String, String)> {
        let mut said = Vec::new();
        while let Ok(write) = self.0.try_recv() {
            if let Write::Event(event) = write {
                said.push((event.kind, event.subject, event.title));
            }
        }
        said
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_provider::{Share, with_share};
    use axum::Router;
    use axum::routing::get;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;

    /// 2026-12-18T12:00:00Z.
    const NOON: i64 = 1_797_552_000_000 + 43_200_000;

    fn config(extra: &str) -> Config {
        Config::parse(&format!(
            r#"
            [providers.deepseek]
            base_url = "http://127.0.0.1:9"
            model = "deepseek-v4-pro"
            lane = "control"
            [providers.deepseek.prices]
            input_cache_hit = 0.1
            input_cache_miss = 1.0
            output = 2.0
            [budget.deepseek]
            target_dollars_per_day = 2.0
            cap_dollars_per_day = 5.0
            [providers.bulk]
            base_url = "http://127.0.0.1:9"
            model = "qwen"
            {extra}
            "#
        ))
        .unwrap()
    }

    /// Exactly `d` dollars at the test prices: output at $2 per million.
    fn costing(d: f64) -> Usage {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let output = (d * 500_000.0) as u64;
        Usage { output_tokens: output, ..Usage::default() }
    }

    #[test]
    fn days_are_utc_civil_dates() {
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(utc_day(-1), "1969-12-31");
        assert_eq!(utc_day(1_700_000_000_000), "2023-11-14");
        assert_eq!(utc_day(951_782_400_000), "2000-02-29");
        assert_eq!(utc_day(1_709_164_800_000), "2024-02-29");
        assert_eq!(utc_day(1_709_251_199_999), "2024-02-29");
        assert_eq!(utc_day(1_709_251_200_000), "2024-03-01");
        assert_eq!(utc_day(NOON), "2026-12-18");
        assert_eq!(utc_day(4_102_444_800_000), "2100-01-01");
    }

    #[test]
    fn dollars_split_cached_and_uncached_input() {
        let prices = Prices { input_cache_hit: 0.07, input_cache_miss: 0.27, output: 1.10 };
        let u = Usage {
            input_tokens: 1_000_000,
            cache_read_tokens: 750_000,
            output_tokens: 200_000,
            reasoning_tokens: 50_000,
        };
        let expected = 0.75 * 0.07 + 0.25 * 0.27 + 0.2 * 1.10;
        assert!((dollars(&prices, &u) - expected).abs() < 1e-12, "{}", dollars(&prices, &u));
        // A provider reporting more cached than total input is clamped, never negative.
        let odd = Usage { input_tokens: 10, cache_read_tokens: 20, ..Usage::default() };
        assert!((dollars(&prices, &odd) - 10.0 * 0.07 / 1e6).abs() < 1e-15);
        assert!(dollars(&prices, &Usage::default()).abs() < f64::EPSILON);
    }

    #[test]
    fn the_day_goes_normal_warn_capped() {
        let clock = ManualClock::new(NOON);
        let b = Budget::new(&config(""), &Env::default(), clock);
        let changes = b.changes();
        assert!(b.is_budgeted("deepseek") && !b.is_budgeted("bulk"));
        assert_eq!(b.state("deepseek"), SpendState::Normal);
        b.record(UsageRole::Plan, "deepseek", "deepseek-v4-pro", &costing(2.0));
        assert_eq!(b.state("deepseek"), SpendState::Normal, "at the target is not past it");
        assert!(!changes.has_changed().unwrap(), "spending alone is no change of state");
        b.record(UsageRole::Plan, "deepseek", "deepseek-v4-pro", &costing(1.0));
        assert_eq!(b.state("deepseek"), SpendState::Warn);
        assert_eq!(*changes.borrow(), 1, "each change of state is announced to the panel");
        b.record(UsageRole::Plan, "bulk", "qwen", &costing(100.0));
        assert_eq!(b.state("bulk"), SpendState::Normal, "an unbudgeted provider is never capped");
        b.record(UsageRole::Plan, "deepseek", "deepseek-flash", &costing(2.0));
        assert_eq!(b.state("deepseek"), SpendState::Capped);
        assert_eq!(*changes.borrow(), 2);
        let spend = b.spend();
        assert_eq!(spend.len(), 1);
        let s = &spend[0];
        assert_eq!((s.provider.as_str(), s.day.as_str(), s.state), ("deepseek", "2026-12-18", SpendState::Capped));
        assert!((s.dollars - 5.0).abs() < 1e-9 && (s.target - 2.0).abs() < 1e-9 && (s.cap - 5.0).abs() < 1e-9);
        assert_eq!(s.balance, None);
    }

    #[test]
    fn a_new_utc_day_starts_from_zero() {
        let clock = ManualClock::new(NOON);
        let b = Budget::new(&config(""), &Env::default(), Arc::clone(&clock) as Arc<dyn Clock>);
        b.record(UsageRole::Plan, "deepseek", "m", &costing(6.0));
        assert_eq!(b.state("deepseek"), SpendState::Capped);
        clock.advance(Duration::from_secs(11 * 3600 + 59 * 60));
        assert_eq!(b.state("deepseek"), SpendState::Capped, "23:59 is still the same day");
        clock.advance(Duration::from_secs(60));
        assert_eq!(b.state("deepseek"), SpendState::Normal);
        let s = &b.spend()[0];
        assert_eq!(s.day, "2026-12-19");
        assert!(s.dollars.abs() < f64::EPSILON);
        b.record(UsageRole::Plan, "deepseek", "m", &costing(3.0));
        assert_eq!(b.state("deepseek"), SpendState::Warn);
    }

    #[test]
    fn requests_are_admitted_while_spend_and_reservations_stay_under_the_cap() {
        let clock = ManualClock::new(NOON);
        let b = Arc::new(Budget::new(&config(""), &Env::default(), clock));
        b.record(UsageRole::Plan, "deepseek", "m", &costing(4.0));
        // 1M prompt tokens at $1 and 250k output at $2: $1.50 at most.
        let first = b.reserve("deepseek", 1_000_000, 250_000).unwrap();
        assert!((first.dollars() - 1.5).abs() < 1e-9, "{}", first.dollars());
        let over = OverBudget { budget: "deepseek".into() };
        assert_eq!(b.reserve("deepseek", 1, 1).unwrap_err(), over, "$4 spent and $1.50 in flight: full");
        assert_eq!(b.state("deepseek"), SpendState::Warn, "a reservation is not spend");
        assert!(b.reserve("bulk", u64::MAX, u64::MAX).is_ok(), "an unbudgeted provider is always admitted");
        // The request ends having cost less: the room comes back.
        drop(first);
        b.record(UsageRole::Plan, "deepseek", "m", &costing(0.5));
        let second = b.reserve("deepseek", 1, 1).unwrap();
        b.record(UsageRole::Plan, "deepseek", "m", &costing(0.5));
        assert_eq!(b.reserve("deepseek", 1, 1).unwrap_err(), over, "at the cap nothing starts");
        assert_eq!(b.state("deepseek"), SpendState::Capped);
        drop(second);
        let books = b.books();
        let a = &books.accounts["deepseek"];
        assert_eq!((a.in_flight, a.reserved), (0, 0.0), "every reservation is released, exactly");
    }

    #[test]
    fn reservations_outlive_the_day_they_were_made_on() {
        let clock = ManualClock::new(NOON);
        let b = Arc::new(Budget::new(&config(""), &Env::default(), Arc::clone(&clock) as Arc<dyn Clock>));
        b.record(UsageRole::Plan, "deepseek", "m", &costing(4.9));
        let late = b.reserve("deepseek", 0, 50_000).unwrap();
        clock.advance(Duration::from_secs(12 * 3600));
        assert_eq!(b.state("deepseek"), SpendState::Normal, "a new day");
        assert!((b.books().accounts["deepseek"].reserved - 0.1).abs() < 1e-9, "the request still runs");
        drop(late);
        assert_eq!(b.books().accounts["deepseek"].reserved, 0.0);
    }

    #[test]
    fn every_provider_of_a_budgeted_account_spends_from_its_budget() {
        let extra = r#"
            [providers.deepseek-fast]
            base_url = "http://127.0.0.1:9"
            model = "deepseek-flash"
            account = "deepseek"
            [providers.deepseek-fast.prices]
            input_cache_hit = 0.0
            input_cache_miss = 0.5
            output = 1.0
        "#;
        let b = Budget::new(&config(extra), &Env::default(), ManualClock::new(NOON));
        assert!(b.is_budgeted("deepseek-fast") && !b.is_budgeted("bulk"));
        // At its own prices: 2M output tokens at $1.
        b.record(
            UsageRole::Plan,
            "deepseek-fast",
            "deepseek-flash",
            &Usage { output_tokens: 2_000_000, ..Usage::default() },
        );
        b.record(UsageRole::Plan, "deepseek", "deepseek-v4-pro", &costing(3.0));
        let spend = b.spend();
        assert_eq!(spend.len(), 1, "one budget for the account");
        assert_eq!((spend[0].provider.as_str(), spend[0].state), ("deepseek", SpendState::Capped));
        assert!((spend[0].dollars - 5.0).abs() < 1e-9, "{}", spend[0].dollars);
        assert_eq!(b.state("deepseek-fast"), SpendState::Capped);
    }

    #[test]
    fn the_day_never_rolls_back() {
        let clock = ManualClock::new(NOON);
        let b = Budget::new(&config(""), &Env::default(), Arc::clone(&clock) as Arc<dyn Clock>);
        clock.advance(Duration::from_secs(12 * 3600));
        b.record(UsageRole::Plan, "deepseek", "m", &costing(3.0));
        // The clock steps back an hour, into yesterday.
        clock.set(NOON + 11 * 3_600_000);
        b.record(UsageRole::Plan, "deepseek", "m", &costing(0.5));
        let s = &b.spend()[0];
        assert_eq!(s.day, "2026-12-19");
        assert!((s.dollars - 3.5).abs() < 1e-9, "{}", s.dollars);
    }

    #[tokio::test]
    async fn a_restart_keeps_the_days_spend() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("andaime.db");
        let clock = ManualClock::new(NOON);
        let cfg = config("");
        {
            let store = Store::open(&path).await.unwrap();
            let b =
                Budget::load(&cfg, &Env::default(), store.clone(), Arc::clone(&clock) as Arc<dyn Clock>).await.unwrap();
            b.record(UsageRole::Plan, "deepseek", "deepseek-v4-pro", &costing(1.5));
            b.record(
                UsageRole::Watchdog,
                "deepseek",
                "deepseek-flash",
                &Usage { input_tokens: 1_000_000, cache_read_tokens: 1_000_000, ..Usage::default() },
            );
            b.record(UsageRole::Overseer, "deepseek", "deepseek-v4-pro", &costing(1.5));
            b.record(UsageRole::Worker, "bulk", "qwen", &costing(1.0));
            b.flush().await;
            let events = store.recent_events(10).await.unwrap();
            assert!(events.iter().any(|e| e.kind == "budget" && e.subject == "deepseek"), "{events:?}");
            store.close().await;
        }
        let store = Store::open(&path).await.unwrap();
        let b = Budget::load(&cfg, &Env::default(), store.clone(), Arc::clone(&clock) as Arc<dyn Clock>).await.unwrap();
        let s = &b.spend()[0];
        assert!((s.dollars - 3.1).abs() < 1e-9, "{}", s.dollars);
        assert_eq!(s.state, SpendState::Warn);
        let rows = store.usage_on("2026-12-18").await.unwrap();
        let flash = rows.iter().find(|r| r.model == "deepseek-flash").unwrap();
        assert_eq!((flash.requests, flash.input, flash.cached), (1, 1_000_000, 1_000_000));
        assert!(rows.iter().any(|r| r.provider == "bulk"), "every provider's usage is stored");
        let roles: Vec<(String, String, u64)> = store
            .usage_by_role_on("2026-12-18")
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.model, r.role, r.requests))
            .collect();
        let row = |model: &str, role: &str, n| (model.to_owned(), role.to_owned(), n);
        assert_eq!(
            roles,
            [
                row("qwen", "worker", 1),
                row("deepseek-flash", "watchdog", 1),
                row("deepseek-v4-pro", "overseer", 1),
                row("deepseek-v4-pro", "plan", 1),
            ],
            "each request is stored under its role too"
        );
        // The next day reads nothing back.
        clock.advance(Duration::from_secs(86_400));
        let b = Budget::load(&cfg, &Env::default(), store, clock).await.unwrap();
        assert!(b.spend()[0].dollars.abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn each_request_is_stored_for_the_project_that_made_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let clock = ManualClock::new(NOON);
        let (cfg, env) = (config(""), Env::default());
        let b = Budget::load(&cfg, &env, store.clone(), Arc::clone(&clock) as Arc<dyn Clock>).await.unwrap();
        let of = |project: &str, provider: &str| {
            let usage = Usage { input_tokens: 100, output_tokens: 10, reasoning_tokens: 4, cache_read_tokens: 60 };
            with_share(Share::new(project, 1.0), || b.record(UsageRole::Worker, provider, "m", &usage));
        };
        for (project, provider) in [("shop", "deepseek"), ("blog", "bulk"), ("shop", "deepseek"), ("shop", "bulk")] {
            of(project, provider);
        }
        // What no project asked for counts for the account alone.
        b.record(UsageRole::Worker, "deepseek", "m", &Usage::default());
        clock.advance(Duration::from_secs(86_400));
        of("blog", "bulk");
        b.flush().await;
        let on = async |day: &str| {
            let rows = store.usage_by_project_on(day).await.unwrap().into_iter();
            rows.map(|r| (r.project, r.provider, r.requests, r.input)).collect::<Vec<_>>()
        };
        let row = |project: &str, provider: &str, n: u64| (project.to_owned(), provider.to_owned(), n, 100 * n);
        assert_eq!(
            on("2026-12-18").await,
            [row("blog", "bulk", 1), row("shop", "bulk", 1), row("shop", "deepseek", 2)]
        );
        assert_eq!(on("2026-12-19").await, [row("blog", "bulk", 1)], "the next day begins with nothing");
    }

    async fn balance_server(status: axum::http::StatusCode) -> (String, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let router = Router::new().route(
            "/user/balance",
            get(move |headers: axum::http::HeaderMap| {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let authorized =
                        headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer sk-t1-test");
                    let status = if authorized { status } else { axum::http::StatusCode::UNAUTHORIZED };
                    (status, r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"7.25"}]}"#)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (format!("http://{addr}"), hits)
    }

    fn balance_config(base: &str) -> (Config, Env) {
        let cfg = Config::parse(
            r#"
            [providers.deepseek]
            base_url_env = "T1_TEST_DEEPSEEK_URL"
            api_key_env = "T1_TEST_DEEPSEEK_KEY"
            model = "m"
            [providers.deepseek.prices]
            input_cache_hit = 0.1
            input_cache_miss = 1.0
            output = 2.0
            [budget.deepseek]
            target_dollars_per_day = 2.0
            cap_dollars_per_day = 5.0
            balance_url = "/user/balance"
            "#,
        )
        .unwrap();
        let env = Env::new(HashMap::from([
            ("T1_TEST_DEEPSEEK_URL".to_owned(), base.to_owned()),
            ("T1_TEST_DEEPSEEK_KEY".to_owned(), "sk-t1-test".to_owned()),
        ]));
        (cfg, env)
    }

    #[tokio::test]
    async fn the_balance_is_read_once_a_day() {
        let (base, hits) = balance_server(axum::http::StatusCode::OK).await;
        let (cfg, env) = balance_config(&base);
        let clock = ManualClock::new(NOON);
        let b = Budget::new(&cfg, &env, Arc::clone(&clock) as Arc<dyn Clock>);
        assert_eq!(b.balance_checked_at("deepseek"), None);
        b.check_balances().await;
        assert_eq!(b.spend()[0].balance, Some(7.25));
        assert_eq!(b.balance_checked_at("deepseek"), Some(NOON), "when the balance came back");
        assert_eq!(b.balance_checked_at("bulk"), None, "no such budget");
        b.check_balances().await;
        assert_eq!(hits.load(Ordering::SeqCst), 1, "at most once a day");
        clock.advance(Duration::from_secs(86_400));
        b.check_balances().await;
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    /// A balance endpoint answering whatever `usd` holds.
    async fn moving_balance(usd: Arc<Mutex<f64>>) -> String {
        let router = Router::new().route(
            "/user/balance",
            get(move || {
                let usd = *usd.lock().unwrap();
                async move {
                    format!(
                        r#"{{"is_available":true,"balance_infos":[{{"currency":"USD","total_balance":"{usd:.2}"}}]}}"#
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn a_balance_below_its_floor_is_announced_once_per_fall_and_is_never_spend() {
        let usd = Arc::new(Mutex::new(9.8));
        let (cfg, env) = balance_config(&moving_balance(Arc::clone(&usd)).await);
        assert_eq!(cfg.budget["deepseek"].balance_floor, 15.0, "$15 unless set");
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let clock = ManualClock::new(NOON);
        let b = Budget::load(&cfg, &env, store.clone(), Arc::clone(&clock) as Arc<dyn Clock>).await.unwrap();
        let alarms = || async {
            b.flush().await;
            store.recent_events(20).await.unwrap().into_iter().filter(|e| e.kind == BALANCE_EVENT).collect::<Vec<_>>()
        };
        let day = |balance: f64| {
            *usd.lock().unwrap() = balance;
            clock.advance(Duration::from_secs(86_400));
        };

        b.check_balances().await;
        let s = &b.spend()[0];
        assert_eq!((s.balance, s.balance_floor, s.balance_shared), (Some(9.8), Some(15.0), true));
        assert!(s.balance_below_floor());
        let first = alarms().await;
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].level, first[0].link.as_str()), (Level::Warn, "providers"));
        assert_eq!(first[0].title, "the deepseek account's balance is below $15");
        assert!(first[0].detail.contains("$9.80") && first[0].detail.contains("shared"), "{}", first[0].detail);
        // Still below the next day: announced already.
        day(4.0);
        b.check_balances().await;
        assert_eq!(alarms().await.len(), 1);
        // Back above, then below again: a new fall, a new warning.
        day(40.0);
        b.check_balances().await;
        assert!(!b.spend()[0].balance_below_floor());
        day(3.0);
        b.check_balances().await;
        assert_eq!(alarms().await.len(), 2);
        // The balance moved by $37 and fell by $37; Andaime spent nothing.
        assert_eq!(b.spend()[0].dollars, 0.0, "no spend is ever inferred from the balance");
        assert_eq!(b.spend()[0].state, SpendState::Normal);

        // A floor of 0 turns the alarm off.
        let mut off = cfg.clone();
        off.budget.get_mut("deepseek").unwrap().balance_floor = 0.0;
        let b = Budget::new(&off, &env, ManualClock::new(NOON));
        b.check_balances().await;
        let s = &b.spend()[0];
        assert_eq!((s.balance, s.balance_floor), (Some(3.0), None));
        assert!(!s.balance_below_floor());
        let json = serde_json::to_value(s).unwrap();
        assert!(json.get("balance_floor").is_none() && json["balance_shared"] == true, "{json}");
    }

    #[test]
    fn floors_are_shown_in_whole_dollars_when_they_are() {
        assert_eq!(low_balance_title("deepseek", 15.0), "the deepseek account's balance is below $15");
        assert_eq!(whole_dollars(12.5), "12.50");
    }

    #[tokio::test]
    async fn a_failed_balance_check_is_not_fatal() {
        let (base, hits) = balance_server(axum::http::StatusCode::INTERNAL_SERVER_ERROR).await;
        let (cfg, env) = balance_config(&base);
        let b = Budget::new(&cfg, &env, ManualClock::new(NOON));
        b.check_balances().await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!((b.spend()[0].balance, b.balance_checked_at("deepseek")), (None, None));
        b.check_balances().await;
        assert_eq!(hits.load(Ordering::SeqCst), 1, "a failed check waits for the next day");
        // A budget whose key is unset gets no balance check at all.
        let (cfg, _) = balance_config(&base);
        let no_key = Env::new(HashMap::from([("T1_TEST_DEEPSEEK_URL".to_owned(), base.clone())]));
        let b = Budget::new(&cfg, &no_key, ManualClock::new(NOON));
        b.check_balances().await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(!format!("{b:?}").contains("sk-t1-test"));
    }
}
