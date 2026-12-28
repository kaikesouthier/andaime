//! The recovery ladder: what to do after a bad turn.
//!
//! A bad turn is thrown away and redone; the conversation only ever holds good turns. The ladder
//! decides how to redo it: the same request again, the same request with a tool call required,
//! a reminder, a fallback model, a compaction, one rescue turn on another model, and finally
//! parking the agent with its state kept. A model over its usage limit is waited for once when
//! it named a short wait, else the turn moves to the fallback. A model that is unavailable (its
//! paid account's budget is spent) moves the turn to the fallback at once, or parks it: no wait
//! would help. It is a pure state machine, one per turn: the caller supplies the jitter, so every
//! decision can be tested.

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// A model limit that ends within this is waited for before the turn moves to the fallback: that
/// model may be many times slower.
const SHORT_MODEL_WAIT: Duration = Duration::from_secs(10);

/// What was wrong with an attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BadKind {
    /// The request failed before any output, after the limiter's own retries.
    Failed,
    /// The provider refused the request itself (a 4xx other than a rate limit).
    Refused,
    /// The prompt is longer than the model's context window.
    Overflow,
    /// The provider gave the model only a part of the prompt ([`Reach`](crate::Reach)).
    Cut,
    /// The stream broke after output had started.
    Dropped,
    /// The model finished without text or a tool call.
    Empty,
    /// The model wrote text but called no tool ("I'm ready, shall I start?").
    Lazy,
    /// The provider stopped the answer with its content filter.
    Filtered,
    /// The answer hit the output token limit.
    Truncated,
    /// The answer ran on far past any useful length (a repetition loop).
    Runaway,
    /// The model's shared usage limit is reached for now.
    ModelLimited,
    /// The model may not be used now: its paid account's daily budget is spent.
    Unavailable,
}

impl BadKind {
    /// Whether it says something about the provider's health, for the circuit breaker. A lazy
    /// or cut-off answer is the model's habit, not an outage; a content-filter stop, a refused
    /// request, a model limit and a spent budget are likewise not provider faults.
    #[must_use]
    pub fn is_provider_fault(self) -> bool {
        matches!(self, Self::Failed | Self::Dropped | Self::Empty)
    }

    /// Words for the panel: "1 dropped stream".
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Failed => "failed request",
            Self::Refused => "refused request",
            Self::Overflow => "context overflow",
            Self::Cut => "model given only part of the prompt",
            Self::Dropped => "dropped stream",
            Self::Empty => "empty reply",
            Self::Lazy => "asked instead of acting",
            Self::Filtered => "blocked by the content filter",
            Self::Truncated => "cut off by the output limit",
            Self::Runaway => "runaway reply",
            Self::ModelLimited => "model over its usage limit",
            Self::Unavailable => "model unavailable",
        }
    }
}

/// Which model a retry goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// The agent's own model.
    Main,
    /// The cluster's fallback model, for while the main one is over its usage limit.
    Fallback,
    /// The rescue model: one turn, when everything else failed.
    Rescue,
}

/// A fixed reminder added to a retried request (and not kept in the conversation).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Nudge {
    /// After a lazy turn: act now.
    Continue,
    /// After a cut-off turn: smaller steps.
    SmallerSteps,
}

impl Nudge {
    /// The reminder's text.
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            Self::Continue => {
                "Continue: act now with a tool call. Do not ask for permission or confirmation, and do not \
                 describe what you are about to do; do it. When the task is complete, call `finish`."
            }
            Self::SmallerSteps => {
                "Your last answer was cut off by the output token limit, so it was discarded. Work in smaller \
                 steps: write large files in several parts, and make one change per tool call."
            }
        }
    }
}

/// How to redo a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retry {
    /// How long to wait first.
    pub wait: Duration,
    pub route: Route,
    /// Send `tool_choice: required`.
    pub force_tool: bool,
    pub nudge: Option<Nudge>,
    /// Allow a larger answer.
    pub more_tokens: bool,
}

/// What the ladder says to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Retry(Retry),
    /// Compact the live turns, then try again on the main model.
    Compact,
    /// Stop: the agent is paused with its state kept and its task goes back to the queue.
    Park,
}

