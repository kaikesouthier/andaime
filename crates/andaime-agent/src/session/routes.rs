//! Which model takes the next turn: the routes of a role, those that failed lately, and the way around them.

mod plan;

pub(super) use plan::PlannedRoute;

use super::Session;
use super::attempt::takes;
use crate::breaker::{Breaker, BreakerOutcome};
use crate::ladder::{BadKind, Route};
use crate::scheduler::Scheduler;
use andaime_core::ToolSpec;
use andaime_provider::{MAX_RETRY_PAUSE, Provider, ProviderError};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// A route that just failed this turn loses to a healthy route, but the failure is only a
/// within-turn signal: it expires on the next turn.
const ROUTE_FAILURE_TURNS: u32 = 1;
/// The longest a model-limit or out-of-quota refusal holds a route back; it matches the ladder's
/// default longest model wait and is refreshed if the limit persists.
pub(super) const MAX_ROUTE_COOLDOWN: Duration = Duration::from_secs(120);
/// The wait assumed for a model-scoped limit that named none, or whose named wait was too short.
pub(super) const DEFAULT_MODEL_WAIT: Duration = Duration::from_secs(20);

/// A route that just hit a concurrency limit is cooled down briefly so another route is tried.
const CONCURRENCY_ROUTE_COOLDOWN: Duration = Duration::from_secs(5);

/// One model an agent can use: the provider (already behind its account's limiter), the
/// account's scheduler pool, and the provider's circuit breaker.
#[derive(Clone)]
pub struct ModelRoute {
    pub provider: Arc<dyn Provider>,
    pub model: String,
    pub scheduler: Arc<Scheduler>,
    pub breaker: Arc<Breaker>,
    /// Whether the model accepts image content parts. A request with an image is never sent to
    /// a route with `accepts_images = false`.
    pub accepts_images: bool,
    /// The model's context window, in tokens.
    pub context_window: u32,
    /// The answer size asked for.
    pub max_tokens: u32,
}

impl ModelRoute {
    /// Whether a request with `tools` on this route carries stored assistant reasoning on the
    /// wire: its provider passes reasoning back and tools are offered, as the client sends it.
    #[must_use]
    pub(crate) fn replays_reasoning(&self, tools: &[ToolSpec]) -> bool {
        andaime_provider::replays_reasoning(self.provider.sends_reasoning(), tools)
    }

    /// What a prompt calibration belongs to: this route and whether it puts stored reasoning on
    /// the wire, since reasoning bytes count only then and so size the prompt differently.
    pub(super) fn counted_key(&self) -> (RouteKey, bool) {
        (route_key(self), self.provider.sends_reasoning())
    }
}

impl std::fmt::Debug for ModelRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelRoute")
            .field("provider", &self.provider.id())
            .field("model", &self.model)
            .field("accepts_images", &self.accepts_images)
            .field("context_window", &self.context_window)
            .finish()
    }
}

/// The agent's model, the one to use while it is over its usage limit, and the rescue model.
/// `pool` holds more routes for the main route, in order of preference: those with the main model
/// share its load, the others take what the ones before them cannot.
#[derive(Clone, Debug)]
pub struct Routes {
    pub main: ModelRoute,
    pub fallback: Option<ModelRoute>,
    pub rescue: Option<ModelRoute>,
    pub pool: Vec<ModelRoute>,
}

impl Routes {
    fn get(&self, route: Route) -> &ModelRoute {
        match route {
            Route::Main => &self.main,
            Route::Fallback => self.fallback.as_ref().unwrap_or(&self.main),
            Route::Rescue => self.rescue.as_ref().unwrap_or(&self.main),
        }
    }

    /// The primary route for compaction sizing: among main and pool routes, the one with the
    /// largest context window that accepts the content (images when `needs_images`), else main.
    fn primary_for(&self, needs_images: bool) -> &ModelRoute {
        let mut best = &self.main;
        let mut best_ok = !needs_images || self.main.accepts_images;
        for route in &self.pool {
            let ok = !needs_images || route.accepts_images;
            if (ok && !best_ok) || (ok == best_ok && route.context_window > best.context_window) {
                best = route;
                best_ok = ok;
            }
        }
        best
    }

    /// The effective context window of the pool for compaction, in tokens.
    #[must_use]
    pub fn effective_context_window(&self, needs_images: bool) -> u32 {
        self.primary_for(needs_images).context_window
    }

    /// The effective answer size paired with [`effective_context_window`](Self::effective_context_window).
    #[must_use]
    pub fn effective_max_tokens(&self, needs_images: bool) -> u32 {
        self.primary_for(needs_images).max_tokens
    }
}

pub(crate) type RouteKey = (String, String);

/// A route's failures in one turn.
#[derive(Clone, Copy, Debug)]
pub(super) struct RouteFailure {
    count: u32,
    turn: u32,
}

pub(crate) fn route_key(route: &ModelRoute) -> RouteKey {
    (route.provider.id().to_owned(), route.model.clone())
}

