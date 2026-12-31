//! The account's state and its queue: who may start now, in what order, and how long the others wait.

use super::Lane;
use super::held::Held;
use super::limits::{Limits, MAX_WAIT_SECS};
use super::seen::{Bound, Cut, LIMIT_EVENTS_KEEP, LimitKind, secs_since};
use crate::share::{Share, Turns, current_rank, current_share};
use crate::trace::Caller;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// Two cuts this close together show the provider's pace; one alone may be chance, such as a burst
/// of someone else on the account.
pub(super) const PACE_WITHIN: Duration = Duration::from_secs(3 * 60);
/// The rate climbs to this part of the provider's pace as fast as ever, and on from there carefully.
pub(super) const NEAR_PACE: f64 = 0.9;
/// This far above the pace without a 429, the provider allows more than it did: the pace is forgotten.
const PAST_PACE: f64 = 1.1;
/// Careful steps come this many times slower than others, and are this many times smaller: about a
/// minute from just below the pace to it.
pub(super) const CAREFUL_WAIT: f64 = 10.0;
const CAREFUL_STEP: f64 = 4.0;
/// A request of a lower rank stands in its project's line as if it had come so much later for every rank, so that
/// none is starved by more urgent ones.
///
/// Seen live with 30 s: where the whole line waits for minutes, a small wish stood beside everything else after
/// one. What mattered most waited 212 s in the middle, and what only improves something 174 s.
const RANK_AGE: Duration = Duration::from_secs(5 * 60);
/// How long a request of the second and the third rank waits for its project's turn at most; each rank after them
/// waits [`RANK_AGE`] longer.
const LAST_AGE: Duration = Duration::from_secs(10 * 60);

/// Shortest wait for a bucket. Float rounding could otherwise compute a zero wait for a bucket
/// a hair short of full, and the waiter would spin without time passing.
const MIN_WAIT: Duration = Duration::from_millis(1);

/// Tolerance for float rounding when comparing bucket levels.
pub(super) const EPSILON: f64 = 1e-9;

#[derive(Clone, Debug)]
pub(super) struct Queued {
    pub(super) est: u64,
    /// Whose request it is.
    pub(super) share: Share,
    /// The session it serves.
    pub(super) caller: Option<Arc<Caller>>,
    /// It had its turn, and the account refused it.
    pub(super) again: bool,
    /// How urgent it is, 0 first, and since when it waits.
    pub(super) rank: u32,
    pub(super) since: Instant,
    /// When this request's own estimate was first expected to fit the token budget. Once that
    /// time has come and it is still waiting, later requests wait behind it until it starts.
    pub(super) token_due: Option<Instant>,
}

impl Queued {
    /// Whether it goes before the turns of the projects: one of the first rank, one that had its turn, and one that
    /// waited so long that nothing may pass it any more.
    pub(super) fn first(&self, now: Instant) -> bool {
        let most = LAST_AGE + RANK_AGE * self.rank.saturating_sub(2);
        self.again || self.rank == 0 || now.saturating_duration_since(self.since) >= most
    }
}

/// Since when a request of `rank` counts as waiting that came at `since`.
fn counts_since(since: Instant, rank: u32) -> Instant {
    since + RANK_AGE * rank
}

/// One project's requests waiting in a lane, by since when they count; before them those that wait for no turn, in
/// the order they came.
type Line<'a> = BTreeMap<(bool, Instant, u64), &'a Share>;

/// The result of scanning the queue for a request that may start now.
#[derive(Clone, Copy, Debug)]
pub(super) struct Scan {
    /// The first request in grant order that the limits allow now.
    pub(super) first: Option<(Lane, u64)>,
    /// When to look again absent a notification.
    pub(super) wake: Option<Instant>,
}

#[derive(Debug)]
pub(super) struct State {
    pub(super) in_use: u32,
    pub(super) in_use_control: u32,
    /// Start tokens.
    pub(super) tokens: f64,
    /// Budget tokens; negative when requests used more than they reserved.
    pub(super) tpm: f64,
    pub(super) last_refill: Instant,
    pub(super) rps: f64,
    pub(super) paused_until: Option<Instant>,
    pub(super) last_429: Option<Instant>,
    pub(super) last_cut: Option<Cut>,
    /// The start rate the provider refuses, as far as it has shown one: what it was at the last of
    /// several cuts, or at one past `max_rps`, where every step is a trial.
    pub(super) pace: Option<f64>,
    pub(super) last_increase: Instant,
    /// 429 events (as counted for cuts) since the last accepted start.
    pub(super) streak: u32,
    /// The concurrency cap in force: starts at `max_concurrency` and follows concurrency 429s
    /// down to the provider's stated limit.
    pub(super) effective_concurrency: u32,
    /// The cap the provider named when it last refused a request for too many at once.
    pub(super) stated_concurrency: Option<u32>,
    pub(super) last_concurrency_reduce: Option<Instant>,
    /// Accepted starts since the concurrency cap last changed.
    pub(super) concurrency_successes: u32,
    /// Recent rate-limit events, pruned lazily by `telemetry` and bounded by [`LIMIT_EVENTS_KEEP`].
    pub(super) limit_events: VecDeque<(Instant, LimitKind)>,
    /// Waiting requests by lane and arrival, with their estimates; [`State::order`] says who goes
    /// first.
    pub(super) queue: BTreeMap<(Lane, u64), Queued>,
    /// Whose turn it is in each lane.
    pub(super) turns: BTreeMap<Lane, Turns>,
    /// How long the requests of each project usually hold their place: what a turn of it is worth.
    pub(super) held: Held,
    pub(super) next_seq: u64,
    pub(super) requests: u64,
    pub(super) rate_limited: u64,
    pub(super) tokens_used: u64,
}

