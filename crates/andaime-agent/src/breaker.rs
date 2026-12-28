//! The circuit breaker of one provider: stops sending turns to a provider that keeps failing.
//!
//! It counts the turns of the last `window` and how many failed for reasons that are the
//! provider's (dropped streams, empty replies, content-filter stops, failed requests). Above
//! `threshold` (with at least `min_turns` turns) it opens: new turns wait, except one probe turn
//! every `probe_every`. The first good probe closes it again. `min_turns` failures with no good turn
//! between them open it as well, however many good ones the window still holds: a server that has
//! just gone would otherwise be asked for as long as its last good minutes count.

use crate::reach::Reach;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// When the breaker opens.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BreakerConfig {
    pub window_secs: u32,
    /// The share of bad turns that opens it, 0 to 1.
    pub threshold: f64,
    /// Fewer turns than this in the window never open it.
    pub min_turns: u32,
    pub probe_every_secs: u32,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self { window_secs: 120, threshold: 0.2, min_turns: 10, probe_every_secs: 30 }
    }
}

/// What a turn may do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    /// Go ahead.
    Pass,
    /// Go ahead as the probe: its result decides whether the breaker closes.
    Probe,
    /// Wait this long, then ask again.
    Wait(Duration),
}

/// How a finished attempt counts for provider health.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BreakerOutcome {
    /// The provider answered: closes an open breaker and counts as a good turn.
    Success,
    /// A provider fault (5xx, transport, dropped or empty stream): counts as a bad turn and opens
    /// the breaker above the threshold.
    Fault,
    /// Not evidence about provider health (a rate limit, model limit, refused request, spent
    /// budget): leaves the state as it is and never closes an open breaker.
    Neutral,
}

/// The breaker of one provider.
#[derive(Debug)]
pub struct Breaker {
    provider: String,
    cfg: BreakerConfig,
    state: Mutex<State>,
    reach: Reach,
}

#[derive(Debug, Default)]
struct State {
    /// The window's turns: when, and whether the provider failed it.
    turns: VecDeque<(Instant, bool)>,
    /// How many of them the provider failed since its last good one.
    failed_since: u32,
    open_since: Option<Instant>,
    /// When the last probe went out, while open.
    last_probe: Option<Instant>,
    /// A route-scoped cooldown (a model over its usage limit, or an out-of-quota rate limit):
    /// no turn starts on this route until it passes, shared across sessions.
    cooldown_until: Option<Instant>,
}

/// The breaker's state, for the panel.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BreakerSnapshot {
    pub provider: String,
    pub open: bool,
    pub turns: u32,
    pub bad: u32,
}

impl Breaker {
    #[must_use]
    pub fn new(provider: impl Into<String>, cfg: BreakerConfig) -> Self {
        Self { provider: provider.into(), cfg, state: Mutex::new(State::default()), reach: Reach::default() }
    }

