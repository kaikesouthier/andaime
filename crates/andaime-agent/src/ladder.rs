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
    /// The answer had run for long, in thoughts or in what it wrote, when it broke off.
    LongLost,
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
            Self::LongLost => "long answer broke off",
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
    /// After a long answer that broke off: a short one.
    Shorter,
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
            Self::Shorter => {
                "Your last answer ran for very long and broke off before it was complete, so all of it is lost. Keep \
                 this one short: think briefly, choose the next small step and take it with a tool call. Write a \
                 large file in several parts. You can think on once you have the result."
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
            BadKind::LongLost => self.retry(self.ordinary_wait(), jitter, false, Some(Nudge::Shorter), false),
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
#[path = "ladder_tests.rs"]
mod tests;
