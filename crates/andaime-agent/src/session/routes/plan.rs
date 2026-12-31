//! The order in which the routes of a request are tried: those that can take it, the best one first.

use super::{ModelRoute, route_key};
use crate::ladder::{Retry, Route};
use crate::routing::{self, Outlook};
use crate::scheduler::{Priority, SchedulerSnapshot};
use crate::session::Session;
use crate::session::request::request_needs_images;
use crate::{pictures, reach};
use andaime_core::ChatRequest;
use andaime_provider::{ProviderError, ProviderLoad, estimate_text_tokens, with_rank};
use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// The global round-robin cursor per candidate route set, so newly created sessions do not all
/// stampede the same idle route in the same instant.
static ROUTE_CURSORS: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();

fn global_cursor(route_set: &str, total: usize) -> usize {
    let total = total.max(1);
    ROUTE_CURSORS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(route_set)
        .copied()
        .unwrap_or(0)
        % total
}

fn advance_global_cursor(route_set: &str, total: usize, next: usize) {
    let total = total.max(1);
    ROUTE_CURSORS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(route_set.to_owned(), next % total);
}

/// One candidate route a request may use, with its stable position in the candidate list.
#[derive(Clone)]
pub(in crate::session) struct PlannedRoute {
    index: usize,
    pub(in crate::session) route: ModelRoute,
    pub(in crate::session) max_tokens: u32,
}

/// What a request asks of the route that takes it.
struct Need<'a> {
    session: &'a Session,
    template: &'a ChatRequest,
    retry: &'a Retry,
    /// The room its answer may have; what the route gives a turn when none is said.
    answer: Option<&'a RangeInclusive<u32>>,
    /// Whether a person attached a picture.
    images: bool,
    /// Tokens that the tools' pictures add on a route that shows them.
    shown: u64,
}

/// Why a route cannot take a request.
enum Unfit {
    /// It takes no pictures.
    Blind,
    /// Nothing is left to shorten, and it still is more than these bytes, the most the route gives its
    /// model whole.
    OutOfReach { bytes: usize, limit: usize },
    /// Prompt and answer need more tokens than its context window has.
    Window { needed: u64, window: u64 },
}

/// The turn of the round robin among all candidates, and who asks.
struct Asking {
    cursor: usize,
    total: usize,
    priority: Priority,
    use_sticky: bool,
}

/// How much a route has to do, in requests.
struct Crowd {
    /// Those at the provider or waiting for it.
    active: u64,
    /// How many it takes at once.
    capacity: u64,
    /// The answers that must end before the provider has room for one more, per request it takes at once.
    rounds: f64,
}

impl Crowd {
    fn of(line: &SchedulerSnapshot, load: &ProviderLoad) -> Self {
        // A request takes its stream before it queues at the limiter, so the scheduler
        // counts the ones queued there too. Take the larger count, never their sum.
        let at_provider = load.in_use.saturating_add(load.queued);
        let waiting = u64::try_from(line.waiting.len()).unwrap_or(u64::MAX);
        let capacity = if load.capacity == 0 { line.total } else { line.total.min(load.capacity) };
        // The provider can be full before this scheduler is: others use it too, and it
        // allows less at once after a refusal.
        let rounds = if load.capacity > 0 && at_provider >= load.capacity {
            f64::from(at_provider - load.capacity + 1) / f64::from(load.capacity)
        } else {
            0.0
        };
        Self {
            active: u64::from(line.in_use.max(at_provider)).saturating_add(waiting),
            capacity: u64::from(capacity.max(1)),
            rounds,
        }
    }
}

impl Session {
    /// The eligible routes for `kind`, ordered best first for failover. A route is eligible
    /// only when it accepts images (if a person attached any) and the prompt plus its answer fits
    /// its context window. When none is eligible the error says why, before anything is sent.
    /// A tool's pictures do not exclude a route, since their lines stand for them, but as long as
    /// no model has seen them the routes that can come first.
    pub(in crate::session) fn plan_route(
        &self,
        kind: Route,
        template: &ChatRequest,
        retry: &Retry,
        answer: Option<&RangeInclusive<u32>>,
        use_sticky: bool,
    ) -> Result<Vec<PlannedRoute>, ProviderError> {
        let candidates = self.candidate_routes(kind);
        self.plan_routes_from(candidates, template, retry, answer, use_sticky)
    }

    pub(in crate::session) fn plan_routes_from(
        &self,
        candidates: Vec<ModelRoute>,
        template: &ChatRequest,
        retry: &Retry,
        answer: Option<&RangeInclusive<u32>>,
        use_sticky: bool,
    ) -> Result<Vec<PlannedRoute>, ProviderError> {
        if candidates.is_empty() {
            return Err(ProviderError::Unavailable("every route for this session is unavailable".into()));
        }
        let total = candidates.len();
        let route_set: String =
            candidates.iter().map(|r| format!("{}/{}", r.provider.id(), r.model)).collect::<Vec<_>>().join("|");
        let eligible = eligible(candidates, &self.need(template, retry, answer))?;
        let asking =
            Asking { cursor: global_cursor(&route_set, total), total, priority: self.ticket().priority, use_sticky };
        let outlooks: Vec<Outlook> = eligible.iter().map(|planned| self.outlook(planned, &asking)).collect();
        let mut planned: Vec<PlannedRoute> =
            routing::order(&outlooks).into_iter().filter_map(|at| eligible.get(at)).cloned().collect();
        if pictures::unseen(&template.messages) {
            // A stable sort: the order holds within each half. A route that is resting does not
            // hold up the turn for the sake of its eyes.
            planned.sort_by_key(|p| !(p.route.accepts_images && p.route.breaker.blocked_for().is_zero()));
        }
        if let Some(first) = planned.first() {
            advance_global_cursor(&route_set, total, (first.index + 1) % total);
        }
        Ok(planned)
    }

