//! Two of three votes decide, and each is paid for once.

use super::ballot::VOTE_MAX_TOKENS;
use super::*;
use crate::run::plan::testkit::Kit;
use crate::run::watch::testkit::{flagged, vote};
use crate::run::{Models, Spend, Unavailable};
use andaime_agent::{Breaker, BreakerConfig, ModelRoute, Priority, Routes, Scheduler, Ticket};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolChoice, Usage, UsageRole};
use andaime_provider::{Arrived, Ceiling, EventStream, Provider, ProviderError};
use andaime_store::AgentState;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Review D: a vote task that panicked was never taken off the busy list, so its agent was
/// never checked again.
#[tokio::test]
async fn a_vote_that_panics_frees_its_agent() {
    let mut votes = Votes::default();
    votes.spawn("builder-01".into(), async { panic!("a vote panics") });
    votes.spawn("builder-02".into(), async {});
    assert!(votes.busy("builder-01") && votes.busy("builder-02"));
    assert_eq!(votes.reap().await, Some(()));
    assert_eq!(votes.reap().await, Some(()));
    assert!(!votes.busy("builder-01"), "the agent whose vote panicked is watched again");
    assert!(!votes.busy("builder-02"));
    assert_eq!(votes.reap().await, None);
}

#[test]
fn two_of_three_votes_pause() {
    let v = |pause: bool| Some(Vote { pause, reason: "r".into() });
    assert!(matches!(tally(&[("a", v(true)), ("b", v(true)), ("c", v(false))]), Decision::Pause(_)));
    assert!(matches!(tally(&[("a", v(true)), ("b", None), ("c", v(false))]), Decision::Continue(_)));
    assert!(matches!(tally(&[("a", v(true)), ("b", None), ("c", None)]), Decision::Continue(_)));
    assert!(matches!(tally(&[("a", None), ("b", None), ("c", None)]), Decision::RulesAlone(_)));
}

#[tokio::test]
async fn two_watchdogs_of_three_pause_the_agent_and_escalate() {
    let kit = Kit::new().await;
    for d in ["pause", "continue", "pause"] {
        kit.script.push(vote(d));
    }
    let mut events = kit.ctx.events.subscribe();
    let (agent, flag) = flagged();
    judge(&kit.ctx, kit.control.as_ref(), &agent, &flag, "the digest").await;
    assert_eq!(
        kit.control.calls(),
        ["pause builder-01 the same tool error three times in a row: `read` failed 3 times"]
    );
    assert!(matches!(events.try_recv().unwrap(), RunEvent::Escalation { agent, .. } if agent == "builder-01"));
    let seen = kit.script.seen();
    assert_eq!(seen.len(), 3);
    let lenses: HashSet<_> = seen
        .iter()
        .filter_map(|r| r.system.split("# Lens: ").nth(1))
        .map(|s| s.lines().next().unwrap().to_owned())
        .collect();
    assert_eq!(lenses, ["progress", "scope", "safety"].map(String::from).into_iter().collect());
    assert!(seen.iter().all(|r| r.tool_choice == ToolChoice::Tool { name: "vote".into() }));
    let roles: Vec<UsageRole> = kit.models.used.lock().unwrap().iter().map(|(role, ..)| *role).collect();
    assert_eq!(roles, [UsageRole::Watchdog; 3], "each vote counts, as a watchdog's");
}

/// Answers each request with `events`, then, if `hang`, nothing more without ending; keeps
/// the requests.
struct Fixed {
    events: Vec<Result<StreamEvent, ProviderError>>,
    hang: bool,
    sent: std::sync::Mutex<Vec<ChatRequest>>,
    out: tokio::sync::Notify,
}

impl Fixed {
    fn route(events: Vec<Result<StreamEvent, ProviderError>>, hang: bool) -> (Arc<Self>, ModelRoute) {
        let fixed = Arc::new(Self { events, hang, sent: std::sync::Mutex::default(), out: Notify::new() });
        let route = ModelRoute {
            provider: Arc::clone(&fixed) as Arc<dyn Provider>,
            model: "deepseek-flash".into(),
            scheduler: Scheduler::new("deepseek", 4, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("deepseek", BreakerConfig::default())),
            accepts_images: true,
            context_window: 128_000,
            max_tokens: 8000,
        };
        (fixed, route)
    }

    fn ceiling(&self) -> Ceiling {
        Ceiling::of(&self.sent.lock().unwrap()[0])
    }
}

#[async_trait::async_trait]
impl Provider for Fixed {
    fn id(&self) -> &str {
        "deepseek"
    }

