//! Account-wide pacing of request starts: the gate every model request of the machine goes
//! through.
//!
//! One [`Limiter`] paces one provider *account*: providers that share an account (every key,
//! model and address of it) share one `Arc<Limiter>`, because that is the scope of the limit
//! they hit. A request may start only when all of these allow it:
//!
//! - **Start token.** A bucket refilled at the current start rate (`max_rps` at most) with a
//!   small burst. Every attempt spends one, retries included. This is what normally binds: the
//!   bulk provider limits starts per second per account, and other users of the account share
//!   that, so the rate the limiter may use is a moving target it has to find.
//! - **Concurrency permit.** At most `max_concurrency` streams at once, as an agent budget. The
//!   permit is held for the whole stream. `reserve_for_control` of them can only be taken by
//!   the control lane (overseer, masters, watchdogs).
//! - **Token budget.** With `max_tpm`, a request reserves an estimate of its tokens before it
//!   starts; the permit settles the reservation with the real usage when it ends.
//! - **Pause.** After a 429 nobody starts until min(`Retry-After`, `max_pause_secs`) has passed,
//!   plus up to [`MAX_JITTER`]; then the first start goes at once and the rest follow at the cut
//!   rate. Without a `Retry-After` the pause is `default_pause_secs` (never doubled), capped by
//!   `max_pause_secs`.
//!
//! The rate adapts (AIMD): a 429 multiplies it by `decrease_factor` (gently: the limit is per
//! second, so a hard cut would waste capacity for long), at most once per second (the 429s of
//! requests already in flight count once), never below `min_rps`. Once no 429 has come for
//! `recover_after_secs`, every accepted start may add `increase_step`, at most once per
//! `increase_every_secs`, up to `max_rps`: the rate is back within seconds.
//!
//! The provider's own pace is found by trying (`State::pace`): two 429s within three minutes are
//! no accident but the pace, so the rate climbs back to just below it at once and from there only
//! carefully, instead of running into it every few seconds. With `climb_rps` the rate also goes on
//! past `max_rps`, as carefully, for as long as requests wait and no 429 comes: nobody has to know
//! the provider's limit, or change the settings when it changes.
//!
//! Requests wait in one queue, control lane first, then by how urgent they are and how long they
//! have waited: among equals in arrival order. A request that can start goes; one held back only by
//! its own token estimate does not stall smaller requests behind it. After it has waited as long as
//! that estimate was expected to take, later requests wait behind it until it starts, so a large
//! request cannot be starved by smaller ones.
//!
//! Where several projects wait in a lane, they take turns ([`Turns`]), each with its own line: a
//! project's long line does not hold up the few requests of another. Only those of the first rank go
//! before all of them, in the order they came, and cost their project no turn: they decide on work that
//! is finished, and a place at the gate is held until they do. A turn is worth as much as the project's requests
//! usually take ([`held`]): what they share is the time of the account's places.
//! Whose a request is comes from the [`on_share`](crate::on_share) scope it was made in, and how
//! urgent it is from its [`at_rank`](crate::at_rank) scope.

mod held;
mod limits;
mod refusals;
mod seen;
mod state;

pub use limits::{Limits, LimitsError};
pub use seen::{Bound, LimitTelemetry, LimiterSnapshot, RateCut};

use crate::share::{Share, current_rank, current_share};
use crate::trace::caller;
use held::Held;
use limits::MAX_PAUSE_SECS;
use serde::{Deserialize, Serialize};
use state::{EPSILON, Queued, State, bucket_wait};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// [`MAX_PAUSE_SECS`] as a duration.
pub(crate) const MAX_PAUSE: Duration = Duration::from_secs(MAX_PAUSE_SECS);
/// Most random time added to a pause, so that clients sharing an account do not all come back
/// in the same instant.
pub(crate) const MAX_JITTER: Duration = Duration::from_millis(250);

/// Who is asking. The control lane goes first and may use the reserved permits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    /// The overseer, the masters, the watchdogs: the agents that keep the machine running.
    Control,
    /// Everyone else.
    Bulk,
}

