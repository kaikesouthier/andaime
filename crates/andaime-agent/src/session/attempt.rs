//! One try of a turn on one route, from its stream to an answer that is good or bad.

mod answer;

use super::outside::{Activity, Streaming};
use super::request::Asked;
use super::routes::{ModelRoute, PlannedRoute, route_key};
use super::{Ctl, Session, start};
use crate::breaker::Admit;
use crate::ladder::{BadKind, Retry, Route};
use crate::reply;
use crate::reply::{Bad, Reply};
use crate::scheduler::Stream;
use crate::slots::{Left, SchedulerSlots};
use andaime_core::ChatRequest;
use andaime_provider::{EventStream, ProviderError, SlotSource, estimate_prompt_tokens_for, estimate_text_tokens};
use std::collections::VecDeque;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

/// What came of trying one route.
enum Tried {
    /// An answer, with the model it is from, or a bad turn: the attempt is over.
    Ended(Result<(Reply, String), Bad>),
    /// The session was aborted, or stopped before the request went out.
    Stopped,
    /// The next route is tried, with the stream that was found free there, if one was.
    Next(Option<Stream>),
}

impl Session {
    /// One attempt on the route kind: capability/context eligibility, the order of the pool
    /// ([`routing`]), failover across eligible routes on a start failure another route may not
    /// have, the breaker, a stream from the scheduler, the request. `None` when the session was aborted, or
    /// stopped before the request went out (nothing paid is lost then; once it is out, a stop
    /// waits for the answer).
    pub(super) async fn attempt(
        &mut self,
        kind: Route,
        retry: &Retry,
        ctl: &Ctl,
        use_sticky: bool,
    ) -> Option<Result<(Reply, String), Bad>> {
        if ctl.stop.is_cancelled() || ctl.abort.is_cancelled() {
            return None;
        }
        if let Some(gate) = &ctl.gate
            && !gate.wait(&ctl.stop, &ctl.abort).await
        {
            return None;
        }
        let template = self.base_request(retry);
        let planned = self.plan_route(kind, &template, retry, None, use_sticky);
        self.journal.activity(Activity::Queued).await;
        let mut planned = match planned {
            Ok(planned) => VecDeque::from(planned),
            Err(error) => return Some(Err(reply::classify_start(&error))),
        };
        // The stream of the route it comes to from another one's line.
        let mut found: Option<Stream> = None;
        while let Some(candidate) = planned.pop_front() {
            match self.try_route(candidate, &template, found.take(), &mut planned, ctl).await {
                Tried::Ended(outcome) => return Some(outcome),
                Tried::Stopped => return None,
                Tried::Next(stream) => found = stream,
            }
        }
        let error = ProviderError::ContextWindow("no route gives its model the whole request any more".into());
        Some(Err(reply::classify_start(&error)))
    }

    /// Sends the request to one route. The others `planned` take over when it does not start there, or
    /// when one of them is free while it waits here; then this one is the next choice after that.
    async fn try_route(
        &mut self,
        candidate: PlannedRoute,
        template: &ChatRequest,
        held: Option<Stream>,
        planned: &mut VecDeque<PlannedRoute>,
        ctl: &Ctl,
    ) -> Tried {
        let route = &candidate.route;
        if ctl.stop.is_cancelled() || ctl.abort.is_cancelled() {
            return Tried::Stopped;
        }
        if let Some(wait) = route.breaker.cooldown_remaining() {
            return Tried::Ended(Err(self.cooling_down(route, wait)));
        }
        // The route may give less of a prompt than when the routes were planned.
        let Some(req) = Self::request_with(template, route, candidate.max_tokens) else { return Tried::Next(None) };
        let Some(probe) = admitted(route, ctl).await else { return Tried::Stopped };
        let slots = Arc::new(self.slots_or_elsewhere(route, held, planned, probe, ctl));
        let asked = Asked::of(route, &req);
        let taken_for = estimate_prompt_tokens_for(&req, route.provider.sends_reasoning());
        self.journal.streaming(Streaming::Started);
        let (started, queued) = self.wait_in_line(route, req, &slots, ctl).await;
        let is_stopped = |started: &Result<EventStream, ProviderError>| {
            ctl.stop.is_cancelled() && matches!(started, Err(ProviderError::Cancelled))
        };
        let Some(started) = started.filter(|started| !is_stopped(started)) else {
            self.give_up(route, probe);
            return Tried::Stopped;
        };
        if let Some(left) = slots.left_for() {
            self.give_up(route, probe);
            return Tried::Next(go_elsewhere(planned, candidate, left));
        }
        if queued {
            self.journal.activity(Activity::Thinking { model: &route.model }).await;
        }
        match started {
            Ok(events) => self.answered(&asked, events, taken_for, ctl).await,
            Err(error) => self.not_started(&asked, &error, planned.is_empty(), ctl),
        }
    }