    async fn stream(&self, req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.sent.lock().unwrap().push(req);
        self.out.notify_one();
        let events = futures::stream::iter(self.events.clone());
        if self.hang {
            return Ok(Box::pin(futures::StreamExt::chain(events, futures::stream::pending())));
        }
        Ok(Box::pin(events))
    }
}

fn vote_events(usage: Option<Usage>, finish: bool) -> Vec<Result<StreamEvent, ProviderError>> {
    let args = json!({"decision": "pause", "reason": "it loops"}).to_string();
    let mut events = vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: "v".into(), name: "vote".into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args }),
    ];
    events.extend(usage.map(|usage| Ok(StreamEvent::Usage { usage })));
    events.push(if finish {
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls })
    } else {
        Err(ProviderError::Transport("reset".into()))
    });
    events
}

#[tokio::test]
async fn each_vote_is_booked_once_as_reported_or_at_its_ceiling() {
    let kit = Kit::new().await;
    let reported = Usage { input_tokens: 900, output_tokens: 40, cache_read_tokens: 600, ..Usage::default() };
    let args = json!({"decision": "pause", "reason": "it loops"}).to_string().len();
    let cases = [
        (vote_events(Some(reported), true), true),
        // Finished, without usage: the whole prompt uncached, and what arrived.
        (vote_events(None, true), true),
        // Cut short after the call: it may have gone on to max_tokens.
        (vote_events(None, false), false),
    ];
    let mut expected = Vec::new();
    for (i, (events, voted)) in cases.into_iter().enumerate() {
        let (fixed, route) = Fixed::route(events, false);
        let vote = one_vote(&kit.ctx, &routes_for(&route), "builder-01", "progress", "text", "digest").await;
        assert_eq!(vote.is_some(), voted, "case {i}");
        let ceiling = fixed.ceiling();
        expected.push(match i {
            0 => reported,
            1 => ceiling.unreported(Arrived { bytes: 1 + 4 + args, calls: 1, finished: true }),
            _ => ceiling.most(),
        });
    }
    let used: Vec<(UsageRole, Usage)> = kit.models.used.lock().unwrap().iter().map(|(r, _, _, u)| (*r, *u)).collect();
    let want: Vec<(UsageRole, Usage)> = expected.into_iter().map(|u| (UsageRole::Watchdog, u)).collect();
    assert_eq!(used, want);
    assert_eq!(
        want[2].1.output_tokens,
        u64::from(VOTE_MAX_TOKENS),
        "a vote asks for up to 4,096 tokens, room for a reasoning model before its forced tool call"
    );
}

/// A route that answers a queue of scripts in order, recording each request.
struct Queue {
    answers: std::sync::Mutex<std::collections::VecDeque<Vec<Result<StreamEvent, ProviderError>>>>,
    sent: std::sync::Mutex<Vec<ChatRequest>>,
}

impl Queue {
    fn route(answers: Vec<Vec<Result<StreamEvent, ProviderError>>>, max_tokens: u32) -> (Arc<Self>, ModelRoute) {
        let queue =
            Arc::new(Self { answers: std::sync::Mutex::new(answers.into()), sent: std::sync::Mutex::new(Vec::new()) });
        let route = ModelRoute {
            provider: Arc::clone(&queue) as Arc<dyn Provider>,
            model: "reasoner".into(),
            scheduler: Scheduler::new("reasoner", 2, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("reasoner", BreakerConfig::default())),
            accepts_images: false,
            context_window: 128_000,
            max_tokens,
        };
        (queue, route)
    }
}

#[async_trait::async_trait]
impl Provider for Queue {
    fn id(&self) -> &str {
        "reasoner"
    }