/// The gate for one provider account. Shared as `Arc<Limiter>` by every provider of the account.
pub struct Limiter {
    account: String,
    limits: Limits,
    state: Mutex<State>,
    notify: Notify,
}

impl std::fmt::Debug for Limiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Limiter").field("account", &self.account).field("limits", &self.limits).finish_non_exhaustive()
    }
}

impl Limiter {
    /// A limiter for `account`, starting with a full bucket and the rate at `max_rps`.
    pub fn new(account: impl Into<String>, limits: Limits) -> Result<Arc<Self>, LimitsError> {
        limits.validate()?;
        let now = Instant::now();
        let state = State {
            in_use: 0,
            in_use_control: 0,
            tokens: limits.burst(),
            tpm: limits.tpm_cap(),
            last_refill: now,
            rps: limits.max_rps,
            paused_until: None,
            last_429: None,
            last_cut: None,
            pace: None,
            last_increase: now,
            streak: 0,
            effective_concurrency: limits.max_concurrency,
            stated_concurrency: None,
            last_concurrency_reduce: None,
            concurrency_successes: 0,
            limit_events: VecDeque::new(),
            queue: BTreeMap::new(),
            turns: BTreeMap::new(),
            held: Held::default(),
            next_seq: 0,
            requests: 0,
            rate_limited: 0,
            tokens_used: 0,
        };
        Ok(Arc::new(Self { account: account.into(), limits, state: Mutex::new(state), notify: Notify::new() }))
    }

    /// The account this limiter paces.
    #[must_use]
    pub fn account(&self) -> &str {
        &self.account
    }

    #[must_use]
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // The state is valid after every statement, so a panic elsewhere cannot leave it torn.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until a request of `lane`, estimated at `est_tokens`, may start. Cancel-safe: a
    /// dropped wait leaves the queue.
    pub async fn acquire(self: &Arc<Self>, lane: Lane, est_tokens: u64) -> Permit {
        self.wait(lane, est_tokens, false).await
    }

    /// As [`acquire`](Self::acquire), for a request that had its turn and was refused for the account's limit: it goes
    /// before those that wait for theirs, and its project pays no second turn.
    pub async fn acquire_again(self: &Arc<Self>, lane: Lane, est_tokens: u64) -> Permit {
        self.wait(lane, est_tokens, true).await
    }