/// Adds a failure to a route's per-turn counter, resetting a stale entry instead of reviving its
/// old count.
fn bump_failure(failure: &mut RouteFailure, turn: u32) {
    if turn.saturating_sub(failure.turn) >= ROUTE_FAILURE_TURNS {
        failure.count = 1;
    } else {
        failure.count = failure.count.saturating_add(1);
    }
    failure.turn = turn;
}

/// How a failed start counts for the provider breaker: rate limits, model limits, route-down
/// refusals and non-fault 4xx outcomes are neutral; transport/5xx/empty failures are faults.
pub(super) fn breaker_outcome_for_start(error: &ProviderError, kind: BadKind) -> BreakerOutcome {
    if matches!(error, ProviderError::Cancelled)
        || error.is_rate_limited()
        || error.is_model_limited()
        || error.is_route_unavailable()
    {
        return BreakerOutcome::Neutral;
    }
    if kind.is_provider_fault() { BreakerOutcome::Fault } else { BreakerOutcome::Neutral }
}

/// Whether a stream broke off for a reason that says nothing about the provider's health: a rate
/// limit, or the end of the run that asked. Other runs read the same breaker.
pub(super) fn is_nobodys_fault(error: &ProviderError) -> bool {
    error.is_rate_limited() || matches!(error, ProviderError::Cancelled)
}

/// Whether another route may start the request that failed here with `error`.
pub(super) fn may_go_elsewhere(error: &ProviderError, kind: BadKind) -> bool {
    !matches!(error, ProviderError::Cancelled) && (error.may_fail_over() || kind == BadKind::Overflow)
}

/// The route-scoped cooldown a start refusal asks for: a model-scoped limit until its retry
/// time, a concurrency limit for a short spell (so another route is preferred), or a long
/// out-of-quota rate limit, all capped to the ladder's longest model wait.
pub(super) fn route_cooldown(error: &ProviderError) -> Option<Duration> {
    if error.is_model_limited() {
        Some(error.retry_after().unwrap_or(DEFAULT_MODEL_WAIT).min(MAX_ROUTE_COOLDOWN))
    } else if error.is_concurrency_limited() {
        Some(
            error
                .retry_after()
                .unwrap_or(CONCURRENCY_ROUTE_COOLDOWN)
                .max(CONCURRENCY_ROUTE_COOLDOWN)
                .min(MAX_ROUTE_COOLDOWN),
        )
    } else if error.is_rate_limited() && error.retry_after().is_some_and(|wait| wait > MAX_RETRY_PAUSE) {
        Some(error.retry_after().unwrap_or_default().min(MAX_ROUTE_COOLDOWN))
    } else {
        None
    }
}

impl Session {
    /// Makes the fallback the session's model, for good: the main model is unavailable. Pool
    /// routes configured alongside the main route are kept: another provider's route may still
    /// answer. Sticky and this turn's failure state are reset for the new primary.
    pub(super) fn move_to_fallback(&mut self) {
        let Some(fallback) = self.routes.fallback.take() else { return };
        tracing::warn!(
            agent = %self.spec.agent,
            from = %self.routes.main.model,
            to = %fallback.model,
            "the model is unavailable: the session moves to its fallback"
        );
        self.routes.main = fallback;
        self.moved = true;
        self.sticky = None;
        self.route_failures.clear();
    }

    fn route_usable(&self, route: &ModelRoute) -> bool {
        !self.unusable.contains(&route_key(route))
    }

    pub(super) fn fallback_usable(&self) -> bool {
        self.routes.fallback.as_ref().is_some_and(|r| self.route_usable(r))
    }

    pub(super) fn rescue_usable(&self) -> bool {
        self.routes.rescue.as_ref().is_some_and(|r| self.route_usable(r))
    }

    /// Whether the main route or any pool route can still be tried.
    pub(super) fn main_usable(&self) -> bool {
        self.route_usable(&self.routes.main) || self.routes.pool.iter().any(|r| self.route_usable(r))
    }

    /// The stable candidate list for a route kind: main plus the pool for `Main`, the single
    /// fallback/rescue route otherwise. Routes that proved unusable this session are left out.
    fn candidate_routes(&self, kind: Route) -> Vec<ModelRoute> {
        let mut routes = match kind {
            Route::Main => {
                let mut routes = Vec::with_capacity(1 + self.routes.pool.len());
                routes.push(self.routes.main.clone());
                routes.extend(self.routes.pool.iter().cloned());
                routes
            }
            Route::Fallback | Route::Rescue => vec![self.routes.get(kind).clone()],
        };
        routes.retain(|route| self.route_usable(route));
        routes
    }

    /// The routes a compaction summary may use: main and pool, then the fallback and rescue
    /// routes when they are usable, deduplicated.
    pub(super) fn summary_candidates(&self) -> Vec<ModelRoute> {
        let mut routes = Vec::new();
        let mut seen = HashSet::new();
        let ordered = std::iter::once(&self.routes.main)
            .chain(self.routes.pool.iter())
            .chain(self.routes.fallback.iter())
            .chain(self.routes.rescue.iter());
        for route in ordered {
            if !self.route_usable(route) {
                continue;
            }
            let key = route_key(route);
            if seen.insert(key) {
                routes.push(route.clone());
            }
        }
        routes
    }

