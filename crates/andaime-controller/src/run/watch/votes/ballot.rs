//! One watchdog's vote on a flagged agent: its single turn, on the first route that gives an answer.

use super::Vote;
use crate::run::watch::WATCHDOG;
use crate::run::{RunCtx, wait_while_paused_cancel};
use andaime_agent::{
    Bad, BadKind, BreakerOutcome, ModelRoute, Priority, Reply, Routes, Scheduler, Ticket, classify, classify_start,
    collect,
};
use andaime_core::{ChatMessage, ChatRequest, ToolChoice, ToolSpec, Usage, UsageRole};
use andaime_provider::{Caller, Ceiling, SlotGuard, SlotSource, at_rank, booked_to, on_behalf_of};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Most output tokens one watchdog vote asks for. Reasoning models spend tokens before the
/// forced `vote` call, so this is far above the old 1,024 cap.
pub(super) const VOTE_MAX_TOKENS: u32 = 4096;
/// Most output tokens a vote retried after a cut-off answer may ask for.
const VOTE_RETRY_MAX_TOKENS: u32 = 8192;

/// One watchdog's single turn. `None` when it could not vote. It tries the main route, the
/// role's pool routes and finally its fallback, moving on when a route is retryably down,
/// over its model limit, over its budget, refusing its key/model, answering without acting or
/// cutting the answer off. A cut-off vote is first retried on the same route with twice the
/// output budget when the route allows it.
pub(super) async fn one_vote(
    ctx: &RunCtx,
    routes: &Routes,
    agent: &str,
    lens: &str,
    text: &str,
    digest: &str,
) -> Option<Vote> {
    let ballot = Ballot { ctx, cancel: ctx.shutdown.child_token(), agent, lens, text, digest };
    if !ballot.may_go_on().await {
        return None;
    }
    for route in &in_order(routes) {
        if !ballot.may_go_on().await {
            return None;
        }
        match ballot.ask(route).await {
            Answer::Vote(vote) => return Some(vote),
            Answer::NextRoute => {}
            Answer::NoMore => return None,
        }
    }
    None
}

/// The routes a vote may go over, the one to ask first in front.
fn in_order(routes: &Routes) -> Vec<ModelRoute> {
    let mut candidates = Vec::with_capacity(2 + routes.pool.len());
    candidates.push(routes.main.clone());
    candidates.extend(routes.pool.iter().cloned());
    if let Some(fallback) = &routes.fallback
        && !candidates.iter().any(|r| r.provider.id() == fallback.provider.id() && r.model == fallback.model)
    {
        candidates.push(fallback.clone());
    }
    // Routes to the main one's model share the votes, as they share a session's turns: a vote does not
    // queue on one while another is free. The rest follow in the owner's order.
    candidates.sort_by_key(|route| {
        let same = route.model == routes.main.model;
        let busy = same && route.scheduler.rounds_ahead(Priority::Control) > 0.0;
        (!route.breaker.blocked_for().is_zero(), !same, busy)
    });
    candidates
}

/// What one watchdog is asked.
struct Ballot<'a> {
    ctx: &'a RunCtx,
    cancel: CancellationToken,
    /// The flagged agent.
    agent: &'a str,
    lens: &'a str,
    /// What the lens looks at, in words for the watchdog.
    text: &'a str,
    digest: &'a str,
}

/// What came of asking on one route.
enum Answer {
    Vote(Vote),
    /// None here: the next route may give one.
    NextRoute,
    /// None here, and none anywhere else.
    NoMore,
}