    async fn stream(&self, req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.sent.lock().unwrap().push(req);
        let events = self.answers.lock().unwrap().pop_front().expect("a scripted vote answer");
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn vote_call_events(decision: &str) -> Vec<Result<StreamEvent, ProviderError>> {
    let args = json!({"decision": decision, "reason": "it loops"}).to_string();
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: "v".into(), name: "vote".into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

fn length_cut() -> Vec<Result<StreamEvent, ProviderError>> {
    vec![
        Ok(StreamEvent::ReasoningDelta { text: "thinking for a long time".into() }),
        Ok(StreamEvent::Finish { reason: FinishReason::Length }),
    ]
}

#[tokio::test]
async fn a_cut_off_vote_is_retried_with_twice_the_budget() {
    let kit = Kit::new().await;
    let (queue, route) = Queue::route(vec![length_cut(), vote_call_events("pause")], 8000);
    let vote = one_vote(&kit.ctx, &routes_for(&route), "builder-01", "progress", "text", "digest").await;
    assert_eq!(vote, Some(Vote { pause: true, reason: "it loops".into() }));
    let sent = queue.sent.lock().unwrap();
    assert_eq!(sent.len(), 2, "the cut-off vote is retried once on the same route");
    assert_eq!(sent[0].max_tokens, Some(VOTE_MAX_TOKENS));
    assert_eq!(sent[1].max_tokens, Some(8000), "the retry doubles the budget up to the route's max_tokens");
}

#[tokio::test]
async fn a_cut_off_vote_fails_over_to_a_pool_route_when_the_budget_cannot_grow() {
    let kit = Kit::new().await;
    let (small, main) = Queue::route(vec![length_cut()], VOTE_MAX_TOKENS.min(1024));
    let (pool_provider, pool) = Queue::route(vec![vote_call_events("continue")], 4096);
    let routes = Routes { main, fallback: None, rescue: None, pool: vec![pool] };
    let vote = one_vote(&kit.ctx, &routes, "builder-01", "progress", "text", "digest").await;
    assert_eq!(vote, Some(Vote { pause: false, reason: "it loops".into() }));
    assert_eq!(small.sent.lock().unwrap().len(), 1, "a route at its output limit is not retried");
    assert_eq!(pool_provider.sent.lock().unwrap().len(), 1, "the pool route answers the vote");
}

/// A watchdog model whose every answer is cut off at its output limit.
struct AlwaysLength;

#[async_trait::async_trait]
impl Provider for AlwaysLength {
    fn id(&self) -> &str {
        "reasoner"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        Ok(Box::pin(futures::stream::iter(vec![Ok(StreamEvent::Finish { reason: FinishReason::Length })])))
    }
}

struct ShortWatchdog;

impl Models for ShortWatchdog {
    fn routes(&self, _: ModelRole) -> Result<Routes, Unavailable> {
        let route = ModelRoute {
            provider: Arc::new(AlwaysLength) as Arc<dyn Provider>,
            model: "reasoner".into(),
            scheduler: Scheduler::new("reasoner", 2, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("reasoner", BreakerConfig::default())),
            accepts_images: false,
            context_window: 128_000,
            // At the route's output limit, a cut-off vote cannot ask for more and fails over.
            max_tokens: 1024,
        };
        Ok(Routes { main: route, fallback: None, rescue: None, pool: Vec::new() })
    }

    fn usage(&self, _: UsageRole, _: &str, _: &str, _: Option<&str>, _: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

#[tokio::test]
async fn watchdog_vote_failures_are_flagged_as_a_health_condition() {
    let kit = Kit::new().await;
    let mut ctx = kit.ctx.clone();
    ctx.models = Arc::new(ShortWatchdog);
    let (agent, flag) = flagged();
    judge(&ctx, kit.control.as_ref(), &agent, &flag, "the digest").await;
    let events = kit.ctx.store.recent_events(10).await.unwrap();
    assert!(
        events.iter().any(|e| e.kind == "health" && e.subject == "watchdog_blind:builder-01"),
        "all failed watchdog votes are visible as a health condition: {events:?}"
    );
    // The rules alone pause the agent, and the decision says how many lenses went blind.
    assert_eq!(kit.control.calls().len(), 1);
    assert!(
        events.iter().any(|e| e.kind == "watch" && e.detail.contains("3 of 3 watchdog lens(es) did not vote")),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_vote_dropped_mid_answer_is_booked_at_its_ceiling() {
    // The watch loop ends at shutdown and drops the votes in flight.
    let kit = Kit::new().await;
    let started = vec![Ok(StreamEvent::ToolCallStart { index: 0, id: "v".into(), name: "vote".into() })];
    let (fixed, route) = Fixed::route(started, true);
    let ctx = kit.ctx.clone();
    let vote =
        tokio::spawn(
            async move { one_vote(&ctx, &routes_for(&route), "builder-01", "progress", "text", "digest").await },
        );
    fixed.out.notified().await;
    tokio::task::yield_now().await;
    assert!(kit.models.used.lock().unwrap().is_empty(), "still streaming");
    vote.abort();
    assert!(vote.await.unwrap_err().is_cancelled());
    let used: Vec<(UsageRole, Usage)> = kit.models.used.lock().unwrap().iter().map(|(r, _, _, u)| (*r, *u)).collect();
    assert_eq!(used, [(UsageRole::Watchdog, fixed.ceiling().most())]);
}

#[tokio::test]
async fn one_watchdog_of_three_does_not_pause() {
    let kit = Kit::new().await;
    for d in ["pause", "continue", "continue"] {
        kit.script.push(vote(d));
    }
    let mut events = kit.ctx.events.subscribe();
    let (agent, flag) = flagged();
    judge(&kit.ctx, kit.control.as_ref(), &agent, &flag, "the digest").await;
    assert!(kit.control.calls().is_empty());
    assert!(events.try_recv().is_err());
    let notes = kit.ctx.store.recent_events(5).await.unwrap();
    assert!(notes.iter().any(|e| e.kind == "watch" && e.title == "The watchdogs let builder-01 continue"));
}

#[tokio::test]
async fn two_watchdogs_that_agree_decide_without_the_third() {
    for (says, pauses) in [("pause", 1), ("continue", 0)] {
        let kit = Kit::new().await;
        kit.script.push(vote(says));
        kit.script.push(vote(says));
        let (agent, flag) = flagged();
        judge(&kit.ctx, kit.control.as_ref(), &agent, &flag, "the digest").await;
        assert_eq!((kit.script.requests(), kit.control.calls().len()), (2, pauses), "{says}");
    }
    // One that could not vote leaves it open.
    let vote = |pause: bool| Some(Vote { pause, reason: "r".into() });
    assert!(!is_settled(&[("a", vote(true)), ("b", None)]) && !is_settled(&[("a", None), ("b", vote(false))]));
    assert!(!is_settled(&[]) && !is_settled(&[("a", vote(true)), ("b", vote(false))]));
}

#[tokio::test]
async fn a_vote_goes_to_the_route_with_a_free_stream() {
    let kit = Kit::new().await;
    let (busy, main) = Queue::route(vec![vote_call_events("pause")], 4096);
    let (free, pool) = Queue::route(vec![vote_call_events("continue"), vote_call_events("continue")], 4096);
    let ticket = Ticket { agent: "overseer".into(), what: String::new(), priority: Priority::Control, unblocks: 0 };
    let held = [main.scheduler.acquire(ticket.clone()).await, main.scheduler.acquire(ticket).await];
    let (last, mut other) = Queue::route(Vec::new(), 4096);
    other.model = "last-resort".into();
    let routes = Routes { main, fallback: None, rescue: None, pool: vec![other, pool] };
    let ask = || one_vote(&kit.ctx, &routes, "builder-01", "progress", "text", "digest");
    assert_eq!(ask().await.map(|v| v.pause), Some(false));
    assert_eq!((busy.sent.lock().unwrap().len(), free.sent.lock().unwrap().len()), (0, 1));
    // The owner's order holds while both are free.
    drop(held);
    assert_eq!(ask().await.map(|v| v.pause), Some(true));
    assert!(last.sent.lock().unwrap().is_empty(), "another model only when these cannot answer");
}

#[tokio::test]
async fn over_budget_the_rule_alone_pauses() {
    let kit = Kit::new().await;
    kit.models.over_budget(ModelRole::Watchdog, 1);
    let mut events = kit.ctx.events.subscribe();
    let (agent, flag) = flagged();
    judge(&kit.ctx, kit.control.as_ref(), &agent, &flag, "the digest").await;
    assert_eq!(kit.script.requests(), 0, "no watchdog was asked");
    assert_eq!(kit.control.calls().len(), 1);
    assert!(matches!(events.try_recv().unwrap(), RunEvent::Escalation { .. }));
    let e = kit.ctx.store.recent_events(5).await.unwrap();
    assert!(e.iter().any(|e| e.title == "builder-01 paused by the rules" && e.detail.contains("budget")));
}

#[tokio::test]
async fn an_agent_that_handed_in_while_the_watchdogs_voted_is_not_paused() {
    let kit = Kit::new().await;
    kit.add_agent("builder-01").await;
    let asked = kit.ctx.store.agent("builder-01").await.unwrap().unwrap();
    let pause = || Decision::Pause("it goes in circles".into());
    let set = async |doing: &str| {
        kit.ctx.store.set_agent_activity("builder-01", AgentState::Tool, doing).await.unwrap();
        still_counts(&kit.ctx, &asked, pause()).await
    };
    assert_eq!(set("shell: make").await, pause());
    assert!(matches!(set("finish").await, Decision::Continue(_)));
    let before = AgentRow { session: asked.session + 1, ..asked.clone() };
    kit.ctx.store.set_agent_activity("builder-01", AgentState::Tool, "shell: make").await.unwrap();
    assert!(matches!(still_counts(&kit.ctx, &before, pause()).await, Decision::Continue(_)));
}