    /// This turn's failures on `key`; failures from earlier turns are expired.
    pub(super) fn recent_failures(&self, key: &RouteKey) -> u32 {
        self.route_failures.get(key).map_or(0, |failure| {
            if self.turns.saturating_sub(failure.turn) < ROUTE_FAILURE_TURNS { failure.count } else { 0 }
        })
    }

    pub(super) fn note_route_failure(&mut self, key: &RouteKey) {
        let turn = self.turns;
        let failure = self.route_failures.entry(key.clone()).or_insert(RouteFailure { count: 0, turn });
        bump_failure(failure, turn);
        if self.sticky.as_ref() == Some(key) {
            self.sticky = None;
        }
    }

    pub(super) fn note_route_success(&mut self, key: &RouteKey) {
        self.route_failures.remove(key);
    }

    /// Holds a request that did not start against its route, unless the run that asked for it ended.
    pub(super) fn note_failed_start(
        &mut self,
        route: &ModelRoute,
        key: &RouteKey,
        error: &ProviderError,
        kind: BadKind,
    ) {
        if error.is_route_unavailable() {
            self.unusable.insert(key.clone());
        }
        if !matches!(error, ProviderError::Cancelled) {
            self.note_route_failure(key);
        }
        // Rate limits, model limits, route refusals and 4xx answers are not provider
        // health faults; only real failures count for the breaker.
        route.breaker.record_outcome(breaker_outcome_for_start(error, kind));
    }

    /// The route answered: it is well, and the next request goes there too.
    pub(super) fn note_answer(&mut self, route: &ModelRoute, key: &RouteKey) {
        route.breaker.record_outcome(BreakerOutcome::Success);
        self.note_route_success(key);
        self.sticky = Some(key.clone());
    }

    /// Holds a bad answer against its route, as far as it was the route's fault or shows that the next
    /// request would fare no better there.
    pub(super) fn note_bad_answer(&mut self, route: &ModelRoute, key: &RouteKey, kind: BadKind, nobodys_fault: bool) {
        let is_fault = kind.is_provider_fault() && !nobodys_fault;
        route.breaker.record_outcome(if is_fault { BreakerOutcome::Fault } else { BreakerOutcome::Neutral });
        if kind == BadKind::Unavailable {
            self.unusable.insert(key.clone());
        }
        if kind.is_provider_fault()
            || nobodys_fault
            || matches!(kind, BadKind::Refused | BadKind::Overflow | BadKind::ModelLimited | BadKind::Unavailable)
        {
            self.note_route_failure(key);
        }
    }

    /// How long a model limit holds the route `key` back: what the server asked, the first time
    /// in a turn. When it refuses again after that wait, the wait it names is too short, and the
    /// route is held back for at least the usual one, for every session.
    pub(super) fn model_wait(&mut self, key: &RouteKey, asked: Duration) -> Duration {
        let first = self.model_limited.insert(key.clone());
        if first { asked } else { asked.max(DEFAULT_MODEL_WAIT) }.min(MAX_ROUTE_COOLDOWN)
    }

    /// The selection penalty of a route flagged after repeated lazy or cut-off turns: another
    /// eligible route wins while one exists, without making the flagged route unusable outright.
    pub(super) fn route_penalty(&self, key: &RouteKey) -> u32 {
        let lazy = if self.lazy_flagged.contains(key) { 100 } else { 0 };
        let truncated = if self.truncated_flagged.contains(key) { 50 } else { 0 };
        lazy + truncated
    }

    /// Counts one lazy or cut-off bad attempt on `key` for the session-wide streak.
    pub(super) fn bump_quality_streak(&mut self, lazy: bool, key: &RouteKey) -> u32 {
        let map = if lazy { &mut self.lazy_streaks } else { &mut self.truncated_streaks };
        let n = map.entry(key.clone()).or_insert(0);
        *n = n.saturating_add(1);
        *n
    }

    pub(super) fn flag_route(&mut self, lazy: bool, key: &RouteKey) {
        if lazy {
            self.lazy_flagged.insert(key.clone());
        } else {
            self.truncated_flagged.insert(key.clone());
        }
    }

    /// The route compaction should size by: among usable routes that accept the content, prefer
    /// ones that are not blocked, then those a turn starts on (main and pool) over the fallback
    /// and the rescue route, then the one that takes the most. Falls back to main.
    pub(super) fn compaction_route(&self, needs_images: bool) -> &ModelRoute {
        let first = std::iter::once(&self.routes.main).chain(self.routes.pool.iter()).map(|route| (true, route));
        let later = self.routes.fallback.iter().chain(self.routes.rescue.iter()).map(|route| (false, route));
        first
            .chain(later)
            .filter(|(_, route)| self.route_usable(route) && (!needs_images || route.accepts_images))
            .max_by_key(|(first, route)| (route.breaker.blocked_for().is_zero(), *first, takes(route)))
            .map_or(&self.routes.main, |(_, route)| route)
    }
}

#[cfg(test)]
#[path = "routes_tests.rs"]
mod tests;
