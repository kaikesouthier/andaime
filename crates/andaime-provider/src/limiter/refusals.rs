//! What an answer of the provider does to the rate: a refusal slows it down, a success lets it climb.

use super::seen::LimitKind;
use super::{Limiter, MAX_PAUSE, jitter};
use std::time::Duration;
use tokio::time::Instant;

/// Two 429s closer than this are one event: one rate cut, one step of backoff.
pub(super) const CUT_SPACING: Duration = Duration::from_secs(1);

/// How long a concurrency-limit 429 settles the account before another start: strict providers
/// release the previous request slightly after they report it finished.
pub(crate) const CONCURRENCY_SETTLE: Duration = Duration::from_millis(100);
/// How long the account must stay quiet before a reduced concurrency cap steps up again.
const CONCURRENCY_RECOVER_QUIET: Duration = Duration::from_secs(30);
/// The same below the cap the provider stated: a place there is taken only for the moment, by
/// somebody else on the account or by a request that ended here and not yet there.
const CONCURRENCY_RETURN_QUIET: Duration = Duration::from_secs(5);
/// Accepted starts needed before a reduced concurrency cap steps up again.
const CONCURRENCY_RECOVER_SUCCESSES: u32 = 3;

impl Limiter {
    /// The account was refused a start: 429 (or 529, overloaded). Nobody starts until
    /// `retry_after` (capped at 120 seconds) plus up to 250 ms of jitter has passed, or without
    /// one, until `default_pause_secs` has; then one start goes at once and the rest follow at
    /// the reduced rate. Not for a model-scoped limit: that is not the account's rate.
    pub fn on_rate_limited(&self, retry_after: Option<Duration>) {
        self.pause_and_cut(retry_after, LimitKind::Rate);
    }

    /// A 529 (overloaded) response: paused and cut like a 429, and counted as an overload in
    /// telemetry.
    fn on_overloaded(&self, retry_after: Option<Duration>) {
        self.pause_and_cut(retry_after, LimitKind::Overloaded);
    }

    fn pause_and_cut(&self, retry_after: Option<Duration>, kind: LimitKind) {
        let now = Instant::now();
        {
            let mut st = self.lock();
            st.refill(&self.limits, now);
            st.rate_limited += 1;
            st.last_429 = Some(now);
            st.record_limit(now, kind);
            let fresh = st.last_cut.is_none_or(|cut| now.saturating_duration_since(cut.at) >= CUT_SPACING);
            if fresh {
                st.cut(&self.limits, now);
                st.streak = st.streak.saturating_add(1);
            }
            let cap = Duration::from_secs_f64(self.limits.max_pause_secs).min(MAX_PAUSE);
            let fallback = Duration::from_secs_f64(self.limits.default_pause_secs);
            let wait = retry_after.unwrap_or(fallback).min(cap);
            let until = now + wait + jitter();
            st.paused_until = Some(st.paused_until.map_or(until, |p| p.max(until)));
            // Retry-After says when to try again: the first start after the pause goes at once.
            st.tokens = 1.0;
            tracing::debug!(account = %self.account, rps = st.rps, wait_ms = wait.as_millis(), "start refused (429): pausing");
        }
        self.notify.notify_waiters();
    }

    /// The account refused a request because too many were in flight (a concurrency limit, not
    /// the start rate). Settle briefly so a strict provider finishes releasing the previous
    /// request, lower the account's effective concurrency to the stated cap (or by one when no
    /// number is given), and leave the start rate alone.
    pub fn on_concurrency_limited(&self) {
        self.on_concurrency_limited_with_limit(None);
    }