/// How hard the ladder tries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LadderConfig {
    /// Bad attempts in a row before climbing to compaction, rescue and parking.
    pub max_retries: u32,
    /// Content-filter stops in a row that go straight to the rescue model.
    pub filter_streak: u32,
    /// The longest wait between ordinary retries, in seconds.
    pub max_wait_secs: u32,
    /// The longest wait for a model over its usage limit when there is no fallback, in seconds.
    pub max_model_wait_secs: u32,
}

impl Default for LadderConfig {
    fn default() -> Self {
        Self { max_retries: 5, filter_streak: 3, max_wait_secs: 5, max_model_wait_secs: 120 }
    }
}

/// The ladder for one turn. Start a new one for every turn.
#[derive(Clone, Debug)]
pub struct Ladder {
    cfg: LadderConfig,
    has_fallback: bool,
    has_rescue: bool,
    attempts: u32,
    lazy: u32,
    filter_streak: u32,
    /// Whether this turn waited out a model limit already.
    waited_for_model: bool,
    route: Route,
    compacted: bool,
    rescued: bool,
    parked: bool,
}

impl Ladder {
    #[must_use]
    pub fn new(cfg: LadderConfig, has_fallback: bool, has_rescue: bool) -> Self {
        Self {
            cfg,
            has_fallback,
            has_rescue,
            attempts: 0,
            lazy: 0,
            filter_streak: 0,
            waited_for_model: false,
            route: Route::Main,
            compacted: false,
            rescued: false,
            parked: false,
        }
    }

    /// Updates which other routes the session still has. A session drops a route that turned
    /// out unavailable (its budget spent, its key refused) mid-turn, so the ladder must know
    /// that a fallback or rescue route is no longer an option.
    pub fn set_routes(&mut self, has_fallback: bool, has_rescue: bool) {
        self.has_fallback = has_fallback;
        self.has_rescue = has_rescue;
    }

    /// Bad attempts so far.
    #[must_use]
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// The most attempts a turn can take before it parks: the retries, then one after a
    /// compaction, one on the rescue model, and the one that parks.
    #[must_use]
    pub fn bound(cfg: LadderConfig) -> u32 {
        cfg.max_retries.saturating_add(3)
    }

    /// The next step after a bad attempt. `retry_after` is what a model-limited reply asked
    /// for; `jitter` is added to every wait (the caller draws it, at most 250 ms).
    pub fn on_bad(&mut self, kind: BadKind, retry_after: Option<Duration>, jitter: Duration) -> Step {
        if self.parked {
            return Step::Park;
        }
        self.attempts = self.attempts.saturating_add(1);
        if kind == BadKind::Filtered {
            self.filter_streak = self.filter_streak.saturating_add(1);
        } else {
            self.filter_streak = 0;
        }
        // A rescue turn that failed is the end.
        if self.route == Route::Rescue {
            return self.park();
        }
        let exhausted = self.attempts > self.cfg.max_retries;
        match kind {
            _ if exhausted => self.climb(jitter),
            BadKind::Filtered if self.filter_streak >= self.cfg.filter_streak => self.rescue_or_park(jitter),
            BadKind::Overflow | BadKind::Refused => self.climb(jitter),
            BadKind::ModelLimited => {
                let asked = retry_after.unwrap_or(Duration::from_secs(20));
                let brief = asked <= SHORT_MODEL_WAIT && !self.waited_for_model;
                if self.has_fallback && self.route != Route::Fallback && !brief {
                    self.route = Route::Fallback;
                    self.retry(Duration::ZERO, jitter, false, None, false)
                } else {
                    self.waited_for_model = true;
                    let wait = asked.min(Duration::from_secs(u64::from(self.cfg.max_model_wait_secs)));
                    self.retry(wait, jitter, false, None, false)
                }
            }
            // Waiting does not bring the model back today: the fallback, else the rescue route
            // (which may be on another provider), else stop. The refusal was local, so there is
            // no load to spread out with jitter.
            BadKind::Unavailable => {
                if self.has_fallback && self.route == Route::Main {
                    self.route = Route::Fallback;
                    self.retry(Duration::ZERO, Duration::ZERO, false, None, false)
                } else {
                    self.rescue_or_park(jitter)
                }
            }
            BadKind::Lazy => {
                self.lazy = self.lazy.saturating_add(1);
                let nudge = (self.lazy >= 2).then_some(Nudge::Continue);
                self.retry(self.ordinary_wait(), jitter, true, nudge, false)
            }
            BadKind::Truncated => self.retry(self.ordinary_wait(), jitter, false, Some(Nudge::SmallerSteps), true),
            BadKind::Failed => {
                // A failure that named a wait (an out-of-quota 429, a 503 with Retry-After) waits
                // it, bounded like a model limit; the limiter handles shorter account pauses.
                let wait = retry_after.map_or(self.ordinary_wait(), |asked| {
                    asked.min(Duration::from_secs(u64::from(self.cfg.max_model_wait_secs)))
                });
                self.retry(wait, jitter, false, None, false)
            }
            // The route's reach is known now, so the same turn goes out shorter.
            BadKind::Cut | BadKind::Dropped | BadKind::Empty | BadKind::Filtered | BadKind::Runaway => {
                self.retry(self.ordinary_wait(), jitter, false, None, false)
            }
        }
    }