impl State {
    pub(super) fn refill(&mut self, limits: &Limits, now: Instant) {
        // Start tokens do not accrue during a pause: when it ends, starts resume at the cut
        // rate instead of in a burst.
        let accrue_from = match self.paused_until {
            Some(until) if until > self.last_refill => until.min(now),
            _ => self.last_refill,
        };
        let dt = now.saturating_duration_since(accrue_from).as_secs_f64();
        self.tokens = (self.tokens + dt * self.rps).min(limits.burst());
        if limits.max_tpm > 0 {
            let cap = limits.tpm_cap();
            let dt = now.saturating_duration_since(self.last_refill).as_secs_f64();
            self.tpm = (self.tpm + dt * cap / 60.0).min(cap);
        }
        self.last_refill = now;
    }

    pub(super) fn effective_cap(&self, limits: &Limits) -> u32 {
        self.effective_concurrency.clamp(1, limits.max_concurrency.max(1))
    }

    /// Records one rate-limit event for telemetry, keeping the ring bounded.
    pub(super) fn record_limit(&mut self, now: Instant, kind: LimitKind) {
        self.limit_events.push_back((now, kind));
        while self.limit_events.len() > LIMIT_EVENTS_KEEP {
            self.limit_events.pop_front();
        }
    }

    /// `Ok` if a request of `lane` reserving `est` tokens may start now, else what blocks it and
    /// until when (`None`: until a permit is released).
    pub(super) fn check(
        &self,
        limits: &Limits,
        lane: Lane,
        est: u64,
        now: Instant,
    ) -> Result<(), (Bound, Option<Instant>)> {
        if let Some(until) = self.paused_until
            && until > now
        {
            return Err((Bound::Paused, Some(until)));
        }
        let effective = self.effective_cap(limits);
        // A reservation never takes the last permit away from everyone if the effective cap
        // collapses below the configured one.
        let reserve = limits.reserve_for_control.min(effective.saturating_sub(1));
        let cap = match lane {
            Lane::Control => effective,
            Lane::Bulk => effective.saturating_sub(reserve),
        };
        if self.in_use >= cap {
            return Err((Bound::Concurrency, None));
        }
        if self.tokens + EPSILON < 1.0 {
            return Err((Bound::RequestRate, Some(now + bucket_wait((1.0 - self.tokens) / self.rps))));
        }
        if limits.max_tpm > 0 {
            let cap = limits.tpm_cap();
            // An estimate above the whole budget waits for a full bucket rather than forever.
            let need = (est as f64).min(cap);
            if self.tpm + EPSILON < need {
                return Err((Bound::Tokens, Some(now + bucket_wait((need - self.tpm) / (cap / 60.0)))));
            }
        }
        Ok(())
    }

    /// Notes a cut of the rate at `from`, and whether it shows the provider's pace.
    pub(super) fn cut(&mut self, limits: &Limits, now: Instant) {
        let from = self.rps;
        let again = self.last_cut.is_some_and(|cut| now.saturating_duration_since(cut.at) < PACE_WITHIN);
        let known = again || self.pace.is_some() || from > limits.max_rps + EPSILON;
        self.pace = known.then_some(from);
        self.rps = (from * limits.decrease_factor).max(limits.min_rps);
        self.last_cut = Some(Cut { at: now, from, to: self.rps });
    }