    /// As [`on_concurrency_limited`](Self::on_concurrency_limited), with the cap the provider's
    /// message named, when it named one ("1 request at a time"). The effective cap becomes
    /// `max(1, min(stated, in_use_after_release, cap - 1))`; without a stated cap it drops by one,
    /// never below one. At or below the stated cap the refusals of one second count once: they are
    /// those of requests that were on their way together.
    pub fn on_concurrency_limited_with_limit(&self, limit: Option<u32>) {
        let now = Instant::now();
        {
            let mut st = self.lock();
            st.refill(&self.limits, now);
            st.rate_limited += 1;
            st.last_429 = Some(now);
            st.record_limit(now, LimitKind::Concurrency);
            let configured = self.limits.max_concurrency.max(1);
            let current = st.effective_concurrency.clamp(1, configured);
            let in_use_after = st.in_use;
            st.stated_concurrency = limit;
            let together = st.last_concurrency_reduce.is_some_and(|t| now.saturating_duration_since(t) < CUT_SPACING);
            let target = match limit {
                Some(stated) if together && current <= stated => current,
                Some(stated) => {
                    let stated = stated.clamp(1, configured);
                    stated.min(in_use_after.max(1)).min(current.saturating_sub(1).max(1)).max(1)
                }
                None => current.saturating_sub(1).max(1),
            };
            if target < current {
                st.effective_concurrency = target;
                st.last_concurrency_reduce = Some(now);
                st.concurrency_successes = 0;
                if limit.is_some_and(|stated| current <= stated) {
                    // One place or two below the stated cap, for some seconds: that comes and goes.
                    tracing::debug!(account = %self.account, effective = target, "a place is taken by someone else");
                } else {
                    tracing::warn!(
                        account = %self.account,
                        configured,
                        effective = target,
                        stated = limit,
                        "a concurrency limit lowered the account's effective concurrency"
                    );
                }
            }
            let until = now + CONCURRENCY_SETTLE + jitter();
            st.paused_until = Some(st.paused_until.map_or(until, |p| p.max(until)));
        }
        self.notify.notify_waiters();
    }

    /// The account is out of quota for longer than the limiter ever waits (a `Retry-After` above
    /// [`MAX_PAUSE`]). Count it, but do not pause or cut the shared account limiter: the caller
    /// returns the error at once and the route takes the cooldown. Other keys of the account
    /// may still serve.
    pub fn on_quota_limited(&self) {
        let now = Instant::now();
        {
            let mut st = self.lock();
            st.rate_limited += 1;
            st.last_429 = Some(now);
            st.record_limit(now, LimitKind::Quota);
            tracing::debug!(account = %self.account, "start refused (quota 429): reported without pausing the account");
        }
        self.notify.notify_waiters();
    }

    /// Feeds a rate-limit error to the limiter, choosing the right response: a concurrency
    /// limit settles briefly and lowers the effective concurrency; an out-of-quota `Retry-After`
    /// longer than the limiter's cap is only counted; any other 429/529 pauses the account and
    /// cuts the rate.
    pub fn on_rate_limit_error(&self, error: &crate::ProviderError) {
        if !error.is_rate_limited() {
            return;
        }
        if error.is_concurrency_limited() {
            self.on_concurrency_limited_with_limit(error.concurrency_limit());
        } else if error.status() == Some(529) {
            self.on_overloaded(error.retry_after());
        } else if error.retry_after().is_some_and(|wait| wait > MAX_PAUSE) {
            self.on_quota_limited();
        } else {
            self.on_rate_limited(error.retry_after());
        }
    }

    /// A start was accepted. Ends a run of 429s, raises the rate by one step once none has come
    /// for `recover_after_secs` (at most once per `increase_every_secs`, and carefully near the
    /// provider's pace and past `max_rps`), and raises a reduced
    /// concurrency cap by one step after `CONCURRENCY_RECOVER_QUIET` (up to the cap the provider
    /// stated: `CONCURRENCY_RETURN_QUIET`) and enough accepted starts.
    pub fn on_success(&self) {
        let now = Instant::now();
        let mut wake = false;
        {
            let mut st = self.lock();
            st.streak = 0;
            let configured = self.limits.max_concurrency.max(1);
            let effective = st.effective_cap(&self.limits);
            if effective < configured {
                st.concurrency_successes = st.concurrency_successes.saturating_add(1);
                let below = st.stated_concurrency.is_some_and(|stated| effective < stated);
                let spell = if below { CONCURRENCY_RETURN_QUIET } else { CONCURRENCY_RECOVER_QUIET };
                let quiet = st.last_concurrency_reduce.is_none_or(|t| now.saturating_duration_since(t) >= spell);
                if quiet && st.concurrency_successes >= CONCURRENCY_RECOVER_SUCCESSES {
                    st.effective_concurrency = (effective + 1).min(configured);
                    st.last_concurrency_reduce = Some(now);
                    st.concurrency_successes = 0;
                    wake = true;
                    if !below {
                        tracing::info!(
                            account = %self.account,
                            effective = st.effective_concurrency,
                            configured,
                            "the concurrency cap recovered one step"
                        );
                    }
                }
            }
            wake |= st.climb(&self.limits, now);
        }
        // A waiter's computed wait is now too long.
        if wake {
            self.notify.notify_waiters();
        }
    }
}

#[cfg(test)]
#[path = "refusals_tests.rs"]
mod tests;
