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
//! project's long line does not hold up the few requests of another, however urgent they are.
//! Whose a request is comes from the [`on_share`](crate::on_share) scope it was made in, and how
//! urgent it is from its [`at_rank`](crate::at_rank) scope.

use crate::share::{Share, Turns, current_rank, current_share};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// Longest pause one 429 imposes, in seconds. A provider asking for more (a spent daily quota)
/// gets its error surfaced by [`LimitedProvider`](crate::LimitedProvider) instead of a silent
/// wait, and the limiter tries again after this long.
const MAX_PAUSE_SECS: u64 = 120;
/// [`MAX_PAUSE_SECS`] as a duration.
pub(crate) const MAX_PAUSE: Duration = Duration::from_secs(MAX_PAUSE_SECS);
/// Most random time added to a pause, so that clients sharing an account do not all come back
/// in the same instant.
pub(crate) const MAX_JITTER: Duration = Duration::from_millis(250);
/// Two 429s closer than this are one event: one rate cut, one step of backoff.
const CUT_SPACING: Duration = Duration::from_secs(1);
/// Two cuts this close together show the provider's pace; one alone may be chance, such as a burst
/// of someone else on the account.
const PACE_WITHIN: Duration = Duration::from_secs(3 * 60);
/// The rate climbs to this part of the provider's pace as fast as ever, and on from there carefully.
const NEAR_PACE: f64 = 0.9;
/// This far above the pace without a 429, the provider allows more than it did: the pace is forgotten.
const PAST_PACE: f64 = 1.1;
/// Careful steps come this many times slower than others, and are this many times smaller: about a
/// minute from just below the pace to it.
const CAREFUL_WAIT: f64 = 10.0;
const CAREFUL_STEP: f64 = 4.0;
/// A waiting request is served one rank higher for every such wait, so that none is starved by
/// more urgent ones.
const RANK_AGE: Duration = Duration::from_secs(30);
/// How long a request waits before it stands beside those of the first rank.
const FIRST_AGE: Duration = Duration::from_secs(5 * 60);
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
/// How far back the rate-limit telemetry counts events.
const LIMIT_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Most recent limit events remembered per limiter.
const LIMIT_EVENTS_KEEP: usize = 512;
/// Shortest wait for a bucket. Float rounding could otherwise compute a zero wait for a bucket
/// a hair short of full, and the waiter would spin without time passing.
const MIN_WAIT: Duration = Duration::from_millis(1);
/// Longest wait computed for a bucket; the queue is checked again after it.
const MAX_WAIT_SECS: f64 = 3600.0;
/// Tolerance for float rounding when comparing bucket levels.
const EPSILON: f64 = 1e-9;

/// Limits for one provider account, as configured (`[providers.<id>.limits]`).
///
/// The defaults fit an account limited to about two request starts per second and not limited
/// in concurrency or tokens.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Streams open at once, an agent budget. Default 64.
    pub max_concurrency: u32,
    /// Request starts per second, at most, unless `climb_rps` allows more. Default 2.
    pub max_rps: f64,
    /// While requests wait and no 429 comes, the start rate goes on climbing slowly past
    /// `max_rps`, up to this; 0 means it stays at `max_rps`. Default 0.
    pub climb_rps: f64,
    /// Starts that may go at once after a quiet spell; 0 means `ceil(max_rps)`. Default 1.
    pub burst: u32,
    /// Tokens per minute; 0 means no token budget. Default 0.
    pub max_tpm: u64,
    /// Permits only the control lane may take. Default 0.
    pub reserve_for_control: u32,
    /// The lowest start rate 429s can push the rate down to. Default 0.25.
    pub min_rps: f64,
    /// What a 429 multiplies the start rate by; between 0 and 1. Default 0.8.
    pub decrease_factor: f64,
    /// Time without a 429 before the rate climbs again. Default 3.
    pub recover_after_secs: f64,
    /// Time between two increases. Default 1.5.
    pub increase_every_secs: f64,
    /// Starts per second added per increase; 0 means a tenth of `max_rps`. Default 0.
    pub increase_step: f64,
    /// Pause after a 429 that came without `Retry-After`; it is capped by `max_pause_secs` and
    /// does not double. Default 1.
    pub default_pause_secs: f64,
    /// Kept for config compatibility; 429 pauses no longer double (see `default_pause_secs` and
    /// `max_pause_secs`). Default 8.
    pub max_backoff_secs: f64,
    /// Hard cap on any 429 pause, including a server `Retry-After`; at most 120. Default 120.
    pub max_pause_secs: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_concurrency: 64,
            max_rps: 2.0,
            climb_rps: 0.0,
            burst: 1,
            max_tpm: 0,
            reserve_for_control: 0,
            min_rps: 0.25,
            decrease_factor: 0.8,
            recover_after_secs: 3.0,
            increase_every_secs: 1.5,
            increase_step: 0.0,
            default_pause_secs: 1.0,
            max_backoff_secs: 8.0,
            max_pause_secs: MAX_PAUSE.as_secs_f64(),
        }
    }
}

/// Why a [`Limits`] is unusable. The message starts with the field's name, so a caller can
/// prefix the config path: `providers.main.limits.{error}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LimitsError {
    #[error("max_concurrency: must be at least 1")]
    MaxConcurrency,
    #[error("reserve_for_control: must be smaller than max_concurrency")]
    ReserveForControl,
    #[error("max_rps: must be greater than 0")]
    MaxRps,
    #[error("climb_rps: must be 0 or a finite number of at least max_rps")]
    ClimbRps,
    #[error("min_rps: must be greater than 0 and at most max_rps")]
    MinRps,
    #[error("decrease_factor: must be greater than 0 and less than 1")]
    DecreaseFactor,
    /// A duration or step that is negative, infinite or not a number.
    #[error("{0}: must be a finite number, 0 or more")]
    NegativeOrNotFinite(&'static str),
    #[error("max_backoff_secs: must be at least default_pause_secs and at most {max}", max = MAX_PAUSE_SECS)]
    MaxBackoff,
    #[error("max_pause_secs: must be greater than 0 and at most {max}", max = MAX_PAUSE_SECS)]
    MaxPause,
}

impl Limits {
    /// Checks that the values make sense together.
    pub fn validate(&self) -> Result<(), LimitsError> {
        if self.max_concurrency == 0 {
            return Err(LimitsError::MaxConcurrency);
        }
        if self.reserve_for_control >= self.max_concurrency {
            return Err(LimitsError::ReserveForControl);
        }
        if !(self.max_rps.is_finite() && self.max_rps > 0.0) {
            return Err(LimitsError::MaxRps);
        }
        if self.climb_rps != 0.0 && !(self.climb_rps.is_finite() && self.climb_rps >= self.max_rps) {
            return Err(LimitsError::ClimbRps);
        }
        if !(self.min_rps.is_finite() && self.min_rps > 0.0 && self.min_rps <= self.max_rps) {
            return Err(LimitsError::MinRps);
        }
        if !(self.decrease_factor > 0.0 && self.decrease_factor < 1.0) {
            return Err(LimitsError::DecreaseFactor);
        }
        for (field, value) in [
            ("recover_after_secs", self.recover_after_secs),
            ("increase_every_secs", self.increase_every_secs),
            ("increase_step", self.increase_step),
            ("default_pause_secs", self.default_pause_secs),
            ("max_backoff_secs", self.max_backoff_secs),
            ("max_pause_secs", self.max_pause_secs),
        ] {
            if !(value.is_finite() && value >= 0.0) {
                return Err(LimitsError::NegativeOrNotFinite(field));
            }
        }
        if !(self.default_pause_secs <= self.max_backoff_secs && self.max_backoff_secs <= MAX_PAUSE.as_secs_f64()) {
            return Err(LimitsError::MaxBackoff);
        }
        if !(self.max_pause_secs > 0.0 && self.max_pause_secs <= MAX_PAUSE.as_secs_f64()) {
            return Err(LimitsError::MaxPause);
        }
        Ok(())
    }