    fn need<'a>(
        &'a self,
        template: &'a ChatRequest,
        retry: &'a Retry,
        answer: Option<&'a RangeInclusive<u32>>,
    ) -> Need<'a> {
        Need {
            session: self,
            template,
            retry,
            answer,
            images: request_needs_images(template),
            shown: pictures::tokens(&template.messages),
        }
    }

    /// What is known of the route, for the order.
    fn outlook(&self, planned: &PlannedRoute, asking: &Asking) -> Outlook {
        let PlannedRoute { index, route, .. } = planned;
        let line = route.scheduler.snapshot();
        let load = with_rank(asking.priority.rank(), || route.provider.load());
        let breaker = route.breaker.snapshot();
        let crowd = Crowd::of(&line, &load);
        let key = route_key(route);
        Outlook {
            // The candidates come in the owner's order.
            rank: if route.model == self.routes.main.model { 0 } else { index + 1 },
            blocked: route.breaker.blocked_for(),
            paused: Duration::from_millis(load.paused_ms),
            failures: self.recent_failures(&key).saturating_add(self.route_penalty(&key)),
            start_wait: Duration::from_millis(load.start_wait_ms),
            rounds: route.scheduler.rounds_ahead(asking.priority).max(crowd.rounds),
            pace: route.provider.pace(&route.model),
            load_permille: crowd.active.saturating_mul(1000) / crowd.capacity,
            active: crowd.active,
            health_permille: if breaker.turns == 0 {
                0
            } else {
                u64::from(breaker.bad).saturating_mul(1000) / u64::from(breaker.turns)
            },
            requests: load.requests,
            rr: (index + asking.total - asking.cursor) % asking.total,
            sticky: asking.use_sticky && self.sticky.as_ref() == Some(&key),
        }
    }
}

impl Need<'_> {
    /// The answer size to ask `route` for, if it can take the request.
    fn fits(&self, route: &ModelRoute) -> Result<u32, Unfit> {
        if self.images && !route.accepts_images {
            return Err(Unfit::Blind);
        }
        let mut prompt = self.session.prompt_tokens(self.template, route);
        if let Some(limit) = route.breaker.reach().limit() {
            if Session::messages_for(self.template, route).is_none() {
                let bytes = reach::text_bytes(self.template, route.replays_reasoning(&self.template.tools));
                return Err(Unfit::OutOfReach { bytes, limit });
            }
            prompt = prompt.min(estimate_text_tokens(limit));
        }
        let window = u64::from(route.context_window);
        let prompt = prompt.saturating_add(if route.accepts_images { self.shown } else { 0 });
        let max_tokens = match self.answer {
            Some(room) => {
                let left = u32::try_from(window.saturating_sub(prompt)).unwrap_or(u32::MAX);
                left.clamp(*room.start(), *room.end())
            }
            None => Session::output_tokens(route, self.retry),
        };
        let needed = prompt.saturating_add(u64::from(max_tokens));
        if needed > window { Err(Unfit::Window { needed, window }) } else { Ok(max_tokens) }
    }

    /// What to say when no route can take the request, for the reasons in `unfit`.
    fn unmet(&self, unfit: &[Unfit]) -> ProviderError {
        if unfit.iter().all(|why| matches!(why, Unfit::Blind)) {
            return ProviderError::Capability(
                "no route for this role accepts images (set accepts_images = true on a provider)".into(),
            );
        }
        let windows = unfit.iter().filter_map(|why| match why {
            Unfit::Window { needed, window } => Some((*needed, *window)),
            _ => None,
        });
        if let Some((min_needed, max_window)) = windows.reduce(|a, b| (a.0.min(b.0), a.1.max(b.1))) {
            return ProviderError::ContextWindow(format!(
                "needs about {min_needed} tokens with room for the answer; the largest eligible context window is \
                 {max_window}"
            ));
        }
        let out_of_reach = unfit.iter().filter_map(|why| match why {
            Unfit::OutOfReach { bytes, limit } => Some((*bytes, *limit)),
            _ => None,
        });
        if let Some((bytes, limit)) = out_of_reach.max_by_key(|(_, limit)| *limit) {
            return ProviderError::ContextWindow(format!(
                "{bytes} characters without anything left to shorten; the most a route gives its model whole is {limit}"
            ));
        }
        ProviderError::Capability("no route can serve this request".into())
    }
}

/// The candidates that can take what is needed, in their order. When there is none the error says why.
fn eligible(candidates: Vec<ModelRoute>, need: &Need<'_>) -> Result<Vec<PlannedRoute>, ProviderError> {
    let (mut eligible, mut unfit) = (Vec::new(), Vec::new());
    for (index, route) in candidates.into_iter().enumerate() {
        match need.fits(&route) {
            Ok(max_tokens) => eligible.push(PlannedRoute { index, route, max_tokens }),
            Err(why) => unfit.push(why),
        }
    }
    if eligible.is_empty() { Err(need.unmet(&unfit)) } else { Ok(eligible) }
}
