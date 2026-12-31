//! What the limiter shows of itself: its rate, who waits for what, and the refusals of late.

use super::state::Queued;
use super::{Lane, Limiter};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::Instant;

/// How far back the rate-limit telemetry counts events.
const LIMIT_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Most recent limit events remembered per limiter.
pub(super) const LIMIT_EVENTS_KEEP: usize = 512;

/// What is holding requests back right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bound {
    /// Every permit the head of the queue may take is in use.
    Concurrency,
    /// The start-token bucket is empty.
    RequestRate,
    /// The token budget cannot cover the head's estimate yet.
    Tokens,
    /// Waiting out a 429.
    Paused,
}

/// The last time a 429 cut the start rate.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RateCut {
    pub from_rps: f64,
    pub to_rps: f64,
    pub secs_ago: f64,
}

/// A point-in-time view for the panel and the scheduler.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LimiterSnapshot {
    /// The account the limiter paces (the name given to [`Limiter::new`]).
    pub provider: String,
    pub in_use: u32,
    /// Of `in_use`, the streams the control lane holds.
    pub in_use_control: u32,
    pub max_concurrency: u32,
    pub reserve_for_control: u32,
    pub queued_control: u32,
    pub queued_bulk: u32,
    /// The current start rate.
    pub rps: f64,
    /// The configured rate, or the current one while it has climbed past that.
    pub max_rps: f64,
    /// Tokens the budget can grant now (0 without a budget).
    pub tpm_available: f64,
    pub max_tpm: u64,
    /// Time left in a pause after a 429.
    pub paused_ms: u64,
    /// Starts granted so far, retries included.
    pub requests: u64,
    /// Account-wide 429s (and 529s) reported so far.
    pub rate_limited: u64,
    /// Tokens the finished requests used (their estimate when no usage was reported).
    pub tokens_used: u64,
    /// What the head of the queue waits for; `None` when nobody waits.
    pub bound: Option<Bound>,
    pub last_cut: Option<RateCut>,
}

/// Adaptive limiter telemetry for health, the digest and the panel: the effective concurrency
/// cap and the rate-limit events of the last 15 minutes by kind. Kept beside
/// [`LimiterSnapshot`] so the snapshot's JSON contract does not change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LimitTelemetry {
    /// The account the limiter paces.
    pub account: String,
    pub max_concurrency: u32,
    /// The concurrency cap in force now: starts at `max_concurrency` and follows concurrency
    /// 429s down to the provider's stated limit, recovering one step after a quiet spell.
    pub effective_concurrency: u32,
    /// Rate-limit events (429s of every kind, including overloads) in the last 15 minutes.
    pub rate_limited_15m: u64,
    /// Concurrency-limit 429s in the last 15 minutes.
    pub concurrency_limited_15m: u64,
    /// Out-of-quota 429s in the last 15 minutes.
    pub quota_limited_15m: u64,
    /// 529 overloaded responses in the last 15 minutes.
    pub overloaded_15m: u64,
    /// Time since the last rate-limit event, when one was seen in the window.
    pub last_limit_ago_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LimitKind {
    Rate,
    Concurrency,
    Quota,
    Overloaded,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Cut {
    pub(super) at: Instant,
    pub(super) from: f64,
    pub(super) to: f64,
}

impl Limiter {
    /// Adaptive-concurrency and rate-limit telemetry for health, the digest and the panel: the
    /// effective cap now and the 429s of the last 15 minutes by kind.
    #[must_use]
    pub fn telemetry(&self) -> LimitTelemetry {
        let now = Instant::now();
        let mut st = self.lock();
        while st.limit_events.front().is_some_and(|(at, _)| now.saturating_duration_since(*at) >= LIMIT_WINDOW) {
            st.limit_events.pop_front();
        }
        let count = |kind: LimitKind| {
            u64::try_from(st.limit_events.iter().filter(|(_, k)| *k == kind).count()).unwrap_or(u64::MAX)
        };
        let rate_limited = u64::try_from(st.limit_events.len()).unwrap_or(u64::MAX);
        let last_limit_ago_ms = st
            .limit_events
            .back()
            .map(|(at, _)| u64::try_from(now.saturating_duration_since(*at).as_millis()).unwrap_or(u64::MAX));
        LimitTelemetry {
            account: self.account.clone(),
            max_concurrency: self.limits.max_concurrency,
            effective_concurrency: st.effective_cap(&self.limits),
            rate_limited_15m: rate_limited,
            concurrency_limited_15m: count(LimitKind::Concurrency),
            quota_limited_15m: count(LimitKind::Quota),
            overloaded_15m: count(LimitKind::Overloaded),
            last_limit_ago_ms,
        }
    }

    /// The agents that wait here for their turn, each with how long it does.
    #[must_use]
    pub fn in_line(&self) -> Vec<(String, Duration)> {
        let now = Instant::now();
        let waits = |queued: &Queued| {
            let caller = queued.caller.as_ref()?;
            Some((caller.agent().to_owned(), now.saturating_duration_since(queued.since)))
        };
        self.lock().queue.values().filter_map(waits).collect()
    }

    /// The limiter's state now.
    #[must_use]
    pub fn snapshot(&self) -> LimiterSnapshot {
        let now = Instant::now();
        let mut st = self.lock();
        st.refill(&self.limits, now);
        let queued_control = st.queue.keys().filter(|(lane, _)| *lane == Lane::Control).count();
        let queued_bulk = st.queue.len().saturating_sub(queued_control);
        let bound = st
            .order(None, now)
            .first()
            .and_then(|key| st.check(&self.limits, key.0, st.queue.get(key)?.est, now).err())
            .map(|(bound, _)| bound);
        LimiterSnapshot {
            provider: self.account.clone(),
            in_use: st.in_use,
            in_use_control: st.in_use_control,
            max_concurrency: self.limits.max_concurrency,
            reserve_for_control: self.limits.reserve_for_control,
            queued_control: u32::try_from(queued_control).unwrap_or(u32::MAX),
            queued_bulk: u32::try_from(queued_bulk).unwrap_or(u32::MAX),
            rps: st.rps,
            max_rps: self.limits.max_rps.max(st.rps),
            tpm_available: if self.limits.max_tpm > 0 { st.tpm.max(0.0) } else { 0.0 },
            max_tpm: self.limits.max_tpm,
            paused_ms: st
                .paused_until
                .map_or(0, |p| u64::try_from(p.saturating_duration_since(now).as_millis()).unwrap_or(u64::MAX)),
            requests: st.requests,
            rate_limited: st.rate_limited,
            tokens_used: st.tokens_used,
            bound,
            last_cut: st.last_cut.map(|cut| RateCut {
                from_rps: cut.from,
                to_rps: cut.to,
                secs_ago: secs_since(now, cut.at),
            }),
        }
    }
}

pub(super) fn secs_since(now: Instant, then: Instant) -> f64 {
    now.saturating_duration_since(then).as_secs_f64()
}