    /// How much of a prompt this route gives its model, shared like the cooldown by every session
    /// that uses it.
    #[must_use]
    pub fn reach(&self) -> &Reach {
        &self.reach
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn window(&self) -> Duration {
        Duration::from_secs(u64::from(self.cfg.window_secs))
    }

    fn probe_every(&self) -> Duration {
        Duration::from_secs(u64::from(self.cfg.probe_every_secs.max(1)))
    }

    /// Whether a turn may start now.
    pub fn check(&self) -> Admit {
        let now = Instant::now();
        let mut st = self.state();
        if let Some(until) = st.cooldown_until {
            if until > now {
                return Admit::Wait(until.saturating_duration_since(now));
            }
            st.cooldown_until = None;
        }
        if st.open_since.is_none() {
            return Admit::Pass;
        }
        match st.last_probe {
            Some(at) if now.saturating_duration_since(at) < self.probe_every() => {
                Admit::Wait(self.probe_every().saturating_sub(now.saturating_duration_since(at)))
            }
            _ => {
                st.last_probe = Some(now);
                Admit::Probe
            }
        }
    }

    /// Waits until a turn may start. Returns whether it is the probe, or `None` if `cancel`
    /// fired first.
    pub async fn admit(&self, cancel: &CancellationToken) -> Option<Admit> {
        loop {
            match self.check() {
                Admit::Wait(d) => {
                    tokio::select! {
                        () = tokio::time::sleep(d) => {}
                        () = cancel.cancelled() => return None,
                    }
                }
                other => return Some(other),
            }
        }
    }

    /// Records a finished turn: `provider_fault` when it failed for a reason that is the
    /// provider's. Returns whether this record opened the breaker. Kept for callers that only
    /// have the boolean; [`record_outcome`](Self::record_outcome) also expresses neutral turns.
    pub fn record(&self, provider_fault: bool) -> bool {
        let outcome = if provider_fault { BreakerOutcome::Fault } else { BreakerOutcome::Success };
        self.record_outcome(outcome)
    }

    /// Records a finished attempt. Only a [`BreakerOutcome::Success`] closes an open breaker;
    /// a neutral outcome leaves an open breaker open and does not count as a turn.
    pub fn record_outcome(&self, outcome: BreakerOutcome) -> bool {
        let now = Instant::now();
        let window = self.window();
        let mut st = self.state();
        match outcome {
            BreakerOutcome::Neutral => {
                if st.open_since.is_some() {
                    // Not a health signal: do not close it, and do not make the next
                    // non-fault attempt wait out a probe period for a probe that proved nothing.
                    st.last_probe = None;
                }
                false
            }
            BreakerOutcome::Success => {
                st.cooldown_until = None;
                st.failed_since = 0;
                if st.open_since.is_some() {
                    // A good turn while open is the probe coming back: close.
                    st.open_since = None;
                    st.last_probe = None;
                    st.turns.clear();
                    tracing::info!(provider = %self.provider, "the circuit breaker closed");
                    return false;
                }
                st.turns.push_back((now, false));
                Self::prune(&mut st, now, window);
                false
            }
            BreakerOutcome::Fault => {
                if st.open_since.is_some() {
                    return false;
                }
                st.turns.push_back((now, true));
                Self::prune(&mut st, now, window);
                st.failed_since =
                    st.failed_since.saturating_add(1).min(u32::try_from(st.turns.len()).unwrap_or(u32::MAX));
                let total = st.turns.len();
                let bad = st.turns.iter().filter(|(_, b)| *b).count();
                let min = usize::try_from(self.cfg.min_turns).unwrap_or(usize::MAX);
                #[expect(clippy::cast_precision_loss, reason = "turn counts in a window are small")]
                let share = if total == 0 { 0.0 } else { bad as f64 / total as f64 };
                let gone = st.failed_since >= self.cfg.min_turns.max(1);
                if total >= min && (share > self.cfg.threshold || gone) {
                    st.open_since = Some(now);
                    st.last_probe = Some(now);
                    tracing::warn!(provider = %self.provider, bad, total, "the circuit breaker opened");
                    return true;
                }
                false
            }
        }
    }

    fn prune(st: &mut State, now: Instant, window: Duration) {
        while st.turns.front().is_some_and(|(at, _)| now.saturating_duration_since(*at) > window) {
            st.turns.pop_front();
        }
    }

    /// Holds this route back for `wait` (capped by the caller): a model-limited or out-of-quota
    /// route is not selected until the wait has passed, for every session sharing the breaker.
    pub fn cool_down(&self, wait: Duration) {
        if wait.is_zero() {
            return;
        }
        let now = Instant::now();
        let mut st = self.state();
        let until = now + wait;
        st.cooldown_until = Some(st.cooldown_until.map_or(until, |old| old.max(until)));
    }

    /// Time left in the route's cooldown, if any.
    #[must_use]
    pub fn cooldown_remaining(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut st = self.state();
        let until = st.cooldown_until?;
        if until > now {
            Some(until.saturating_duration_since(now))
        } else {
            st.cooldown_until = None;
            None
        }
    }

    /// How long this route is blocked for: the longest of its cooldown and an open breaker's
    /// wait until the next probe. Zero when a turn may start or probe now.
    #[must_use]
    pub fn blocked_for(&self) -> Duration {
        let now = Instant::now();
        let st = self.state();
        let cooldown = st.cooldown_until.map_or(Duration::ZERO, |until| until.saturating_duration_since(now));
        let breaker = if st.open_since.is_some() {
            match st.last_probe {
                Some(at) => self.probe_every().saturating_sub(now.saturating_duration_since(at)),
                None => Duration::ZERO,
            }
        } else {
            Duration::ZERO
        };
        cooldown.max(breaker)
    }

    /// Whether it is open: only a probe may go out until one comes back well.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.state().open_since.is_some()
    }