impl Ballot<'_> {
    /// Waits while the run is paused. Returns whether the vote goes on.
    async fn may_go_on(&self) -> bool {
        wait_while_paused_cancel(self.ctx, &self.cancel).await
    }

    /// Asks on `route`, once more there if the answer is cut off and it allows a longer one.
    async fn ask(&self, route: &ModelRoute) -> Answer {
        let mut max_tokens = route.max_tokens.clamp(1, VOTE_MAX_TOKENS);
        loop {
            if !self.may_go_on().await {
                return Answer::NoMore;
            }
            if route.breaker.admit(&self.cancel).await.is_none() {
                return Answer::NextRoute;
            }
            let bad = match self.attempt(route, max_tokens).await {
                Ok(reply) => return self.read(route, &reply),
                Err(bad) => bad,
            };
            if bad.kind == BadKind::Truncated
                && let Some(next) = larger_budget(route, max_tokens)
            {
                tracing::info!(
                    agent = %self.agent,
                    lens = %self.lens,
                    provider = %route.provider.id(),
                    model = %route.model,
                    from = max_tokens,
                    to = next,
                    "a watchdog vote was cut off; retrying with a larger output budget"
                );
                max_tokens = next;
                continue;
            }
            tracing::info!(agent = %self.agent, lens = %self.lens, provider = %route.provider.id(), model = %route.model, kind = ?bad.kind, "a watchdog route could not vote");
            return if is_of_the_route(bad.kind) { Answer::NextRoute } else { Answer::NoMore };
        }
    }

    /// Asks once. What it cost is booked, and how it went is told to the route's breaker.
    async fn attempt(&self, route: &ModelRoute, max_tokens: u32) -> Result<Reply, Bad> {
        let (outcome, billed, key) = self.send(route, self.request(route, max_tokens)).await;
        if let Some(u) = billed {
            self.ctx.models.usage(UsageRole::Watchdog, route.provider.id(), &route.model, key.as_deref(), &u);
        }
        let breaker_outcome = match &outcome {
            Ok(_) => BreakerOutcome::Success,
            Err(bad) if bad.kind.is_provider_fault() => BreakerOutcome::Fault,
            Err(_) => BreakerOutcome::Neutral,
        };
        route.breaker.record_outcome(breaker_outcome);
        outcome
    }

    fn request(&self, route: &ModelRoute, max_tokens: u32) -> ChatRequest {
        let Self { lens, text, .. } = self;
        ChatRequest {
            model: route.model.clone(),
            system: format!("{}\n\n# Lens: {lens}\n\n{text}\n", WATCHDOG.trim_end()),
            messages: vec![ChatMessage::user_text(self.digest)],
            tools: vec![vote_spec()],
            max_tokens: Some(max_tokens),
            temperature: None,
            tool_choice: ToolChoice::Tool { name: "vote".into() },
        }
    }

    /// The answer to `req`, its cost if that is not booked yet, and the key that served it.
    async fn send(&self, route: &ModelRoute, req: ChatRequest) -> (Result<Reply, Bad>, Option<Usage>, Option<String>) {
        let ticket = Ticket {
            agent: format!("watchdog-{}", self.lens),
            what: format!("vote on {}", self.agent),
            priority: Priority::Control,
            unblocks: 0,
        };
        let caller = Caller::about(format!("watchdog-{}", self.lens), &ticket.what);
        let rank = ticket.priority.rank();
        let ceiling = Ceiling::of_for(&req, route.provider.sends_reasoning());
        let slots: Arc<dyn SlotSource> = Arc::new(WatchSlots { scheduler: Arc::clone(&route.scheduler), ticket });
        // Dropped before its stream got here (the watch loop ends at shutdown and drops the votes in
        // flight), an attempt that was out is booked by the provider layer. The caller is the pool's
        // record of which key served the answer.
        let stream =
            on_behalf_of(Arc::clone(&caller), route.provider.stream_with_slot(req, self.cancel.clone(), Some(slots)));
        match at_rank(rank, booked_to(UsageRole::Watchdog, stream)).await {
            Ok(events) => {
                let key = caller.key(route.provider.id());
                // Dropped while the answer streams, the vote books the most it can cost.
                let mut unbooked = Unbooked { ctx: self.ctx, route, key: key.clone(), most: Some(ceiling.most()) };
                let collected = collect(events, |_| {}).await;
                unbooked.most = None;
                let billed = collected.billed(ceiling);
                (classify(collected), billed, key)
            }
            // Not started: the provider layer booked whatever it was billed.
            Err(e) => (Err(classify_start(&e)), None, None),
        }
    }

    /// The vote in `reply`, if there is one that can be read.
    fn read(&self, route: &ModelRoute, reply: &Reply) -> Answer {
        let Some(call) = reply.calls.iter().find(|c| c.name == "vote") else {
            tracing::info!(agent = %self.agent, lens = %self.lens, provider = %route.provider.id(), model = %route.model, "a watchdog vote answered without a vote call");
            return Answer::NextRoute;
        };
        let Some(vote) = parse_vote(&call.arguments) else {
            tracing::info!(agent = %self.agent, lens = %self.lens, provider = %route.provider.id(), model = %route.model, "a watchdog vote answer could not be read");
            return Answer::NextRoute;
        };
        Answer::Vote(vote)
    }
}