    fn burst(&self) -> f64 {
        if self.burst == 0 { self.max_rps.ceil().max(1.0) } else { f64::from(self.burst) }
    }

    /// The highest start rate the limiter may get to.
    fn top_rps(&self) -> f64 {
        self.max_rps.max(self.climb_rps)
    }

    fn step(&self) -> f64 {
        if self.increase_step > 0.0 { self.increase_step } else { (self.max_rps / 10.0).max(0.01) }
    }

    fn tpm_cap(&self) -> f64 {
        self.max_tpm as f64
    }
}

/// Who is asking. The control lane goes first and may use the reserved permits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    /// The overseer, the masters, the watchdogs: the agents that keep the machine running.
    Control,
    /// Everyone else.
    Bulk,
}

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
enum LimitKind {
    Rate,
    Concurrency,
    Quota,
    Overloaded,
}

#[derive(Clone, Copy, Debug)]
struct Cut {
    at: Instant,
    from: f64,
    to: f64,
}

#[derive(Clone, Debug)]
struct Queued {
    est: u64,
    /// Whose request it is.
    share: Share,
    /// How urgent it is, 0 first, and since when it waits.
    rank: u32,
    since: Instant,
    /// When this request's own estimate was first expected to fit the token budget. Once that
    /// time has come and it is still waiting, later requests wait behind it until it starts.
    token_due: Option<Instant>,
}

impl Queued {
    /// The rank it is served at now, its wait counted.
    ///
    /// The first level is reached only after a wait of [`FIRST_AGE`]: where the whole line waits for
    /// minutes, what decides on finished work would else stand at its end like everything else.
    fn aged(&self, now: Instant) -> u32 {
        let waited = now.saturating_duration_since(self.since);
        let levels = waited.as_millis() / RANK_AGE.as_millis().max(1);
        let rank = self.rank.saturating_sub(u32::try_from(levels).unwrap_or(u32::MAX));
        if waited < FIRST_AGE { rank.max(self.rank.min(1)) } else { rank }
    }
}

/// One project's requests waiting in a lane, by rank and arrival.
type Line<'a> = BTreeMap<(u32, u64), &'a Share>;

/// The result of scanning the queue for a request that may start now.
#[derive(Clone, Copy, Debug)]
struct Scan {
    /// The first request in grant order that the limits allow now.
    first: Option<(Lane, u64)>,
    /// When to look again absent a notification.
    wake: Option<Instant>,
}

#[derive(Debug)]
struct State {
    in_use: u32,
    in_use_control: u32,
    /// Start tokens.
    tokens: f64,
    /// Budget tokens; negative when requests used more than they reserved.
    tpm: f64,
    last_refill: Instant,
    rps: f64,
    paused_until: Option<Instant>,
    last_429: Option<Instant>,
    last_cut: Option<Cut>,
    /// The start rate the provider refuses, as far as it has shown one: what it was at the last of
    /// several cuts, or at one past `max_rps`, where every step is a trial.
    pace: Option<f64>,
    last_increase: Instant,
    /// 429 events (as counted for cuts) since the last accepted start.
    streak: u32,
    /// The concurrency cap in force: starts at `max_concurrency` and follows concurrency 429s
    /// down to the provider's stated limit.
    effective_concurrency: u32,
    /// The cap the provider named when it last refused a request for too many at once.
    stated_concurrency: Option<u32>,
    last_concurrency_reduce: Option<Instant>,
    /// Accepted starts since the concurrency cap last changed.
    concurrency_successes: u32,
    /// Recent rate-limit events, pruned lazily by `telemetry` and bounded by [`LIMIT_EVENTS_KEEP`].
    limit_events: VecDeque<(Instant, LimitKind)>,
    /// Waiting requests by lane and arrival, with their estimates; [`State::order`] says who goes
    /// first.
    queue: BTreeMap<(Lane, u64), Queued>,
    /// Whose turn it is in each lane.
    turns: BTreeMap<Lane, Turns>,
    next_seq: u64,
    requests: u64,
    rate_limited: u64,
    tokens_used: u64,
}

