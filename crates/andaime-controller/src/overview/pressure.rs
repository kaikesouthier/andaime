//! How hard the providers are used: who waits for them, and what they refuse.

use super::thresholds::PROVIDER_WINDOW_SECS;
use andaime_agent::SchedulerSnapshot;
use andaime_provider::{Limiter, LimiterSnapshot};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// Provider queue pressure, from limiter and scheduler snapshots and limiter telemetry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderPressure {
    pub waiting: u32,
    pub streams: u32,
    pub in_use: u32,
    pub longest_wait_ms: u64,
    pub turns_per_min: Option<u64>,
    /// Longest pause left on any limiter after a 429, in milliseconds.
    pub paused_ms: u64,
    /// Rate-limit events (429/529 of every kind) in the telemetry window.
    pub rate_limited_window: u64,
    /// Concurrency-limit 429s in the window.
    pub concurrency_limited_window: u64,
    /// Out-of-quota 429s in the window.
    pub quota_limited_window: u64,
    /// 529 overloads in the window.
    pub overloaded_window: u64,
    /// Accounts whose effective concurrency is below their configured cap:
    /// `account (effective/configured)`.
    pub reduced_concurrency: Vec<String>,
    /// Accounts that are paused, rate-cut or recently limited.
    pub limited_accounts: Vec<String>,
    /// Time since the last rate-limit event in the telemetry window.
    pub last_limit_ms_ago: Option<u64>,
    /// The agents that wait in line for an answer, and for how long, in milliseconds.
    pub in_line: BTreeMap<String, u64>,
}

impl ProviderPressure {
    /// Adds another layer of provider pressure (limiter queue and scheduler pools).
    pub fn merge(&mut self, other: &Self) {
        self.waiting = self.waiting.saturating_add(other.waiting);
        self.streams = self.streams.max(other.streams);
        self.in_use = self.in_use.max(other.in_use);
        self.longest_wait_ms = self.longest_wait_ms.max(other.longest_wait_ms);
        self.paused_ms = self.paused_ms.max(other.paused_ms);
        self.rate_limited_window = self.rate_limited_window.saturating_add(other.rate_limited_window);
        self.concurrency_limited_window =
            self.concurrency_limited_window.saturating_add(other.concurrency_limited_window);
        self.quota_limited_window = self.quota_limited_window.saturating_add(other.quota_limited_window);
        self.overloaded_window = self.overloaded_window.saturating_add(other.overloaded_window);
        for account in &other.reduced_concurrency {
            if !self.reduced_concurrency.contains(account) {
                self.reduced_concurrency.push(account.clone());
            }
        }
        for account in &other.limited_accounts {
            if !self.limited_accounts.contains(account) {
                self.limited_accounts.push(account.clone());
            }
        }
        self.in_line.extend(other.in_line.iter().map(|(agent, ms)| (agent.clone(), *ms)));
        if let Some(ago) = other.last_limit_ms_ago {
            self.last_limit_ms_ago = Some(self.last_limit_ms_ago.map_or(ago, |mine| mine.min(ago)));
        }
        if self.turns_per_min.is_none() {
            self.turns_per_min = other.turns_per_min;
        }
    }

    /// Applies adaptive-concurrency and rate-limit telemetry to the pressure snapshot.
    pub fn apply_telemetry(&mut self, telemetry: &[andaime_provider::LimitTelemetry]) {
        for t in telemetry {
            self.rate_limited_window = self.rate_limited_window.saturating_add(t.rate_limited_15m);
            self.concurrency_limited_window = self.concurrency_limited_window.saturating_add(t.concurrency_limited_15m);
            self.quota_limited_window = self.quota_limited_window.saturating_add(t.quota_limited_15m);
            self.overloaded_window = self.overloaded_window.saturating_add(t.overloaded_15m);
            if t.effective_concurrency < t.max_concurrency {
                let label = format!("{} ({}/{})", t.account, t.effective_concurrency, t.max_concurrency);
                if !self.reduced_concurrency.contains(&label) {
                    self.reduced_concurrency.push(label);
                }
            }
            if t.rate_limited_15m > 0 && !self.limited_accounts.contains(&t.account) {
                self.limited_accounts.push(t.account.clone());
            }
            if let Some(ago) = t.last_limit_ago_ms {
                self.last_limit_ms_ago = Some(self.last_limit_ms_ago.map_or(ago, |mine| mine.min(ago)));
            }
        }
    }

    fn from_limiters(limiters: &[LimiterSnapshot], turns_per_min: Option<u64>) -> Self {
        let sum = |f: fn(&LimiterSnapshot) -> u32| limiters.iter().map(f).fold(0u32, u32::saturating_add);
        let mut limited_accounts = Vec::new();
        let mut paused_ms = 0u64;
        for s in limiters {
            paused_ms = paused_ms.max(s.paused_ms);
            let recently_cut =
                s.last_cut.as_ref().is_some_and(|cut| cut.secs_ago <= PROVIDER_WINDOW_SECS && s.rps + 1e-9 < s.max_rps);
            if (s.paused_ms > 0 || recently_cut || s.rps + 1e-9 < s.max_rps) && !limited_accounts.contains(&s.provider)
            {
                limited_accounts.push(s.provider.clone());
            }
        }
        Self {
            waiting: sum(|s| s.queued_bulk.saturating_add(s.queued_control)),
            streams: sum(|s| s.max_concurrency),
            in_use: sum(|s| s.in_use),
            longest_wait_ms: 0,
            turns_per_min,
            paused_ms,
            limited_accounts,
            ..Self::default()
        }
    }
}

/// Provider pressure from the model scheduler pools.
#[must_use]
pub fn pressure_from_schedulers(schedulers: &[SchedulerSnapshot]) -> ProviderPressure {
    let mut p = ProviderPressure::default();
    for s in schedulers {
        p.waiting = p.waiting.saturating_add(u32::try_from(s.waiting.len()).unwrap_or(u32::MAX));
        p.streams = p.streams.saturating_add(s.total);
        p.in_use = p.in_use.saturating_add(s.in_use);
        p.longest_wait_ms = p.longest_wait_ms.max(s.waiting.iter().map(|w| w.waited_ms).max().unwrap_or(0));
    }
    p.in_line = in_line(schedulers, &[]);
    p
}

/// The agents that wait in line for an answer, and for how long, in milliseconds: for a stream of ours, or with one for
/// their turn at the account. An account that gives fewer answers at once than it is set to has nearly all of them in
/// the second line. Seen live: with 116 there, whoever looked at the first one saw nobody wait.
#[must_use]
pub fn in_line(schedulers: &[SchedulerSnapshot], limiters: &[Arc<Limiter>]) -> BTreeMap<String, u64> {
    let ours = schedulers.iter().flat_map(|s| s.waiting.iter().map(|w| (w.agent.clone(), w.waited_ms)));
    let at_accounts = limiters.iter().flat_map(|limiter| limiter.in_line());
    let ms = |waited: Duration| u64::try_from(waited.as_millis()).unwrap_or(u64::MAX);
    ours.chain(at_accounts.map(|(agent, waited)| (agent, ms(waited)))).collect()
}

/// Provider pressure from limiter snapshots and the current turns-per-minute rate.
#[must_use]
pub fn pressure_from_limiters(limiters: &[LimiterSnapshot], turns_per_min: Option<u64>) -> ProviderPressure {
    ProviderPressure::from_limiters(limiters, turns_per_min)
}