    /// The first retry goes at once, then one more second per attempt, up to the cap: the
    /// limiter already paces every start, so long waits would only idle the agent.
    fn ordinary_wait(&self) -> Duration {
        let secs = self.attempts.saturating_sub(1).min(self.cfg.max_wait_secs);
        Duration::from_secs(u64::from(secs))
    }

    fn retry(
        &self,
        wait: Duration,
        jitter: Duration,
        force_tool: bool,
        nudge: Option<Nudge>,
        more_tokens: bool,
    ) -> Step {
        Step::Retry(Retry { wait: wait.saturating_add(jitter), route: self.route, force_tool, nudge, more_tokens })
    }

    /// Compaction first, then rescue, then park: for a turn out of retries, and for a request
    /// the provider refuses, which a shorter history may fix.
    fn climb(&mut self, jitter: Duration) -> Step {
        if self.compacted { self.rescue_or_park(jitter) } else { self.compact() }
    }

    fn compact(&mut self) -> Step {
        self.compacted = true;
        self.route = Route::Main;
        Step::Compact
    }

    fn rescue_or_park(&mut self, jitter: Duration) -> Step {
        if self.has_rescue && !self.rescued {
            self.rescued = true;
            self.route = Route::Rescue;
            self.retry(Duration::ZERO, jitter, true, Some(Nudge::Continue), false)
        } else {
            self.park()
        }
    }