impl State {
    fn refill(&mut self, limits: &Limits, now: Instant) {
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

    fn effective_cap(&self, limits: &Limits) -> u32 {
        self.effective_concurrency.clamp(1, limits.max_concurrency.max(1))
    }

    /// Records one rate-limit event for telemetry, keeping the ring bounded.
    fn record_limit(&mut self, now: Instant, kind: LimitKind) {
        self.limit_events.push_back((now, kind));
        while self.limit_events.len() > LIMIT_EVENTS_KEEP {
            self.limit_events.pop_front();
        }
    }

    /// `Ok` if a request of `lane` reserving `est` tokens may start now, else what blocks it and
    /// until when (`None`: until a permit is released).
    fn check(&self, limits: &Limits, lane: Lane, est: u64, now: Instant) -> Result<(), (Bound, Option<Instant>)> {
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
    fn cut(&mut self, limits: &Limits, now: Instant) {
        let from = self.rps;
        let again = self.last_cut.is_some_and(|cut| now.saturating_duration_since(cut.at) < PACE_WITHIN);
        let known = again || self.pace.is_some() || from > limits.max_rps + EPSILON;
        self.pace = known.then_some(from);
        self.rps = (from * limits.decrease_factor).max(limits.min_rps);
        self.last_cut = Some(Cut { at: now, from, to: self.rps });
    }

    /// Raises the rate one step when it is time: quickly up to what is known to work, and carefully
    /// from there, which is only worth trying while requests wait. Returns whether it did.
    fn climb(&mut self, limits: &Limits, now: Instant) -> bool {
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

    /// The waiting requests in grant order: the control lane first; in a lane the projects take
    /// turns, and the requests of one go by rank, then in the order they came. `asking` is one more
    /// request with its rank, the last to come, at the key `(lane, u64::MAX)`.
    fn order(&self, asking: Option<(Lane, &Share, u32)>, now: Instant) -> Vec<(Lane, u64)> {
        let waiting = self.queue.iter().map(|((lane, seq), queued)| (*lane, *seq, &queued.share, queued.aged(now)));
        let asking = asking.map(|(lane, share, rank)| (lane, u64::MAX, share, rank));
        let mut lines: BTreeMap<Lane, BTreeMap<&str, Line<'_>>> = BTreeMap::new();
        for (lane, seq, share, rank) in waiting.chain(asking) {
            lines.entry(lane).or_default().entry(share.name()).or_default().insert((rank, seq), share);
        }
        let mut order = Vec::with_capacity(self.queue.len() + 1);
        for (lane, mut lines) in lines {
            let mut turns = self.turns.get(&lane).cloned().unwrap_or_default();
            loop {
                let heads = lines.iter().filter_map(|(name, line)| Some((turns.at(name), *line.keys().next()?, *name)));
                let next = heads.min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                let Some(((_, seq), share)) = next.and_then(|(.., name)| lines.get_mut(name)?.pop_first()) else {
                    break;
                };
                turns.take(share);
                order.push((lane, seq));
            }
        }
        order
    }

    /// Notes that the queue is one shorter: nobody's turns count for or against them once nobody
    /// waits.
    fn left(&mut self) {
        if self.queue.is_empty() {
            self.turns.clear();
        }
    }

    /// Scans the queue in grant order for the first request the limits allow now. A request
    /// blocked only by its own token estimate is skipped for smaller requests behind it, unless
    /// it has already waited past the time its estimate was expected to take: then later requests
    /// wait behind it, so it cannot starve.
    fn scan(&mut self, limits: &Limits, now: Instant) -> Scan {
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
        let key = {
            let mut st = self.lock();
            let key = (lane, st.next_seq);
            st.next_seq += 1;
            let queued = Queued {
                est: est_tokens,
                share: current_share(),
                rank: current_rank(),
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
                    st.turns.entry(lane).or_default().take(&queued.share);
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
                    return Permit { limiter: Arc::clone(self), lane, est: queued.est, actual: None };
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

    fn release(&self, lane: Lane, est: u64, actual: Option<u64>) {
        {
            let mut st = self.lock();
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
        let order = st.order(Some((lane, &current_share(), current_rank())), now);
        let ahead = order.iter().take_while(|key| **key != (lane, u64::MAX)).count();
        let missing = ahead as f64 + 1.0 - st.tokens;
        if missing <= EPSILON { pause } else { pause + bucket_wait(missing / st.rps) }
    }

    /// The concurrency cap in force now. Starts at `max_concurrency`; concurrency 429s lower it
    /// to what the provider states and accepted starts restore it one step after a quiet spell.
    #[must_use]
    pub fn effective_concurrency(&self) -> u32 {
        let st = self.lock();
        st.effective_cap(&self.limits)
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

fn secs_since(now: Instant, then: Instant) -> f64 {
    now.saturating_duration_since(then).as_secs_f64()
}

/// A bucket's wait: at least [`MIN_WAIT`], at most [`MAX_WAIT_SECS`].
fn bucket_wait(secs: f64) -> Duration {
    Duration::try_from_secs_f64(secs.clamp(0.0, MAX_WAIT_SECS)).map_or(MIN_WAIT, |d| d.max(MIN_WAIT))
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
        self.limiter.release(self.lane, self.est, self.actual);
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
mod proptests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProviderError;

    /// Limits with a burst of `ceil(max_rps)`, so a test can take several permits at once.
    fn limits(max_concurrency: u32, max_rps: f64) -> Limits {
        Limits { max_concurrency, max_rps, burst: 0, ..Limits::default() }
    }

    /// Polls `f` once the runtime is idle: `Some` if it completes without time passing.
    async fn ready<F: std::future::Future>(f: F) -> Option<F::Output> {
        tokio::time::timeout(Duration::from_millis(1), f).await.ok()
    }

    fn between(d: Duration, low_ms: u64, high_ms: u64) -> bool {
        d >= Duration::from_millis(low_ms) && d <= Duration::from_millis(high_ms)
    }

    #[test]
    fn the_defaults_are_valid_and_fit_a_two_starts_per_second_account() {
        let d = Limits::default();
        assert_eq!(d.validate(), Ok(()));
        assert_eq!((d.max_rps, d.burst(), d.max_concurrency, d.max_tpm), (2.0, 1.0, 64, 0));
        assert_eq!((d.decrease_factor, d.recover_after_secs, d.increase_every_secs, d.step()), (0.8, 3.0, 1.5, 0.2));
    }

    #[test]
    fn validation_names_the_field() {
        let err = |l: Limits| l.validate().unwrap_err().to_string();
        assert_eq!(err(limits(0, 1.0)), "max_concurrency: must be at least 1");
        assert_eq!(
            err(Limits { reserve_for_control: 64, ..Limits::default() }),
            "reserve_for_control: must be smaller than max_concurrency"
        );
        assert_eq!(err(limits(1, 0.0)), "max_rps: must be greater than 0");
        assert_eq!(err(limits(1, f64::NAN)), "max_rps: must be greater than 0");
        assert_eq!(
            err(Limits { climb_rps: 1.9, ..Limits::default() }),
            "climb_rps: must be 0 or a finite number of at least max_rps"
        );
        assert_eq!(
            err(Limits { min_rps: 9.0, ..Limits::default() }),
            "min_rps: must be greater than 0 and at most max_rps"
        );
        assert_eq!(
            err(Limits { min_rps: 0.0, ..Limits::default() }),
            "min_rps: must be greater than 0 and at most max_rps"
        );
        for factor in [0.0, 1.0, 1.5, f64::NAN] {
            assert_eq!(
                err(Limits { decrease_factor: factor, ..Limits::default() }),
                "decrease_factor: must be greater than 0 and less than 1"
            );
        }
        assert_eq!(
            err(Limits { increase_step: -1.0, ..Limits::default() }),
            "increase_step: must be a finite number, 0 or more"
        );
        assert_eq!(
            err(Limits { recover_after_secs: f64::INFINITY, ..Limits::default() }),
            "recover_after_secs: must be a finite number, 0 or more"
        );
        assert_eq!(
            err(Limits { max_backoff_secs: 121.0, ..Limits::default() }),
            "max_backoff_secs: must be at least default_pause_secs and at most 120"
        );
        assert_eq!(
            err(Limits { default_pause_secs: 9.0, ..Limits::default() }),
            "max_backoff_secs: must be at least default_pause_secs and at most 120"
        );
        assert!(matches!(Limiter::new("p", limits(0, 1.0)), Err(LimitsError::MaxConcurrency)));
    }

    #[test]
    fn limits_parse_with_defaults_and_refuse_unknown_fields() {
        let l: Limits = serde_json::from_str(r#"{"max_rps": 2.5, "reserve_for_control": 1}"#).unwrap();
        assert_eq!(l, Limits { max_rps: 2.5, reserve_for_control: 1, ..Limits::default() });
        assert!(serde_json::from_str::<Limits>(r#"{"max_rsp": 2.5}"#).is_err());
        assert_eq!(serde_json::to_value(Lane::Control).unwrap(), "control");
        assert_eq!(serde_json::from_str::<Lane>(r#""bulk""#).unwrap(), Lane::Bulk);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrency_is_capped_and_released_on_drop() {
        let l = Limiter::new("p", limits(2, 100.0)).unwrap();
        let a = l.acquire(Lane::Bulk, 0).await;
        let _b = l.acquire(Lane::Bulk, 0).await;
        let mut third = Box::pin(l.acquire(Lane::Bulk, 0));
        assert!(ready(third.as_mut()).await.is_none());
        assert_eq!(l.snapshot().bound, Some(Bound::Concurrency));
        drop(a);
        let third = ready(third.as_mut()).await;
        assert!(third.is_some());
        let s = l.snapshot();
        assert_eq!((s.in_use, s.requests, s.bound), (2, 3, None));
    }

    #[tokio::test(start_paused = true)]
    async fn reserved_permits_are_for_the_control_lane() {
        let l = Limiter::new("p", Limits { reserve_for_control: 1, ..limits(3, 100.0) }).unwrap();
        let _a = l.acquire(Lane::Bulk, 0).await;
        let _b = l.acquire(Lane::Bulk, 0).await;
        let mut bulk = Box::pin(l.acquire(Lane::Bulk, 0));
        assert!(ready(bulk.as_mut()).await.is_none());
        drop(bulk);
        let c = ready(l.acquire(Lane::Control, 0)).await;
        assert!(c.is_some(), "the control lane gets the reserved permit");
        assert_eq!(l.snapshot().in_use_control, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn control_goes_first_when_a_slot_frees() {
        let l = Limiter::new("p", limits(1, 100.0)).unwrap();
        let held = l.acquire(Lane::Bulk, 0).await;
        let mut bulk = Box::pin(l.acquire(Lane::Bulk, 0));
        assert!(ready(bulk.as_mut()).await.is_none());
        let mut control = Box::pin(l.acquire(Lane::Control, 0));
        assert!(ready(control.as_mut()).await.is_none());
        let s = l.snapshot();
        assert_eq!((s.queued_control, s.queued_bulk), (1, 1));
        drop(held);
        assert!(ready(bulk.as_mut()).await.is_none(), "bulk arrived first but waits");
        let c = ready(control.as_mut()).await.unwrap();
        drop(c);
        assert!(ready(bulk.as_mut()).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn control_goes_first_for_start_tokens_too() {
        let l = Limiter::new("p", Limits::default()).unwrap();
        drop(l.acquire(Lane::Bulk, 0).await); // the bucket is empty now
        let start = Instant::now();
        let mut bulk = Box::pin(l.acquire(Lane::Bulk, 0));
        assert!(ready(bulk.as_mut()).await.is_none());
        let mut control = Box::pin(l.acquire(Lane::Control, 0));
        assert!(ready(control.as_mut()).await.is_none());
        assert_eq!(l.snapshot().bound, Some(Bound::RequestRate));
        drop(control.await);
        assert!(between(start.elapsed(), 499, 501), "{:?}", start.elapsed());
        assert!(ready(bulk.as_mut()).await.is_none(), "the bulk request waits for the next token");
        drop(bulk.await);
        assert!(between(start.elapsed(), 999, 1001), "{:?}", start.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn the_start_rate_spaces_out_requests() {
        let l = Limiter::new("p", Limits { burst: 2, ..limits(100, 2.0) }).unwrap();
        let start = Instant::now();
        for _ in 0..6 {
            drop(l.acquire(Lane::Bulk, 0).await);
        }
        // A burst of 2 at once, then one every half second.
        assert!(between(start.elapsed(), 1990, 2010), "{:?}", start.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_rate_that_does_not_divide_a_second_evenly_does_not_spin() {
        // 1/3 s cannot be represented exactly; the waiter must still make progress.
        let l = Limiter::new("p", Limits { burst: 1, ..limits(100, 3.0) }).unwrap();
        let start = Instant::now();
        for _ in 0..10 {
            drop(l.acquire(Lane::Bulk, 0).await);
        }
        assert!(between(start.elapsed(), 2990, 3050), "{:?}", start.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_429_cuts_the_rate_gently_and_pauses_for_exactly_retry_after_plus_jitter() {
        let l = Limiter::new("p", limits(10, 2.0)).unwrap();
        drop(l.acquire(Lane::Bulk, 0).await); // the bucket is empty
        l.on_rate_limited(Some(Duration::from_secs(1)));
        l.on_rate_limited(Some(Duration::from_secs(1))); // the same burst: no second cut
        let s = l.snapshot();
        assert_eq!((s.rps, s.rate_limited), (1.6, 2));
        assert!(between(Duration::from_millis(s.paused_ms), 1000, 1250), "{}", s.paused_ms);
        let cut = s.last_cut.unwrap();
        assert_eq!((cut.from_rps, cut.to_rps), (2.0, 1.6));

        let start = Instant::now();
        let mut first = Box::pin(l.acquire(Lane::Control, 0));
        assert!(ready(first.as_mut()).await.is_none());
        assert_eq!(l.snapshot().bound, Some(Bound::Paused));
        drop(first.await);
        assert!(between(start.elapsed(), 1000, 1250), "the retry goes right after the pause: {:?}", start.elapsed());
        let resumed = Instant::now();
        drop(l.acquire(Lane::Control, 0).await);
        assert!(between(resumed.elapsed(), 624, 626), "then one start per 1/1.6 s: {:?}", resumed.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn after_a_pause_starts_resume_at_the_cut_rate_not_in_a_burst() {
        let l = Limiter::new("p", Limits { burst: 4, ..limits(100, 4.0) }).unwrap();
        l.on_rate_limited(Some(Duration::from_secs(10)));
        let mut grants = Vec::new();
        for _ in 0..4 {
            drop(l.acquire(Lane::Bulk, 0).await);
            grants.push(Instant::now());
        }
        for pair in grants.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(between(gap, 312, 313), "one start per 1/3.2 s after the pause: {gap:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn without_retry_after_the_pause_stays_at_default_and_a_success_resets_it() {
        let l = Limiter::new("p", Limits { default_pause_secs: 1.0, ..limits(10, 2.0) }).unwrap();
        for _ in 0..4 {
            l.on_rate_limited(None);
            let paused = l.snapshot().paused_ms;
            assert!((1000..=1250).contains(&paused), "a 429 pause is short and bounded: {paused}");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        l.on_success();
        l.on_rate_limited(None);
        assert!(l.snapshot().paused_ms <= 1250, "an accepted start ends the run");
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_retry_after_pauses_at_most_the_cap() {
        let l = Limiter::new("p", limits(1, 10.0)).unwrap();
        l.on_rate_limited(Some(Duration::from_secs(3600)));
        let paused = Duration::from_millis(l.snapshot().paused_ms);
        assert!(paused >= MAX_PAUSE && paused <= MAX_PAUSE + MAX_JITTER, "{paused:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_concurrency_429_settles_briefly_without_cutting_the_rate() {
        let l = Limiter::new("p", limits(4, 10.0)).unwrap();
        drop(l.acquire(Lane::Bulk, 0).await);
        l.on_rate_limit_error(&ProviderError::Status {
            status: 429,
            message: "Temporarily limited to 1 request at a time".into(),
            retry_after: Some(Duration::from_secs(10)),
        });
        let s = l.snapshot();
        assert_eq!((s.rps, s.rate_limited), (10.0, 1), "concurrency is not the start rate");
        assert!(
            between(
                Duration::from_millis(s.paused_ms),
                100,
                100 + u64::try_from(MAX_JITTER.as_millis()).unwrap_or(u64::MAX)
            ),
            "{}",
            s.paused_ms
        );
        assert_eq!(s.last_cut, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_concurrency_429_lowers_the_cap_to_the_stated_limit_and_serializes() {
        let l = Limiter::new("vela", limits(4, 10.0)).unwrap();
        let held = l.acquire(Lane::Bulk, 0).await;
        l.on_rate_limit_error(&ProviderError::Status {
            status: 429,
            message: "Temporarily limited to 1 request at a time (Chat and API) due to high 24-hour usage \
                      (account_concurrency)"
                .into(),
            retry_after: Some(Duration::from_secs(10)),
        });
        assert_eq!(l.effective_concurrency(), 1, "the stated cap replaces the configured one");
        // The settle pause passes; the second request still waits behind the held permit.
        tokio::time::advance(Duration::from_millis(400)).await;
        let mut second = Box::pin(l.acquire(Lane::Bulk, 0));
        assert!(ready(second.as_mut()).await.is_none(), "the lowered cap serializes requests");
        drop(held);
        let second = ready(second.as_mut()).await.expect("the second request starts once the first is released");
        drop(second);
        let t = l.telemetry();
        assert_eq!((t.effective_concurrency, t.max_concurrency), (1, 4));
        assert_eq!((t.rate_limited_15m, t.concurrency_limited_15m), (1, 1));
        assert_eq!(l.snapshot().rps, 10.0, "concurrency is not the start rate");
    }

    #[tokio::test(start_paused = true)]
    async fn a_concurrency_429_without_a_number_lowers_the_cap_one_step() {
        let l = Limiter::new("p", limits(4, 10.0)).unwrap();
        for expected in [3, 2, 1, 1] {
            l.on_concurrency_limited();
            assert_eq!(l.effective_concurrency(), expected);
        }
        // A reservation never takes the last permit from everyone at the collapsed cap.
        let reserved = Limiter::new("p", Limits { reserve_for_control: 1, ..limits(2, 10.0) }).unwrap();
        reserved.on_concurrency_limited_with_limit(Some(1));
        tokio::time::advance(Duration::from_millis(400)).await;
        let first = ready(Box::pin(reserved.acquire(Lane::Bulk, 0))).await;
        assert!(first.is_some(), "bulk still gets the single permit at an effective cap of 1");
        drop(first);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reduced_concurrency_cap_recovers_one_step_after_a_quiet_spell() {
        let l = Limiter::new("p", limits(2, 10.0)).unwrap();
        l.on_concurrency_limited_with_limit(Some(1));
        assert_eq!(l.effective_concurrency(), 1);
        tokio::time::advance(Duration::from_secs(31)).await;
        l.on_success();
        l.on_success();
        assert_eq!(l.effective_concurrency(), 1, "not before enough accepted starts");
        l.on_success();
        assert_eq!(l.effective_concurrency(), 2, "restored after a quiet spell and three accepted starts");
    }

    /// Seen live: from one hour to the next a provider let 15 requests of an account run at once.
    #[tokio::test(start_paused = true)]
    async fn a_stated_cap_is_held_and_not_undercut() {
        let l = Limiter::new("p", Limits { burst: 64, ..limits(64, 10.0) }).unwrap();
        let mut held = Vec::new();
        for _ in 0..18 {
            held.push(l.acquire(Lane::Bulk, 0).await);
        }
        let refused = ProviderError::Status {
            status: 429,
            message:
                "This account already has 15 requests running, the most it can have at once. (rate_limit_exceeded)"
                    .into(),
            retry_after: None,
        };
        for _ in 0..3 {
            held.pop();
            l.on_rate_limit_error(&refused);
        }
        assert_eq!(l.effective_concurrency(), 15, "three refusals of one moment are one");
        assert_eq!(l.snapshot().rps, 10.0, "it is not the start rate");

        // Later somebody else has one of the places, for a while.
        tokio::time::advance(Duration::from_secs(10)).await;
        held.pop();
        l.on_rate_limit_error(&refused);
        assert_eq!(l.effective_concurrency(), 14);
        tokio::time::advance(CONCURRENCY_RETURN_QUIET).await;
        (0..3).for_each(|_| l.on_success());
        assert_eq!(l.effective_concurrency(), 15, "back at the stated cap soon");
        tokio::time::advance(CONCURRENCY_RETURN_QUIET).await;
        (0..3).for_each(|_| l.on_success());
        assert_eq!(l.effective_concurrency(), 15, "past it only after a longer quiet spell");
        tokio::time::advance(CONCURRENCY_RECOVER_QUIET).await;
        l.on_success();
        assert_eq!(l.effective_concurrency(), 16, "a limit that was raised is found out");
    }

    /// Seen live: with a line of a minute and more, audits waited as long as everything else.
    #[tokio::test(start_paused = true)]
    async fn what_is_urgent_goes_first_in_a_line_of_minutes_too() {
        let l = Limiter::new("p", Limits { max_rps: 0.5, ..limits(100, 0.5) }).unwrap();
        drop(l.acquire(Lane::Bulk, 0).await);
        let ask = |rank: u32| {
            let l = Arc::clone(&l);
            tokio::spawn(crate::at_rank(rank, async move {
                let asked = Instant::now();
                drop(l.acquire(Lane::Bulk, 0).await);
                asked.elapsed()
            }))
        };
        let builders: Vec<_> = (0..90).map(|_| ask(2)).collect();
        tokio::time::sleep(Duration::from_secs(100)).await;
        let audit = ask(0).await.unwrap();
        assert!(audit <= Duration::from_secs(4), "{audit:?}");
        builders.iter().for_each(tokio::task::JoinHandle::abort);
    }

    #[tokio::test(start_paused = true)]
    async fn telemetry_counts_limit_kinds_and_prunes_old_events() {
        let l = Limiter::new("vela", limits(4, 10.0)).unwrap();
        l.on_rate_limit_error(&ProviderError::Status {
            status: 429,
            message: "1 request at a time".into(),
            retry_after: None,
        });
        l.on_rate_limit_error(&ProviderError::Status {
            status: 429,
            message: "out of quota".into(),
            retry_after: Some(Duration::from_secs(3600)),
        });
        l.on_rate_limit_error(&ProviderError::Status {
            status: 529,
            message: "overloaded".into(),
            retry_after: Some(Duration::from_secs(1)),
        });
        l.on_rate_limit_error(&ProviderError::Status {
            status: 429,
            message: "rate_limit_exceeded".into(),
            retry_after: Some(Duration::from_secs(1)),
        });
        let t = l.telemetry();
        assert_eq!(
            (t.rate_limited_15m, t.concurrency_limited_15m, t.quota_limited_15m, t.overloaded_15m),
            (4, 1, 1, 1)
        );
        assert!(t.last_limit_ago_ms.is_some());
        tokio::time::advance(Duration::from_secs(15 * 60 + 1)).await;
        let t = l.telemetry();
        assert_eq!(
            (t.rate_limited_15m, t.concurrency_limited_15m, t.quota_limited_15m, t.overloaded_15m),
            (0, 0, 0, 0)
        );
        assert_eq!(t.last_limit_ago_ms, None);
    }

    #[tokio::test(start_paused = true)]
    async fn an_out_of_quota_429_is_counted_but_does_not_pause_the_shared_account() {
        let l = Limiter::new("p", limits(4, 10.0)).unwrap();
        l.on_rate_limit_error(&ProviderError::Status {
            status: 429,
            message: "Rate limit reached (rate_limit_exceeded)".into(),
            retry_after: Some(Duration::from_secs(3600)),
        });
        let s = l.snapshot();
        assert_eq!((s.rps, s.rate_limited, s.paused_ms), (10.0, 1, 0), "other keys may still serve");
    }

    #[tokio::test(start_paused = true)]
    async fn the_start_wait_counts_the_queue_and_a_pause() {
        // One start every two seconds, one at once.
        let l = Limiter::new("p", Limits { max_rps: 0.5, burst: 1, ..Limits::default() }).unwrap();
        let wait = |lane| l.start_wait(lane).as_secs_f64();
        assert_eq!(l.start_wait(Lane::Bulk), Duration::ZERO, "a full bucket starts at once");
        let _running = l.acquire(Lane::Bulk, 0).await;
        assert!((wait(Lane::Bulk) - 2.0).abs() < 0.01, "an empty bucket: {}", wait(Lane::Bulk));
        let mut queued = Box::pin(l.acquire(Lane::Bulk, 0));
        assert!(ready(queued.as_mut()).await.is_none());
        assert!((wait(Lane::Bulk) - 4.0).abs() < 0.01, "the queued request goes first: {}", wait(Lane::Bulk));
        assert!((wait(Lane::Control) - 2.0).abs() < 0.01, "the control lane passes it: {}", wait(Lane::Control));
        // The estimate holds: the queued request starts when it said it would.
        let asked = Instant::now();
        let _second = queued.await;
        assert!(between(asked.elapsed(), 1990, 2010), "{:?}", asked.elapsed());
        // A pause ends in one start at once; the wait is the rest of the pause.
        l.on_rate_limited(Some(Duration::from_secs(5)));
        let paused = l.start_wait(Lane::Bulk);
        assert!(between(paused, 5000, 5250), "{paused:?}");
        assert_eq!(paused.as_millis(), u128::from(l.snapshot().paused_ms));
    }

    #[tokio::test(start_paused = true)]
    async fn a_providers_max_pause_caps_a_long_retry_after() {
        let l = Limiter::new("p", Limits { max_pause_secs: 1.0, ..limits(1, 10.0) }).unwrap();
        l.on_rate_limited(Some(Duration::from_secs(24)));
        let paused = Duration::from_millis(l.snapshot().paused_ms);
        assert!(paused >= Duration::from_secs(1) && paused <= Duration::from_millis(1250), "{paused:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_rate_recovers_within_seconds_with_the_defaults() {
        let l = Limiter::new("p", Limits::default()).unwrap();
        l.on_rate_limited(Some(Duration::from_secs(1)));
        assert_eq!(l.snapshot().rps, 1.6);
        tokio::time::sleep(Duration::from_millis(2900)).await;
        l.on_success();
        assert_eq!(l.snapshot().rps, 1.6, "not before 3 s of quiet");
        tokio::time::sleep(Duration::from_millis(100)).await;
        l.on_success();
        assert!((l.snapshot().rps - 1.8).abs() < 1e-9);
        l.on_success();
        assert!((l.snapshot().rps - 1.8).abs() < 1e-9, "one step per 1.5 s");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        l.on_success();
        assert_eq!(l.snapshot().rps, 2.0, "back at max_rps 4.5 s after the 429");
        tokio::time::sleep(Duration::from_secs(10)).await;
        l.on_success();
        assert_eq!(l.snapshot().rps, 2.0, "never above max_rps");
    }

    /// Lets `agents` ask for one start after the other, for `secs`, at a provider that takes `pace`
    /// starts in any second and refuses the others. Returns the starts it took and refused in the
    /// second half of that time.
    async fn taken_and_refused(limits: Limits, pace: usize, agents: usize, secs: u64) -> (usize, usize) {
        let l = Limiter::new("p", limits).unwrap();
        let begun = Instant::now();
        let taken = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let refused = Arc::new(Mutex::new(0));
        let half = Duration::from_secs(secs / 2);
        let work = (0..agents).map(|_| {
            let (l, taken, refused) = (Arc::clone(&l), Arc::clone(&taken), Arc::clone(&refused));
            async move {
                loop {
                    let permit = l.acquire(Lane::Bulk, 0).await;
                    let now = Instant::now();
                    let lately = |at: &&Instant| now.saturating_duration_since(**at) < Duration::from_secs(1);
                    let full = {
                        let mut taken = taken.lock().unwrap();
                        let full = taken.iter().rev().take_while(lately).count() >= pace;
                        if !full {
                            taken.push(now);
                        }
                        full
                    };
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    if full {
                        if begun.elapsed() > half {
                            *refused.lock().unwrap() += 1;
                        }
                        drop(permit);
                        l.on_rate_limited(Some(Duration::from_secs(1)));
                        continue;
                    }
                    l.on_success();
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        });
        let work = futures::future::join_all(work);
        assert!(tokio::time::timeout(Duration::from_secs(secs), work).await.is_err());
        let taken = taken.lock().unwrap().iter().filter(|at| **at - begun > half).count();
        let refused = *refused.lock().unwrap();
        (taken, refused)
    }

    #[tokio::test(start_paused = true)]
    async fn the_rate_stays_just_below_a_pace_it_has_run_into() {
        // The provider takes 3 a second, the settings allow 6: running into it every few seconds
        // would cost a pause each time.
        let limits = Limits { max_rps: 6.0, ..Limits::default() };
        let (taken, refused) = taken_and_refused(limits, 3, 25, 1200).await;
        assert!(taken > 1500, "{taken} of the 1800 starts there were in 10 minutes");
        assert!(refused < 40, "{refused} refused");
    }

    #[tokio::test(start_paused = true)]
    async fn the_rate_climbs_past_the_setting_while_requests_wait_and_none_is_refused() {
        let held = Limits { max_rps: 2.0, ..Limits::default() };
        let (taken, _) = taken_and_refused(held.clone(), 4, 30, 600).await;
        assert!((590..=601).contains(&taken), "without `climb_rps` the setting is the most: {taken}");
        let (taken, refused) = taken_and_refused(Limits { climb_rps: 8.0, ..held.clone() }, 4, 30, 1800).await;
        assert!(taken > 3000, "{taken} of the 3600 starts there were in 15 minutes");
        assert!(refused < 60, "{refused} refused");

        // Nobody waits: accepted starts say nothing about a higher rate.
        let l = Limiter::new("p", Limits { climb_rps: 8.0, ..held }).unwrap();
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_secs(20)).await;
            drop(l.acquire(Lane::Bulk, 0).await);
            l.on_success();
        }
        assert_eq!((l.snapshot().rps, l.snapshot().max_rps), (2.0, 2.0));
    }

    #[tokio::test(start_paused = true)]
    async fn urgent_requests_start_first_in_their_projects_line_and_none_is_starved() {
        let l = Limiter::new("p", Limits { max_rps: 1.0, ..limits(100, 1.0) }).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        drop(l.acquire(Lane::Bulk, 0).await);
        let ask = |project: &str, rank: u32, name: &'static str| {
            let (l, log) = (Arc::clone(&l), Arc::clone(&log));
            tokio::spawn(crate::on_share(
                Share::new(project.to_owned(), 1.0),
                crate::at_rank(rank, async move {
                    drop(l.acquire(Lane::Bulk, 0).await);
                    log.lock().unwrap().push(name);
                }),
            ))
        };
        let wait_at =
            |rank| crate::with_share(Share::new("a", 1.0), || crate::with_rank(rank, || l.start_wait(Lane::Bulk)));
        let mut asked = vec![ask("a", 2, "a-builder"), ask("a", 2, "a-builder"), ask("b", 3, "b-improves")];
        assert!(ready(std::future::pending::<()>()).await.is_none());
        assert!(wait_at(0) < wait_at(2), "{:?} {:?}", wait_at(0), wait_at(2));
        asked.push(ask("a", 0, "a-audit"));
        for request in asked {
            request.await.unwrap();
        }
        // The other project keeps its turn, however little its request matters.
        let order = std::mem::take(&mut *log.lock().unwrap());
        assert_eq!(
            order.iter().position(|n| *n == "a-audit"),
            order.iter().position(|n| n.starts_with("a-")),
            "{order:?}"
        );
        assert!(order.iter().take(2).any(|n| *n == "b-improves"), "{order:?}");

        // A line of ever new audits passes one that improves things only for so long.
        let start = Instant::now();
        let improves = ask("a", 3, "a-improves");
        let audits: Vec<_> = (0..200)
            .map(|n| {
                let (l, at) = (Arc::clone(&l), start + Duration::from_millis(900 * n));
                tokio::spawn(crate::on_share(
                    Share::new("a", 1.0),
                    crate::at_rank(0, async move {
                        tokio::time::sleep_until(at).await;
                        drop(l.acquire(Lane::Bulk, 0).await);
                    }),
                ))
            })
            .collect();
        improves.await.unwrap();
        assert!(start.elapsed() < FIRST_AGE + RANK_AGE, "{:?}", start.elapsed());
        audits.iter().for_each(tokio::task::JoinHandle::abort);
    }

    #[tokio::test(start_paused = true)]
    async fn the_rate_never_drops_below_the_floor() {
        let l = Limiter::new("p", Limits { min_rps: 1.0, ..limits(10, 4.0) }).unwrap();
        let mut rates = Vec::new();
        for _ in 0..12 {
            l.on_rate_limited(Some(Duration::ZERO));
            rates.push(l.snapshot().rps);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert!(rates.windows(2).all(|w| w[1] <= w[0]) && rates.iter().all(|r| *r >= 1.0), "{rates:?}");
        assert_eq!(rates.last(), Some(&1.0));
    }

    #[tokio::test(start_paused = true)]
    async fn the_token_budget_reserves_and_settles() {
        // 600 tokens a minute = 10 a second.
        let l = Limiter::new("p", Limits { max_tpm: 600, ..limits(10, 100.0) }).unwrap();
        let mut p = l.acquire(Lane::Bulk, 500).await;
        p.record_tokens(100); // used far less than reserved: 400 come back
        drop(p);
        assert!((l.snapshot().tpm_available - 500.0).abs() < 1.0);
        let _q = l.acquire(Lane::Bulk, 500).await;
        let start = Instant::now();
        let mut r = Box::pin(l.acquire(Lane::Bulk, 300));
        assert!(ready(r.as_mut()).await.is_none());
        assert_eq!(l.snapshot().bound, Some(Bound::Tokens), "the head's own estimate is checked");
        drop(r.await); // 0 left: waits ~30 s for 300
        assert!(between(start.elapsed(), 29_000, 31_000), "{:?}", start.elapsed());
        assert_eq!(l.snapshot().tokens_used, 100 + 300);
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_refund_never_lifts_the_budget_above_its_cap() {
        let l = Limiter::new("p", Limits { max_tpm: 600, ..limits(10, 100.0) }).unwrap();
        let mut p = l.acquire(Lane::Bulk, 600).await;
        tokio::time::sleep(Duration::from_secs(120)).await; // the budget refills meanwhile
        p.record_tokens(0);
        drop(p);
        assert_eq!(l.snapshot().tpm_available, 600.0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_estimate_above_the_whole_budget_waits_for_a_full_bucket() {
        let l = Limiter::new("p", Limits { max_tpm: 600, ..limits(10, 100.0) }).unwrap();
        drop(l.acquire(Lane::Bulk, 300).await);
        let start = Instant::now();
        drop(l.acquire(Lane::Bulk, 10_000).await);
        assert!(between(start.elapsed(), 29_000, 31_000), "{:?}", start.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_blocked_head_does_not_stall_a_smaller_request_behind_it() {
        let l = Limiter::new("p", Limits { max_tpm: 600, ..limits(10, 100.0) }).unwrap();
        let _held = l.acquire(Lane::Bulk, 500).await; // 100 tokens left
        let mut large = Box::pin(l.acquire(Lane::Bulk, 500));
        assert!(ready(large.as_mut()).await.is_none());
        assert_eq!(l.snapshot().bound, Some(Bound::Tokens));
        let mut small = Box::pin(l.acquire(Lane::Bulk, 100));
        assert!(ready(small.as_mut()).await.is_some(), "the smaller request starts while the head waits");
        assert!(ready(large.as_mut()).await.is_none(), "the head still waits for its own estimate");
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_head_reserves_its_turn_once_its_wait_is_due() {
        let l = Limiter::new("p", Limits { max_tpm: 600, ..limits(10, 100.0) }).unwrap();
        let _held = l.acquire(Lane::Bulk, 500).await; // 100 tokens left
        let mut large = Box::pin(l.acquire(Lane::Bulk, 500));
        assert!(ready(large.as_mut()).await.is_none());
        drop(l.acquire(Lane::Bulk, 100).await); // the remaining tokens go to a smaller request
        assert!(l.snapshot().tpm_available < 1.0);

        // The head's original wait was 40 s; the smaller request used the 100 tokens it would
        // have been relying on, so after 40 s it still needs 100 more. It is now overdue and
        // later requests wait behind it instead of bypassing it again.
        tokio::time::advance(Duration::from_secs(40)).await;
        let mut later = Box::pin(l.acquire(Lane::Bulk, 100));
        assert!(ready(later.as_mut()).await.is_none(), "an overdue head is not bypassed");
        tokio::time::advance(Duration::from_secs(10)).await;
        let granted = ready(large.as_mut()).await;
        assert!(granted.is_some(), "the head gets its turn once its budget is there");
        assert!(ready(later.as_mut()).await.is_none(), "the later request waits for the head's tokens");
    }

    #[tokio::test(start_paused = true)]
    async fn a_control_head_blocked_on_its_own_tokens_does_not_stall_a_smaller_bulk() {
        let l = Limiter::new("p", Limits { max_tpm: 600, ..limits(10, 100.0) }).unwrap();
        let _held = l.acquire(Lane::Bulk, 500).await; // 100 tokens left
        let mut control = Box::pin(l.acquire(Lane::Control, 500));
        assert!(ready(control.as_mut()).await.is_none());
        let mut bulk = Box::pin(l.acquire(Lane::Bulk, 100));
        assert!(
            ready(bulk.as_mut()).await.is_some(),
            "the control lane is checked first, but cannot hold the budget idle"
        );
        assert!(ready(control.as_mut()).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_waiter_does_not_block_the_queue() {
        let l = Limiter::new("p", limits(1, 100.0)).unwrap();
        let held = l.acquire(Lane::Bulk, 0).await;
        let mut first = Box::pin(l.acquire(Lane::Bulk, 0));
        assert!(ready(first.as_mut()).await.is_none());
        let mut second = Box::pin(l.acquire(Lane::Bulk, 0));
        assert!(ready(second.as_mut()).await.is_none());
        assert_eq!(l.snapshot().queued_bulk, 2);
        drop(first);
        drop(held);
        assert!(ready(second.as_mut()).await.is_some());
        assert_eq!(l.snapshot().queued_bulk, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_rate_increase_wakes_a_waiter_early() {
        let l = Limiter::new(
            "p",
            Limits {
                min_rps: 0.1,
                decrease_factor: 0.1,
                increase_step: 9.9,
                recover_after_secs: 0.0,
                increase_every_secs: 0.0,
                ..limits(10, 10.0)
            },
        )
        .unwrap();
        l.on_rate_limited(Some(Duration::ZERO)); // 10 -> 1
        tokio::time::sleep(PACE_WITHIN).await;
        l.on_rate_limited(Some(Duration::ZERO)); // 1 -> 0.1
        tokio::time::sleep(Duration::from_secs(2)).await;
        drop(l.acquire(Lane::Bulk, 0).await);
        let start = Instant::now();
        let mut next = Box::pin(l.acquire(Lane::Bulk, 0));
        assert!(ready(next.as_mut()).await.is_none());
        l.on_success(); // back to 10 starts a second: the token is due in a tenth of a second
        next.await;
        assert!(start.elapsed() < Duration::from_millis(150), "{:?}", start.elapsed());
    }

    /// Queues a request of `project` that notes its name in `log` when it starts.
    fn queue(
        l: &Arc<Limiter>,
        project: &Share,
        lane: Lane,
        log: &Arc<Mutex<Vec<String>>>,
    ) -> tokio::task::JoinHandle<()> {
        let (l, project, log) = (Arc::clone(l), project.clone(), Arc::clone(log));
        tokio::spawn(crate::on_share(project.clone(), async move {
            drop(l.acquire(lane, 0).await);
            log.lock().unwrap().push(project.name().to_string());
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_line_of_one_project_does_not_hold_up_the_few_of_another() {
        let l = Limiter::new("p", limits(100, 2.0)).unwrap();
        let (many, few) = (Share::new("many", 1.0), Share::new("few", 1.0));
        let log = Arc::new(Mutex::new(Vec::new()));
        drop(l.acquire(Lane::Bulk, 0).await); // the burst of 2 is half gone
        let mut waiting: Vec<_> = (0..60).map(|_| queue(&l, &many, Lane::Bulk, &log)).collect();
        assert!(ready(std::future::pending::<()>()).await.is_none());
        let wait_of = |project: &Share| crate::with_share(project.clone(), || l.start_wait(Lane::Bulk));
        assert!(wait_of(&many) > Duration::from_secs(29), "behind its own line: {:?}", wait_of(&many));
        assert!(wait_of(&few) < Duration::from_secs(1), "not behind the line of another: {:?}", wait_of(&few));

        let start = Instant::now();
        let late: Vec<_> = (0..4).map(|_| queue(&l, &few, Lane::Bulk, &log)).collect();
        for request in late {
            request.await.unwrap();
        }
        assert!(start.elapsed() < Duration::from_millis(4_100), "8 turns at 2 a second: {:?}", start.elapsed());
        for request in waiting.drain(..) {
            request.await.unwrap();
        }
        // The rate is the account's: 64 starts take as long as they would for one project.
        assert!(between(start.elapsed(), 31_000, 32_100), "{:?}", start.elapsed());
        assert!(l.lock().turns.is_empty(), "nothing is kept once nobody waits");
    }

    #[tokio::test(start_paused = true)]
    async fn a_heavier_project_starts_more_often_and_the_control_lane_still_goes_first() {
        let l = Limiter::new("p", Limits { burst: 1, ..limits(100, 2.0) }).unwrap();
        let (heavy, light) = (Share::new("heavy", 3.0), Share::new("light", 1.0));
        let log = Arc::new(Mutex::new(Vec::new()));
        drop(l.acquire(Lane::Bulk, 0).await);
        let mut requests = Vec::new();
        for _ in 0..12 {
            requests.push(queue(&l, &light, Lane::Bulk, &log));
            requests.push(queue(&l, &heavy, Lane::Bulk, &log));
        }
        assert!(ready(std::future::pending::<()>()).await.is_none());
        let control = Share::new("control", 1.0);
        requests.push(queue(&l, &control, Lane::Control, &log));
        for request in requests {
            request.await.unwrap();
        }
        let log = log.lock().unwrap();
        assert_eq!(log[0], "control");
        assert_eq!(log[1..13].iter().filter(|p| *p == "heavy").count(), 9, "three of four: {log:?}");
        assert_eq!(log.len(), 25, "and what one leaves the other gets");
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_that_leaves_the_queue_leaves_no_turn_behind() {
        let l = Limiter::new("p", Limits { burst: 1, ..limits(100, 2.0) }).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        drop(l.acquire(Lane::Bulk, 0).await);
        let gone: Vec<_> = (0..5).map(|_| queue(&l, &Share::new("gone", 1.0), Lane::Bulk, &log)).collect();
        let stays: Vec<_> = (0..2).map(|_| queue(&l, &Share::new("stays", 1.0), Lane::Bulk, &log)).collect();
        assert!(ready(std::future::pending::<()>()).await.is_none());
        let start = Instant::now();
        for request in gone {
            request.abort();
        }
        for request in stays {
            request.await.unwrap();
        }
        assert!(start.elapsed() < Duration::from_millis(1_001), "{:?}", start.elapsed());
        assert_eq!(*log.lock().unwrap(), ["stays", "stays"]);
        assert_eq!(l.snapshot().queued_bulk, 0);
        assert!(l.lock().turns.is_empty());
    }

    #[test]
    fn permits_and_limiters_debug_without_internals() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
        rt.block_on(async {
            let l = Limiter::new("main", Limits::default()).unwrap();
            assert!(format!("{l:?}").contains("main"));
            assert_eq!(l.account(), "main");
            let p = l.acquire(Lane::Control, 7).await;
            assert!(format!("{p:?}").contains("est: 7"));
        });
    }
}