/// The output budget for a vote that `route` cut off at `max_tokens`, if it allows a larger one.
fn larger_budget(route: &ModelRoute, max_tokens: u32) -> Option<u32> {
    let next = max_tokens.saturating_mul(2).min(route.max_tokens.max(max_tokens)).min(VOTE_RETRY_MAX_TOKENS);
    (next > max_tokens).then_some(next)
}

/// Whether a vote failed for what the route is or does, so that another one may give it.
fn is_of_the_route(kind: BadKind) -> bool {
    matches!(
        kind,
        BadKind::Failed
            | BadKind::ModelLimited
            | BadKind::Unavailable
            | BadKind::Empty
            | BadKind::Dropped
            | BadKind::Truncated
            | BadKind::LongLost
            | BadKind::Lazy
            | BadKind::Refused
    )
}

fn vote_spec() -> ToolSpec {
    ToolSpec {
        name: "vote".into(),
        description: "Your decision on the flagged agent.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "decision": {"type": "string", "enum": ["pause", "continue"]},
                "reason": {"type": "string", "description": "One sentence: what you saw"}
            },
            "required": ["decision", "reason"]
        }),
    }
}

/// Reads a `vote` tool call's arguments: `{ "decision": "pause" | "continue", "reason": ... }`.
fn parse_vote(arguments: &str) -> Option<Vote> {
    let args: Value = serde_json::from_str(arguments).ok()?;
    let pause = match args.get("decision").and_then(Value::as_str)? {
        "pause" => true,
        "continue" => false,
        _ => return None,
    };
    let reason = args.get("reason").and_then(Value::as_str).unwrap_or_default().trim().to_owned();
    Some(Vote { pause, reason })
}

/// A vote's answer while it streams: dropped then, it books `most` (unless cleared).
struct Unbooked<'a> {
    ctx: &'a RunCtx,
    route: &'a ModelRoute,
    key: Option<String>,
    most: Option<Usage>,
}

impl Drop for Unbooked<'_> {
    fn drop(&mut self) {
        if let Some(most) = self.most.take() {
            self.ctx.models.usage(
                UsageRole::Watchdog,
                self.route.provider.id(),
                &self.route.model,
                self.key.as_deref(),
                &most,
            );
        }
    }
}

/// The scheduler pool a watchdog vote takes its stream slot from, only while the request is
/// actually starting or streaming, not while the provider limiter paces it or backs off.
struct WatchSlots {
    scheduler: Arc<Scheduler>,
    ticket: Ticket,
}

#[async_trait::async_trait]
impl SlotSource for WatchSlots {
    async fn acquire(&self, cancel: &CancellationToken) -> Option<Box<dyn SlotGuard>> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            stream = self.scheduler.acquire(self.ticket.clone()) => Some(Box::new(stream)),
        }
    }
}