    /// Releases a probe slot taken by [`check`](Self::check) when the attempt is abandoned before
    /// it produces an outcome, so the next turn can probe without waiting a full period.
    pub fn abandon_probe(&self) {
        let mut st = self.state();
        if st.open_since.is_some() {
            st.last_probe = None;
        }
    }

    /// The breaker now, with stale turns pruned from the window.
    #[must_use]
    pub fn snapshot(&self) -> BreakerSnapshot {
        let now = Instant::now();
        let mut st = self.state();
        Self::prune(&mut st, now, self.window());
        BreakerSnapshot {
            provider: self.provider.clone(),
            open: st.open_since.is_some(),
            turns: u32::try_from(st.turns.len()).unwrap_or(u32::MAX),
            bad: u32::try_from(st.turns.iter().filter(|(_, b)| *b).count()).unwrap_or(u32::MAX),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn breaker() -> Breaker {
        Breaker::new("bulk", BreakerConfig::default())
    }

    #[tokio::test(start_paused = true)]
    async fn it_stays_closed_below_the_threshold_or_the_minimum() {
        let b = breaker();
        for _ in 0..9 {
            assert!(!b.record(true), "nine bad turns are below the minimum of ten");
        }
        let b = breaker();
        for i in 0..50 {
            b.record(i % 10 == 0); // 10 % bad
        }
        assert!(!b.snapshot().open);
        assert_eq!(b.check(), Admit::Pass);
    }

    #[tokio::test(start_paused = true)]
    async fn it_opens_above_the_threshold_and_lets_one_probe_through_every_period() {
        let b = breaker();
        for i in 0..10 {
            b.record(i < 2); // 20 %: not above
        }
        assert!(!b.snapshot().open);
        assert!(b.record(true), "3 of 11 is above 20 %");
        assert!(matches!(b.check(), Admit::Wait(d) if d == Duration::from_secs(30)));
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(b.check(), Admit::Probe);
        assert!(matches!(b.check(), Admit::Wait(_)), "one probe per period");
        b.record(true);
        assert!(b.snapshot().open, "a failed probe keeps it open");
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(b.check(), Admit::Probe);
        b.record(false);
        assert!(!b.snapshot().open, "a good probe closes it");
        assert_eq!(b.check(), Admit::Pass);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_went_away_is_out_after_ten_failures_whatever_it_did_before() {
        let b = breaker();
        for _ in 0..200 {
            b.record(false);
        }
        for _ in 0..9 {
            assert!(!b.record(true));
        }
        b.record(false);
        for _ in 0..9 {
            assert!(!b.record(true), "18 of 219, and a good one between them");
        }
        assert!(b.record(true) && b.is_open(), "ten in a row");
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(b.check(), Admit::Probe);
        b.record(false);
        assert!(!b.is_open());
        for _ in 0..9 {
            assert!(!b.record(false));
        }
        assert!(!b.record(true), "it begins anew");
    }

    #[tokio::test(start_paused = true)]
    async fn old_turns_leave_the_window() {
        let b = breaker();
        for _ in 0..9 {
            b.record(true);
        }
        tokio::time::advance(Duration::from_secs(121)).await;
        for _ in 0..9 {
            assert!(!b.record(false));
        }
        assert_eq!(b.snapshot().bad, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn admit_waits_for_the_probe_and_stops_on_cancel() {
        let b = breaker();
        for _ in 0..10 {
            b.record(true);
        }
        assert!(b.snapshot().open);
        let cancel = CancellationToken::new();
        let started = Instant::now();
        assert_eq!(b.admit(&cancel).await, Some(Admit::Probe));
        assert_eq!(started.elapsed(), Duration::from_secs(30));
        cancel.cancel();
        assert_eq!(b.admit(&cancel).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn neutral_outcomes_never_count_or_close_an_open_breaker() {
        let b = breaker();
        for _ in 0..10 {
            b.record_outcome(BreakerOutcome::Neutral);
        }
        assert!(!b.snapshot().open);
        assert_eq!((b.snapshot().turns, b.snapshot().bad), (0, 0), "neutral turns are not health turns");
        for _ in 0..10 {
            b.record_outcome(BreakerOutcome::Fault);
        }
        assert!(b.snapshot().open);
        assert_eq!(b.snapshot().bad, 10);
        let opened = b.blocked_for();
        assert!(opened > Duration::ZERO, "an open breaker blocks until its probe");
        // A neutral outcome leaves it open and does not make it wait a fresh probe period.
        assert!(!b.record_outcome(BreakerOutcome::Neutral));
        assert!(b.snapshot().open);
        assert_eq!(b.blocked_for(), Duration::ZERO, "the next non-fault attempt can probe at once");
        assert_eq!(b.check(), Admit::Probe);
        b.record_outcome(BreakerOutcome::Neutral);
        assert!(b.snapshot().open, "a neutral probe does not close it");
        assert_eq!(b.check(), Admit::Probe);
        b.record_outcome(BreakerOutcome::Success);
        assert!(!b.snapshot().open, "only a good answer closes it");
        assert_eq!(b.check(), Admit::Pass);
    }

    #[tokio::test(start_paused = true)]
    async fn snapshot_prunes_stale_turns_and_cooldown_blocks_then_expires() {
        let b = breaker();
        for _ in 0..9 {
            b.record_outcome(BreakerOutcome::Fault);
        }
        assert_eq!((b.snapshot().turns, b.snapshot().bad), (9, 9));
        tokio::time::advance(Duration::from_secs(121)).await;
        assert_eq!((b.snapshot().turns, b.snapshot().bad), (0, 0), "stale turns are pruned on snapshot");
        assert!(!b.snapshot().open);
        b.cool_down(Duration::from_secs(20));
        assert!(matches!(b.check(), Admit::Wait(d) if d == Duration::from_secs(20)));
        assert_eq!(b.blocked_for(), Duration::from_secs(20));
        tokio::time::advance(Duration::from_secs(20)).await;
        assert_eq!(b.check(), Admit::Pass);
        assert_eq!(b.cooldown_remaining(), None);
        // A good answer clears a cooldown early.
        b.cool_down(Duration::from_secs(20));
        b.record_outcome(BreakerOutcome::Success);
        assert_eq!(b.cooldown_remaining(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn an_abandoned_probe_does_not_block_the_next_probe_for_a_full_period() {
        let b = breaker();
        for _ in 0..10 {
            b.record_outcome(BreakerOutcome::Fault);
        }
        assert!(matches!(b.check(), Admit::Wait(_)));
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(b.check(), Admit::Probe);
        assert!(matches!(b.check(), Admit::Wait(_)));
        b.abandon_probe();
        assert_eq!(b.check(), Admit::Probe);
    }
}