    fn park(&mut self) -> Step {
        self.parked = true;
        Step::Park
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const J: Duration = Duration::from_millis(100);

    fn ladder() -> Ladder {
        Ladder::new(LadderConfig::default(), true, true)
    }

    fn retry(step: Step) -> Retry {
        match step {
            Step::Retry(r) => r,
            other => panic!("expected a retry, got {other:?}"),
        }
    }

    #[test]
    fn a_dropped_stream_is_retried_at_once_then_a_little_later() {
        let mut l = ladder();
        let first = retry(l.on_bad(BadKind::Dropped, None, J));
        assert_eq!(first, Retry { wait: J, route: Route::Main, force_tool: false, nudge: None, more_tokens: false });
        let second = retry(l.on_bad(BadKind::Empty, None, J));
        assert_eq!(second.wait, Duration::from_secs(1) + J);
    }

    #[test]
    fn a_lazy_turn_is_retried_with_a_tool_call_required_then_a_reminder() {
        let mut l = ladder();
        let first = retry(l.on_bad(BadKind::Lazy, None, J));
        assert!(first.force_tool);
        assert_eq!(first.nudge, None, "the first retry keeps the request identical but for tool_choice");
        let second = retry(l.on_bad(BadKind::Lazy, None, J));
        assert!(second.force_tool);
        assert_eq!(second.nudge, Some(Nudge::Continue));
    }

    #[test]
    fn a_cut_off_turn_asks_for_smaller_steps_and_more_room() {
        let r = retry(ladder().on_bad(BadKind::Truncated, None, J));
        assert_eq!(r.nudge, Some(Nudge::SmallerSteps));
        assert!(r.more_tokens);
    }

    #[test]
    fn a_model_limit_moves_to_the_fallback_model_at_once() {
        let mut l = ladder();
        let r = retry(l.on_bad(BadKind::ModelLimited, Some(Duration::from_secs(30)), J));
        assert_eq!((r.route, r.wait), (Route::Fallback, J));
        // Later retries stay on the fallback.
        assert_eq!(retry(l.on_bad(BadKind::Dropped, None, J)).route, Route::Fallback);
        // The fallback over its limit too: wait what it asked, capped.
        let r = retry(l.on_bad(BadKind::ModelLimited, Some(Duration::from_secs(600)), J));
        assert_eq!(r.wait, Duration::from_secs(120) + J);
    }

    #[test]
    fn a_short_model_limit_is_waited_out_once_before_the_fallback() {
        let mut l = ladder();
        let r = retry(l.on_bad(BadKind::ModelLimited, Some(Duration::from_secs(5)), J));
        assert_eq!((r.route, r.wait), (Route::Main, Duration::from_secs(5) + J), "the main model is back soon");
        let r = retry(l.on_bad(BadKind::ModelLimited, Some(Duration::from_secs(5)), J));
        assert_eq!((r.route, r.wait), (Route::Fallback, J), "limited again: the fallback");
        // Just over ten seconds, or no wait named: the fallback at once.
        for asked in [Some(Duration::from_secs(11)), None] {
            let r = retry(ladder().on_bad(BadKind::ModelLimited, asked, J));
            assert_eq!((r.route, r.wait), (Route::Fallback, J), "{asked:?}");
        }
    }

    #[test]
    fn without_a_fallback_a_model_limit_waits_what_it_asked() {
        let mut l = Ladder::new(LadderConfig::default(), false, true);
        let r = retry(l.on_bad(BadKind::ModelLimited, Some(Duration::from_secs(25)), J));
        assert_eq!((r.route, r.wait), (Route::Main, Duration::from_secs(25) + J));
    }

    #[test]
    fn an_unavailable_model_moves_to_the_fallback_then_the_rescue_then_parks() {
        let mut l = ladder();
        let r = retry(l.on_bad(BadKind::Unavailable, None, J));
        assert_eq!((r.route, r.wait, r.force_tool, r.nudge), (Route::Fallback, Duration::ZERO, false, None));
        let r = retry(l.on_bad(BadKind::Unavailable, None, J));
        assert_eq!(r.route, Route::Rescue, "the fallback unavailable too: try the rescue route");
        assert_eq!(l.on_bad(BadKind::Unavailable, None, J), Step::Park, "a rescue that is unavailable parks");
        // Without a fallback, an independent rescue route is still tried; without one, park.
        let mut l = Ladder::new(LadderConfig::default(), false, true);
        assert_eq!(retry(l.on_bad(BadKind::Unavailable, None, J)).route, Route::Rescue);
        let mut l = Ladder::new(LadderConfig::default(), false, false);
        assert_eq!(l.on_bad(BadKind::Unavailable, None, J), Step::Park);
        assert_eq!(l.attempts(), 1);
        assert!(!BadKind::Unavailable.is_provider_fault(), "a spent budget is not an outage");
    }

    #[test]
    fn a_failed_turn_honors_the_wait_its_error_named_up_to_the_cap() {
        let mut l = ladder();
        let r = retry(l.on_bad(BadKind::Failed, Some(Duration::from_secs(3)), J));
        assert_eq!((r.route, r.wait), (Route::Main, Duration::from_secs(3) + J));
        let r = retry(l.on_bad(BadKind::Failed, Some(Duration::from_secs(3600)), J));
        assert_eq!(r.wait, Duration::from_secs(120) + J, "never beyond max_model_wait_secs");
    }

    #[test]
    fn three_filter_stops_in_a_row_go_to_the_rescue_model() {
        let mut l = ladder();
        retry(l.on_bad(BadKind::Filtered, None, J));
        retry(l.on_bad(BadKind::Filtered, None, J));
        let r = retry(l.on_bad(BadKind::Filtered, None, J));
        assert_eq!(r.route, Route::Rescue);
        assert!(r.force_tool);
        assert_eq!(l.on_bad(BadKind::Filtered, None, J), Step::Park, "a failed rescue parks");
    }

    #[test]
    fn a_filter_streak_is_broken_by_another_failure() {
        let mut l = ladder();
        retry(l.on_bad(BadKind::Filtered, None, J));
        retry(l.on_bad(BadKind::Filtered, None, J));
        retry(l.on_bad(BadKind::Dropped, None, J));
        assert_eq!(retry(l.on_bad(BadKind::Filtered, None, J)).route, Route::Main);
    }

    #[test]
    fn an_overflow_compacts_once_then_rescues_then_parks() {
        let mut l = ladder();
        assert_eq!(l.on_bad(BadKind::Overflow, None, J), Step::Compact);
        assert_eq!(retry(l.on_bad(BadKind::Overflow, None, J)).route, Route::Rescue);
        assert_eq!(l.on_bad(BadKind::Overflow, None, J), Step::Park);
    }

    #[test]
    fn out_of_retries_it_climbs_compact_rescue_park() {
        let mut l = ladder();
        for _ in 0..5 {
            assert_eq!(retry(l.on_bad(BadKind::Dropped, None, J)).route, Route::Main);
        }
        assert_eq!(l.on_bad(BadKind::Dropped, None, J), Step::Compact);
        assert_eq!(retry(l.on_bad(BadKind::Dropped, None, J)).route, Route::Rescue);
        assert_eq!(l.on_bad(BadKind::Dropped, None, J), Step::Park);
        assert_eq!(l.on_bad(BadKind::Dropped, None, J), Step::Park, "parked stays parked");
    }

    #[test]
    fn without_a_rescue_model_it_parks_after_compacting() {
        let mut l = Ladder::new(LadderConfig { max_retries: 1, ..LadderConfig::default() }, false, false);
        retry(l.on_bad(BadKind::Empty, None, J));
        assert_eq!(l.on_bad(BadKind::Empty, None, J), Step::Compact);
        assert_eq!(l.on_bad(BadKind::Empty, None, J), Step::Park);
    }

    #[test]
    fn only_provider_faults_count_for_the_breaker() {
        assert!(BadKind::Failed.is_provider_fault());
        assert!(BadKind::Dropped.is_provider_fault());
        assert!(BadKind::Empty.is_provider_fault());
        assert!(!BadKind::Refused.is_provider_fault());
        assert!(!BadKind::Filtered.is_provider_fault(), "a content filter stop is not an outage");
        assert!(!BadKind::ModelLimited.is_provider_fault());
        assert!(!BadKind::Unavailable.is_provider_fault());
        assert!(!BadKind::Lazy.is_provider_fault());
        assert!(!BadKind::Truncated.is_provider_fault());
    }

    fn kind() -> impl Strategy<Value = BadKind> {
        prop_oneof![
            Just(BadKind::Failed),
            Just(BadKind::Refused),
            Just(BadKind::Overflow),
            Just(BadKind::Dropped),
            Just(BadKind::Empty),
            Just(BadKind::Lazy),
            Just(BadKind::Filtered),
            Just(BadKind::Truncated),
            Just(BadKind::Runaway),
            Just(BadKind::ModelLimited),
            Just(BadKind::Unavailable),
        ]
    }

    proptest! {
        /// Whatever goes wrong, a turn parks within the bound; it compacts and rescues at most
        /// once each; no wait is longer than the caps allow.
        #[test]
        fn every_turn_ends(
            kinds in prop::collection::vec(kind(), 1..40),
            max_retries in 0u32..8,
            fallback: bool,
            rescue: bool,
            jitter_ms in 0u64..=250,
        ) {
            let cfg = LadderConfig { max_retries, ..LadderConfig::default() };
            let mut l = Ladder::new(cfg, fallback, rescue);
            let jitter = Duration::from_millis(jitter_ms);
            let (mut compacts, mut rescues, mut parked_at) = (0, 0, None);
            for (i, k) in kinds.iter().cycle().take(64).enumerate() {
                match l.on_bad(*k, Some(Duration::from_secs(1000)), jitter) {
                    Step::Compact => compacts += 1,
                    Step::Park => { parked_at.get_or_insert(i); }
                    Step::Retry(r) => {
                        prop_assert!(parked_at.is_none(), "a retry after parking");
                        if r.route == Route::Rescue { rescues += 1; }
                        if r.route == Route::Fallback { prop_assert!(fallback); }
                        let cap = Duration::from_secs(u64::from(cfg.max_model_wait_secs.max(cfg.max_wait_secs)));
                        prop_assert!(r.wait <= cap + jitter);
                    }
                }
            }
            prop_assert!(compacts <= 1);
            prop_assert!(rescues <= 1);
            prop_assert!(rescue || rescues == 0);
            let parked = parked_at.expect("64 bad attempts must park");
            prop_assert!(u32::try_from(parked).unwrap() < Ladder::bound(cfg));
        }
    }
}