    /// Raises the rate one step when it is time: quickly up to what is known to work, and carefully
    /// from there, which is only worth trying while requests wait. Returns whether it did.
    pub(super) fn climb(&mut self, limits: &Limits, now: Instant) -> bool {
        let top = limits.top_rps();
        if self.rps >= top || self.last_429.is_some_and(|t| secs_since(now, t) < limits.recover_after_secs) {
            return false;
        }
        let known = self.pace.map_or(limits.max_rps, |pace| pace * NEAR_PACE).min(top);
        let careful = self.rps + EPSILON >= known;
        let every = limits.increase_every_secs * if careful { CAREFUL_WAIT } else { 1.0 };
        if secs_since(now, self.last_increase) < every || (careful && self.queue.is_empty()) {
            return false;
        }
        self.refill(limits, now);
        self.rps =
            if careful { self.rps + limits.step() / CAREFUL_STEP } else { (self.rps + limits.step()).min(known) }
                .min(top);
        self.last_increase = now;
        if self.pace.is_some_and(|pace| self.rps > pace * PAST_PACE) {
            self.pace = None;
        }
        true
    }

    /// The waiting requests in grant order: the control lane first; in a lane those of the first rank
    /// in the order they came, whosever they are; then the projects take turns, and the requests of one
    /// go in the order they came, with [`RANK_AGE`] between two ranks. `asking` is one more request with its rank, the
    /// last to come, at the key `(lane, u64::MAX)`.
    pub(super) fn order(&self, asking: Option<(Lane, &Share, u32)>, now: Instant) -> Vec<(Lane, u64)> {
        let waiting = self.queue.iter().map(|((lane, seq), queued)| {
            let in_turn = !queued.first(now);
            let since = if in_turn { counts_since(queued.since, queued.rank) } else { queued.since };
            (*lane, *seq, &queued.share, (in_turn, since))
        });
        let asking = asking.map(|(lane, share, rank)| (lane, u64::MAX, share, (rank > 0, counts_since(now, rank))));
        let mut lines: BTreeMap<Lane, BTreeMap<&str, Line<'_>>> = BTreeMap::new();
        for (lane, seq, share, (in_turn, since)) in waiting.chain(asking) {
            lines.entry(lane).or_default().entry(share.name()).or_default().insert((in_turn, since, seq), share);
        }
        let mut order = Vec::with_capacity(self.queue.len() + 1);
        for (lane, mut lines) in lines {
            let mut turns = self.turns.get(&lane).cloned().unwrap_or_default();
            loop {
                let heads = lines.iter().filter_map(|(name, line)| {
                    let head = *line.keys().next()?;
                    Some((if head.0 { turns.at(name) } else { f64::NEG_INFINITY }, head, *name))
                });
                let next = heads.min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                let Some(((in_turn, _, seq), share)) = next.and_then(|(.., name)| lines.get_mut(name)?.pop_first())
                else {
                    break;
                };
                if in_turn {
                    turns.take_worth(share, self.held.worth(lane, share.name()));
                }
                order.push((lane, seq));
            }
        }
        order
    }

    /// How many of the waiting requests go before one of `lane` that is asked for now, for the share and at the
    /// rank this runs in.
    pub(super) fn ahead(&self, lane: Lane, now: Instant) -> usize {
        let order = self.order(Some((lane, &current_share(), current_rank())), now);
        order.iter().take_while(|key| **key != (lane, u64::MAX)).count()
    }

    /// Notes that the queue is one shorter: nobody's turns count for or against them once nobody
    /// waits.
    pub(super) fn left(&mut self) {
        if self.queue.is_empty() {
            self.turns.clear();
        }
    }

    /// Scans the queue in grant order for the first request the limits allow now. A request
    /// blocked only by its own token estimate is skipped for smaller requests behind it, unless
    /// it has already waited past the time its estimate was expected to take: then later requests
    /// wait behind it, so it cannot starve.
    pub(super) fn scan(&mut self, limits: &Limits, now: Instant) -> Scan {
        let mut wake: Option<Instant> = None;
        for key in self.order(None, now) {
            let Some(est) = self.queue.get(&key).map(|queued| queued.est) else { continue };
            match self.check(limits, key.0, est, now) {
                Ok(()) => return Scan { first: Some(key), wake },
                Err((Bound::Tokens, Some(until))) => {
                    if let Some(entry) = self.queue.get_mut(&key) {
                        let due = *entry.token_due.get_or_insert(until);
                        if due <= now {
                            // Its turn has come: smaller requests behind it wait for the budget.
                            return Scan { first: None, wake: Some(until) };
                        }
                    }
                    wake = Some(wake.map_or(until, |w| w.min(until)));
                }
                Err((_, until)) => {
                    // Paused, start rate or concurrency blocks every later request too.
                    return Scan { first: None, wake: until };
                }
            }
        }
        Scan { first: None, wake }
    }
}

/// A bucket's wait: at least [`MIN_WAIT`], at most [`MAX_WAIT_SECS`].
pub(super) fn bucket_wait(secs: f64) -> Duration {
    Duration::try_from_secs_f64(secs.clamp(0.0, MAX_WAIT_SECS)).map_or(MIN_WAIT, |d| d.max(MIN_WAIT))
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