    async fn wait(self: &Arc<Self>, lane: Lane, est_tokens: u64, again: bool) -> Permit {
        let key = {
            let mut st = self.lock();
            let key = (lane, st.next_seq);
            st.next_seq += 1;
            let queued = Queued {
                est: est_tokens,
                share: current_share(),
                caller: caller(),
                rank: current_rank(),
                again,
                since: Instant::now(),
                token_due: None,
            };
            st.queue.insert(key, queued);
            key
        };
        let mut waiter = Waiter { limiter: self, key, waiting: true };
        loop {
            // Registered before the state is read, so a release in between is not missed.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let wake_at = {
                let mut st = self.lock();
                let now = Instant::now();
                st.refill(&self.limits, now);
                let scan = st.scan(&self.limits, now);
                if scan.first == Some(key)
                    && let Some(queued) = st.queue.remove(&key)
                {
                    if !queued.first(now) {
                        let worth = st.held.worth(lane, queued.share.name());
                        st.turns.entry(lane).or_default().take_worth(&queued.share, worth);
                    }
                    st.left();
                    st.in_use += 1;
                    if lane == Lane::Control {
                        st.in_use_control += 1;
                    }
                    st.tokens -= 1.0;
                    if self.limits.max_tpm > 0 {
                        st.tpm -= queued.est as f64;
                    }
                    st.requests += 1;
                    waiter.waiting = false;
                    drop(st);
                    // The next in line may be able to go too.
                    self.notify.notify_waiters();
                    let limiter = Arc::clone(self);
                    return Permit { limiter, lane, share: queued.share, since: now, est: queued.est, actual: None };
                }
                scan.wake
            };
            match wake_at {
                Some(at) => {
                    tokio::select! {
                        () = &mut notified => {}
                        () = tokio::time::sleep_until(at) => {}
                    }
                }
                None => notified.await,
            }
        }
    }

    fn release(&self, permit: &Permit) {
        let Permit { lane, est, actual, .. } = *permit;
        {
            let mut st = self.lock();
            // One that was refused gave its place back at once: it says nothing about the others.
            if actual != Some(0) {
                st.held.note(lane, permit.share.name(), permit.since.elapsed());
            }
            st.in_use = st.in_use.saturating_sub(1);
            if lane == Lane::Control {
                st.in_use_control = st.in_use_control.saturating_sub(1);
            }
            let used = actual.unwrap_or(est);
            st.tokens_used = st.tokens_used.saturating_add(used);
            if self.limits.max_tpm > 0 {
                // A refund never lifts the budget above its cap.
                st.tpm = (st.tpm + est as f64 - used as f64).min(self.limits.tpm_cap());
            }
        }
        self.notify.notify_waiters();
    }

    /// How long a request of `lane` asked for now would wait for its start token: what is left of
    /// a pause, then a token for every request that goes before it and one for itself, at the
    /// current rate. A wait for a permit or for the token budget is not in it. The request is the
    /// one of the project in whose [`on_share`](crate::on_share) scope this is asked, as urgent as
    /// its [`at_rank`](crate::at_rank) scope says.
    #[must_use]
    pub fn start_wait(&self, lane: Lane) -> Duration {
        let now = Instant::now();
        let mut st = self.lock();
        st.refill(&self.limits, now);
        let pause = st.paused_until.map_or(Duration::ZERO, |until| until.saturating_duration_since(now));
        let missing = st.ahead(lane, now) as f64 + 1.0 - st.tokens;
        if missing <= EPSILON { pause } else { pause + bucket_wait(missing / st.rps) }
    }

    /// How many of those that wait go before a request of `lane` asked for now. Whose it is and how urgent is
    /// known as in [`start_wait`](Self::start_wait).
    #[must_use]
    pub fn ahead(&self, lane: Lane) -> u32 {
        u32::try_from(self.lock().ahead(lane, Instant::now())).unwrap_or(u32::MAX)
    }

    /// The concurrency cap in force now. Starts at `max_concurrency`; concurrency 429s lower it
    /// to what the provider states and accepted starts restore it one step after a quiet spell.
    #[must_use]
    pub fn effective_concurrency(&self) -> u32 {
        let st = self.lock();
        st.effective_cap(&self.limits)
    }
}

/// A random duration up to [`MAX_JITTER`].
pub(crate) fn jitter() -> Duration {
    use rand::RngExt as _;
    MAX_JITTER.mul_f64(rand::rng().random_range(0.0..=1.0))
}

/// Takes a dropped waiter out of the queue.
struct Waiter<'a> {
    limiter: &'a Limiter,
    key: (Lane, u64),
    waiting: bool,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        if self.waiting {
            let mut st = self.limiter.lock();
            st.queue.remove(&self.key);
            st.left();
            drop(st);
            self.limiter.notify.notify_waiters();
        }
    }
}

/// The right to run one request. Dropping it frees the concurrency slot and settles the token
/// reservation with the usage recorded through [`Permit::record_tokens`] (the estimate if none).
pub struct Permit {
    limiter: Arc<Limiter>,
    lane: Lane,
    share: Share,
    /// Since when it holds its place.
    since: Instant,
    est: u64,
    actual: Option<u64>,
}

impl Permit {
    /// Adds tokens the request used. Recording 0 for a request that failed before producing
    /// anything gives its whole reservation back.
    pub fn record_tokens(&mut self, tokens: u64) {
        self.actual = Some(self.actual.unwrap_or(0).saturating_add(tokens));
    }

    #[must_use]
    pub fn limiter(&self) -> &Arc<Limiter> {
        &self.limiter
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.limiter.release(self);
    }
}

impl std::fmt::Debug for Permit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Permit")
            .field("account", &self.limiter.account)
            .field("lane", &self.lane)
            .field("est", &self.est)
            .field("actual", &self.actual)
            .finish()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod proptests;