    /// The bad turn of a route that is cooling down after a model limit (shared through its breaker). It
    /// is not sent to: the ladder waits or switches to another route instead.
    fn cooling_down(&mut self, route: &ModelRoute, wait: Duration) -> Bad {
        if self.sticky.as_ref() == Some(&route_key(route)) {
            self.sticky = None;
        }
        tracing::info!(
            agent = %self.spec.agent,
            provider = %route.provider.id(),
            model = %route.model,
            wait_ms = wait.as_millis(),
            "the route is cooling down after a model limit"
        );
        Bad {
            kind: BadKind::ModelLimited,
            detail: format!("the model is cooling down after a usage limit for {wait:?}"),
            retry_after: Some(wait),
            usage: None,
        }
    }

    /// Where the request takes its stream: from `held` if it has one of the route, else in the line
    /// there, unless one of the routes `planned` after it is free sooner.
    fn slots_or_elsewhere(
        &self,
        route: &ModelRoute,
        held: Option<Stream>,
        planned: &VecDeque<PlannedRoute>,
        probe: bool,
        ctl: &Ctl,
    ) -> SchedulerSlots {
        let others = planned.iter().map(|other| other.route.clone());
        let others = others.filter(|other| self.no_worse(other)).collect();
        let slots = self.slots(route, ctl).or_elsewhere(held, others);
        if probe { slots } else { slots.unless_open(Arc::clone(&route.breaker)) }
    }

    /// Sends the request, which first waits for its stream and its turn at the account. Returns how it started, `None` after an
    /// abort, and whether the agent is still shown as queued.
    ///
    /// In line it is queued, for half an hour when others have the bigger share: whoever looks at it
    /// then has to see that nothing is wrong with it.
    async fn wait_in_line(
        &self,
        route: &ModelRoute,
        req: ChatRequest,
        slots: &Arc<SchedulerSlots>,
        ctl: &Ctl,
    ) -> (Option<Result<EventStream, ProviderError>>, bool) {
        let (role, priority) = (self.spec.role.usage_role(), self.ticket().priority);
        let source: Arc<dyn SlotSource> = Arc::clone(slots) as _;
        let mut queued = true;
        let mut starting = pin!(start(&self.caller, route, role, priority, req, ctl, source));
        loop {
            tokio::select! {
                biased;
                () = slots.gone() => {
                    queued = false;
                    self.journal.activity(Activity::Thinking { model: &route.model }).await;
                }
                started = &mut starting => return (started, queued),
            }
        }
    }

    /// The request ends without an answer that says anything about the route.
    fn give_up(&self, route: &ModelRoute, probe: bool) {
        if probe {
            route.breaker.abandon_probe();
        }
        self.journal.streaming(Streaming::Dropped);
    }
}

/// Waits until the route's breaker lets the request pass: whether it is the probe that finds out if the
/// route is back. `None` when the session was stopped or aborted meanwhile.
pub(super) async fn admitted(route: &ModelRoute, ctl: &Ctl) -> Option<bool> {
    let admitted = tokio::select! {
        biased;
        () = ctl.stop.cancelled() => return None,
        admitted = route.breaker.admit(&ctl.abort) => admitted?,
    };
    Some(matches!(admitted, Admit::Probe))
}

/// A long line at `candidate` and a free stream at another route, or its server is out: the request goes
/// there, and `candidate` is the next choice. Returns the stream it has there already.
fn go_elsewhere(planned: &mut VecDeque<PlannedRoute>, candidate: PlannedRoute, left: Left) -> Option<Stream> {
    let (free, stream) = left;
    let at = planned.iter().position(|other| route_key(&other.route) == free);
    let next = at.and_then(|at| planned.remove(at));
    planned.push_front(candidate);
    planned.push_front(next?);
    stream
}

/// Tokens of a prompt that `route` can take: its context window or, when it is known to give its
/// model less than that, as much.
pub(super) fn takes(route: &ModelRoute) -> u64 {
    let window = u64::from(route.context_window);
    route.breaker.reach().limit().map_or(window, |limit| window.min(estimate_text_tokens(limit)))
}

pub(super) fn plain() -> Retry {
    Retry { wait: Duration::ZERO, route: Route::Main, force_tool: false, nudge: None, more_tokens: false }
}

pub(super) fn jitter() -> Duration {
    use rand::RngExt as _;
    Duration::from_millis(rand::rng().random_range(0..=250))
}
