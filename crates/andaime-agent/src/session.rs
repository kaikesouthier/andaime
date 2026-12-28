//! One agent's session on one task: the turn loop.
//!
//! The session reaches the outside world only through three things it is given: model
//! [`Routes`] (a provider behind the limiter, a scheduler pool and a circuit breaker), a
//! [`ToolHost`] that runs tool calls, and a [`Journal`] that stores every message before the
//! loop goes on. Starting a session from what the journal holds is the same code path whether
//! the agent was paused, the controller restarted, or it crashed.
//!
//! Every answer whose stream reached the session is booked with the journal
//! ([`Journal::usage`]) once, when it ends: what the provider reported or, when it reported
//! nothing (a dropped stream, an abort mid-answer), the request's [`Ceiling`] given what arrived.
//! Attempts that never reached the session (failed before their output, or out on the wire when
//! an abort dropped the request) are the provider layer's to book (`LimitedProvider`'s usage
//! sink), so no attempt is booked twice. Either way the request counts for the session's role
//! ([`Role::usage_role`]), or for [`UsageRole::Summary`] when it is a compaction summary: each
//! request starts inside that role's [`booked_to`] scope.
//!
//! When the main model turns out to be unavailable (its paid account's daily budget is spent)
//! and the session has a fallback, the fallback becomes its model for the rest of the session,
//! and its turns queue at [`Priority::Improve`]: it borrows the fallback pool's streams, so that
//! pool's own turns go first.

use crate::args;
use crate::breaker::{Admit, Breaker, BreakerOutcome};
use crate::compact;
use crate::context::Role;
use crate::ladder::{BadKind, Ladder, LadderConfig, Retry, Route, Step};
use crate::pictures;
use crate::reach;
use crate::reply::{self, Bad, Reply};
use crate::routing::{self, Outlook};
use crate::rules::PathRules;
use crate::scheduler::{Priority, Scheduler, Stream, Ticket};
use crate::shorten;
use crate::slots::SchedulerSlots;
use andaime_core::{
    ChatMessage, ChatRequest, ContentPart, Picture, StreamEvent, ToolCall, ToolChoice, ToolOutput, ToolSpec, Usage,
    UsageRole,
};
use andaime_provider::{
    Caller, Ceiling, EventStream, MAX_RETRY_PAUSE, Provider, ProviderError, SlotSource, at_rank, booked_to,
    estimate_prompt_tokens, estimate_text_tokens, estimate_tokens, on_behalf_of, with_rank,
};
use async_trait::async_trait;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The largest answer a retry may ask for after an answer was cut off.
const MAX_TOKENS_CEILING: u32 = 32_768;
/// A route that just failed this turn loses to a healthy route, but the failure is only a
/// within-turn signal: it expires on the next turn.
const ROUTE_FAILURE_TURNS: u32 = 1;
/// The longest a model-limit or out-of-quota refusal holds a route back; it matches the ladder's
/// default longest model wait and is refreshed if the limit persists.
const MAX_ROUTE_COOLDOWN: Duration = Duration::from_secs(120);
/// The wait assumed for a model-scoped limit that named none, or whose named wait was too short.
const DEFAULT_MODEL_WAIT: Duration = Duration::from_secs(20);
/// Consecutive turns in which a route answered without a tool call (Lazy) before another
/// eligible route is preferred. Each of those turns still ended in a tool call, so the session goes
/// on; a turn that never gets one is the ladder's to end.
const LAZY_STREAK_LIMIT: u32 = 3;
/// A prompt has to be taken for this many tokens before what it came to says anything about the next.
const COUNTED_FROM: u64 = 2_000;
/// The room for a summary's answer, as much of it as the model's window leaves. The summary itself is
/// half of the least at most: a model that thinks first spends the rest on that, and a summary cut
/// off in the middle loses what comes last, the next step.
const SUMMARY_TOKENS: RangeInclusive<u32> = 3000..=8000;
/// Consecutive turns with a cut-off answer (Truncated) before another route is preferred.
const TRUNCATED_STREAK_LIMIT: u32 = 3;
/// Identical failing tool results in a row (across turns) before the session parks instead of
/// looping on a state error (for example `finish` on a task that is no longer this session's).
const REPEATED_TOOL_ERRORS: u32 = 5;
/// A route that just hit a concurrency limit is cooled down briefly so another route is tried.
const CONCURRENCY_ROUTE_COOLDOWN: Duration = Duration::from_secs(5);
/// The session is told how many turns are left when this many are, so it hands in what it has
/// instead of losing it.
const TURNS_LEFT_NOTES: [u32; 2] = [10, 3];
/// Tools whose call alone seldom deserves a reply of its own. The model waits as long for its first word
/// as it would with several, some 15 seconds: of 9,000 replies measured, 46 % held one call, and they took
/// two fifths of all the time the providers gave.
const LIGHT_TOOLS: [&str; 10] =
    ["read", "grep", "glob", "list", "edit", "write", "shell", "todo", "read_skill", "note_search"];
/// After so many replies in a row with one such call the session is told, and again after
/// [`ALONE_AGAIN`] more.
const ALONE: u32 = 4;
const ALONE_AGAIN: u32 = 8;
/// The global round-robin cursor per candidate route set, so newly created sessions do not all
/// stampede the same idle route in the same instant.
static ROUTE_CURSORS: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();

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

/// What a session is: fixed for its whole life.
#[derive(Clone, Debug)]
pub struct Spec {
    pub agent: String,
    /// The agent's session number: exec ids carry it, so a new task never reuses an old id.
    pub session: u32,
    pub role: Role,
    /// Layers 1 to 3.
    pub system: String,
    pub tools: Vec<ToolSpec>,
    /// Tools that only read, so several calls of one answer may run at once.
    pub parallel: HashSet<String>,
    pub rules: PathRules,
    pub ladder: LadderConfig,
    /// Compact when the request passes this share of the context window, in percent.
    pub compact_at_pct: u8,
    /// Most good turns before the session gives up.
    pub max_turns: u32,
    /// Who and what, for the scheduler's queue.
    pub ticket: Ticket,
}

/// What the journal holds for a session: the task packet is `messages[0]`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Saved {
    /// Every message from the first one kept (and the packet, seq 0), in order.
    pub messages: Vec<(u64, ChatMessage)>,
    /// The latest compaction: the first seq it kept, and its text.
    pub checkpoint: Option<(u64, String)>,
    pub compactions: u32,
}

impl Saved {
    /// A new session: just the task packet.
    #[must_use]
    pub fn new(packet: impl Into<String>) -> Self {
        Self { messages: vec![(0, ChatMessage::user_text(packet))], checkpoint: None, compactions: 0 }
    }

    /// The seq the session's next message gets.
    #[must_use]
    pub fn next_seq(&self) -> u64 {
        let after_last = self.messages.last().map_or(1, |(seq, _)| seq + 1);
        after_last.max(self.checkpoint.as_ref().map_or(1, |(seq, _)| *seq))
    }
}

/// What the agent is doing, for the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity<'a> {
    /// Waiting for a stream (or for its circuit breaker).
    Queued,
    Thinking {
        model: &'a str,
    },
    Tool {
        name: &'a str,
        detail: &'a str,
    },
}

/// How a run of bad attempts ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    /// A plain retry fixed it.
    Retry,
    /// The fallback model answered.
    Fallback,
    /// A compaction, then a retry.
    Compaction,
    /// The rescue model answered.
    Rescue,
    /// Nothing worked: the agent was parked.
    Parked,
}

/// An answer as it streams in, for watching an agent live (`Journal::streaming`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Streaming<'a> {
    /// An attempt's request goes out: whatever an earlier attempt streamed is gone.
    Started,
    /// One event of the answer, as it arrives.
    Event(&'a StreamEvent),
    /// The attempt ended without a turn to store (a bad turn, a failed start, an abort). A good
    /// answer ends with its message stored instead.
    Dropped,
}

/// A journal write that failed. The session stops rather than go on with unsaved work.
#[derive(Debug, thiserror::Error)]
#[error("the journal could not store the session: {0}")]
pub struct JournalError(pub String);

/// Where a session keeps everything it must not lose.
#[async_trait]
pub trait Journal: Send + Sync {
    /// Stores a message. The loop waits for this before it goes on.
    async fn message(&self, seq: u64, message: &ChatMessage, model: Option<&str>) -> Result<(), JournalError>;
    /// Stores a compaction: live turns now start at `first_kept`.
    async fn checkpoint(&self, first_kept: u64, text: &str) -> Result<(), JournalError>;
    /// Bad attempts of one turn and how they ended.
    async fn bad_turns(&self, bad: &[Bad], resolution: Resolution);
    /// Tokens a request for `role` used (a turn, good or bad, or a compaction summary), for
    /// budgets and the panel: what the provider reported or, when it reported nothing, the most
    /// the request can have cost (its [`Ceiling`]).
    async fn usage(&self, role: UsageRole, provider: &str, model: &str, usage: &Usage);
    /// What the agent is doing now.
    async fn activity(&self, activity: Activity<'_>);
    /// The answer streaming in now, for watching the agent think. Called for every delta, so it
    /// must be cheap and must not wait; by default it is ignored. Nothing here reaches a provider.
    fn streaming(&self, _streaming: Streaming<'_>) {}
}

/// One tool call to run.
#[derive(Debug)]
pub struct HostCall<'a> {
    /// Stable across restarts: `<agent>.<session>.<seq>.<n>`. A repeat must not run twice.
    pub exec_id: String,
    pub name: &'a str,
    pub args: &'a Value,
    /// Fires when the session is aborted.
    pub cancel: &'a CancellationToken,
}

/// A tool call's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostResult {
    pub content: String,
    pub is_error: bool,
    /// The session ends after this answer's calls (`finish`, `verdict`).
    pub end: bool,
    /// Pictures for the model, stored with the result. The controller passes them by the name of
    /// their file.
    pub images: Vec<Picture>,
}

impl HostResult {
    #[must_use]
    pub fn ok(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: false, end: false, images: Vec::new() }
    }

    /// A result that ends the session.
    #[must_use]
    pub fn ending(content: impl Into<String>) -> Self {
        Self { end: true, ..Self::ok(content) }
    }

    #[must_use]
    pub fn error(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: true, end: false, images: Vec::new() }
    }
}

/// A worker tool's result as the session takes it: what the model sees, without the details for
/// people.
impl From<ToolOutput> for HostResult {
    fn from(output: ToolOutput) -> Self {
        Self { content: output.content, is_error: output.is_error, end: false, images: output.images }
    }
}

/// Runs tool calls: worker tools through the hub, controller tools in the controller.
#[async_trait]
pub trait ToolHost: Send + Sync {
    async fn call(&self, call: HostCall<'_>) -> HostResult;
}

/// How a session ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    /// A tool said the session is over (`finish`).
    Finished,
    /// Stopped at a turn boundary or aborted; the journal has everything to resume.
    Stopped,
    /// The recovery ladder ran out: the agent should be paused and its task requeued.
    Parked { reason: String },
    /// Too many turns without finishing.
    OutOfTurns,
    /// The journal failed.
    Failed { reason: String },
}

/// Lets a session wait at its turn boundaries while the run is paused.
#[async_trait]
pub trait Gate: Send + Sync {
    /// Waits until the session may go on. Returns false when it must stop instead (`stop` or
    /// `abort` fired, or the run shut down).
    async fn wait(&self, stop: &CancellationToken, abort: &CancellationToken) -> bool;

    /// Whether [`wait`](Self::wait) would wait now.
    async fn is_closed(&self) -> bool {
        false
    }
}

/// Stop at the next turn boundary (`stop`), or now (`abort`).
#[derive(Clone, Default)]
pub struct Ctl {
    pub stop: CancellationToken,
    pub abort: CancellationToken,
    /// Held at turn boundaries while the run is paused; `None` when there is no pause.
    pub gate: Option<Arc<dyn Gate>>,
}

enum TurnEnd {
    Good { reply: Reply, model: String },
    Park(String),
    Aborted,
    Failed(String),
}

/// One agent session.
pub struct Session {
    spec: Spec,
    /// Who its requests are for: their log lines, and the provider key it stays on.
    caller: Arc<Caller>,
    routes: Routes,
    tools: Arc<dyn ToolHost>,
    journal: Arc<dyn Journal>,
    packet: String,
    checkpoint: Option<String>,
    live: Vec<(u64, ChatMessage)>,
    next_seq: u64,
    compactions: u32,
    turns: u32,
    /// The main model was unavailable: `routes.main` is the fallback now, for good.
    moved: bool,
    /// Routes that cannot serve this session (budget spent, key refused, model gone). They
    /// stay out of every later attempt so a capped pool route never parks the session while
    /// another route is healthy.
    unusable: HashSet<RouteKey>,
    /// Failed attempts per route in the current turn (by provider and model). They steer
    /// failover within that turn and expire at the next turn, so a transient error does not pin a
    /// session to a smaller fallback route for its whole life.
    route_failures: HashMap<RouteKey, RouteFailure>,
    /// The route that last served a response: retries and later turns stick to it while it is
    /// healthy and nearly as good as the best. Cleared on a route-declining outcome.
    sticky: Option<RouteKey>,
    /// What the last good answer's prompt was taken for and what it came to, in tokens. Tables and code have more of
    /// them than a rough count by length says, and much of the next prompt is the same text.
    counted: Option<(u64, u64)>,
    /// Routes whose model limit refused a request of the current turn.
    model_limited: HashSet<RouteKey>,
    /// Consecutive turns that needed a Lazy retry on each route: count per route, cleared by a
    /// clean turn, not by the turn boundary alone.
    lazy_streaks: HashMap<RouteKey, u32>,
    /// Routes flagged after repeated Lazy answers: another eligible route is preferred while one
    /// exists.
    lazy_flagged: HashSet<RouteKey>,
    /// Consecutive turns with a cut-off answer on each route.
    truncated_streaks: HashMap<RouteKey, u32>,
    /// Routes flagged after repeated Truncated answers.
    truncated_flagged: HashSet<RouteKey>,
    /// Lazy attempts per route in the current turn, and which routes already counted for the
    /// session-wide streak this turn (one streak step per route per turn; the ladder handles
    /// repeats within a single turn).
    lazy_attempts_turn: HashMap<RouteKey, u32>,
    turn_lazy_counted: HashSet<RouteKey>,
    turn_truncated_counted: HashSet<RouteKey>,
    /// Whether the current turn has had a Lazy (or Truncated) bad attempt.
    turn_had_lazy: bool,
    turn_had_truncated: bool,
    /// The last failing tool result repeated in a row across turns: `(signature, count)`.
    repeated_tool_error: Option<(String, u32)>,
    /// How many replies in a row held one light call ([`LIGHT_TOOLS`]).
    alone: u32,
    /// What to say about the last reply's calls before the next one.
    alone_note: Option<String>,
}

pub(crate) type RouteKey = (String, String);

/// A route's failures in one turn.
#[derive(Clone, Copy, Debug)]
struct RouteFailure {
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

/// How a failed start counts for the provider breaker: rate limits, model limits, route-down
/// refusals and non-fault 4xx outcomes are neutral; transport/5xx/empty failures are faults.
fn breaker_outcome_for_start(error: &ProviderError, kind: BadKind) -> BreakerOutcome {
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
fn is_nobodys_fault(error: &ProviderError) -> bool {
    error.is_rate_limited() || matches!(error, ProviderError::Cancelled)
}

/// The route-scoped cooldown a start refusal asks for: a model-scoped limit until its retry
/// time, a concurrency limit for a short spell (so another route is preferred), or a long
/// out-of-quota rate limit, all capped to the ladder's longest model wait.
fn route_cooldown(error: &ProviderError) -> Option<Duration> {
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

/// One candidate route a request may use, with its stable position in the candidate list.
struct PlannedRoute {
    index: usize,
    route: ModelRoute,
    max_tokens: u32,
}

impl Session {
    /// A session from what the journal holds.
    #[must_use]
    pub fn new(spec: Spec, routes: Routes, tools: Arc<dyn ToolHost>, journal: Arc<dyn Journal>, saved: Saved) -> Self {
        let next_seq = saved.next_seq();
        let mut messages = saved.messages.into_iter();
        let packet = match messages.next() {
            Some((_, ChatMessage::User { content })) => text_of(&content),
            Some((_, other)) => {
                tracing::warn!(agent = %spec.agent, "a session's first message is not its task packet");
                format!("{other:?}")
            }
            None => String::new(),
        };
        let live: Vec<_> = messages.collect();
        Self {
            caller: Caller::about(spec.agent.clone(), &spec.ticket.what),
            spec,
            routes,
            tools,
            journal,
            packet,
            checkpoint: saved.checkpoint.map(|(_, text)| text),
            live,
            next_seq,
            compactions: saved.compactions,
            turns: 0,
            moved: false,
            unusable: HashSet::new(),
            route_failures: HashMap::new(),
            sticky: None,
            counted: None,
            model_limited: HashSet::new(),
            lazy_streaks: HashMap::new(),
            lazy_flagged: HashSet::new(),
            truncated_streaks: HashMap::new(),
            truncated_flagged: HashSet::new(),
            lazy_attempts_turn: HashMap::new(),
            turn_lazy_counted: HashSet::new(),
            turn_truncated_counted: HashSet::new(),
            turn_had_lazy: false,
            turn_had_truncated: false,
            repeated_tool_error: None,
            alone: 0,
            alone_note: None,
        }
    }

    /// The scheduler ticket of the next turn: the spec's, behind everyone once the session runs
    /// on a fallback it moved to. A planner's control turns queue behind the audit master and
    /// the overseer (at the Path level) so planning bursts cannot starve audits; scheduler aging
    /// raises a waiting planner to control again within a minute, so it cannot starve either.
    fn ticket(&self) -> Ticket {
        let mut ticket = self.spec.ticket.clone();
        if self.moved {
            ticket.priority = Priority::Improve;
        } else if self.spec.role == Role::Planner && ticket.priority == Priority::Control {
            ticket.priority = Priority::Path;
        }
        ticket
    }

    /// Makes the fallback the session's model, for good: the main model is unavailable. Pool
    /// routes configured alongside the main route are kept: another provider's route may still
    /// answer. Sticky and this turn's failure state are reset for the new primary.
    fn move_to_fallback(&mut self) {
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

    fn fallback_usable(&self) -> bool {
        self.routes.fallback.as_ref().is_some_and(|r| self.route_usable(r))
    }

    fn rescue_usable(&self) -> bool {
        self.routes.rescue.as_ref().is_some_and(|r| self.route_usable(r))
    }

    /// Whether the main route or any pool route can still be tried.
    fn main_usable(&self) -> bool {
        self.route_usable(&self.routes.main) || self.routes.pool.iter().any(|r| self.route_usable(r))
    }

    /// Runs until the task is finished, the session is stopped, or the ladder parks it.
    /// `inbox` brings messages from the machine; they are delivered at turn boundaries.
    pub async fn run(mut self, inbox: &mut mpsc::Receiver<String>, ctl: &Ctl) -> Ended {
        match self.resume_pending(ctl).await {
            Ok(Some(ended)) => return ended,
            Ok(None) => {}
            Err(e) => return Ended::Failed { reason: e.to_string() },
        }
        loop {
            if ctl.abort.is_cancelled() {
                return Ended::Stopped;
            }
            // A paused run holds the session here, before any more work or spending.
            if let Some(gate) = &ctl.gate
                && !gate.wait(&ctl.stop, &ctl.abort).await
            {
                return Ended::Stopped;
            }
            // A turn boundary: messages from the machine are stored before a stop lands here, so
            // the resumed session reads them.
            while let Ok(text) = inbox.try_recv() {
                if let Err(e) = self.push(ChatMessage::user_text(text), None).await {
                    return Ended::Failed { reason: e.to_string() };
                }
            }
            if ctl.stop.is_cancelled() {
                return Ended::Stopped;
            }
            if self.turns >= self.spec.max_turns {
                return Ended::OutOfTurns;
            }
            let alone = self.alone_note.take();
            if let Some(note) = self.turns_left_note().or(alone)
                && let Err(e) = self.push(ChatMessage::user_text(note), None).await
            {
                return Ended::Failed { reason: e.to_string() };
            }
            if self.needs_compaction() {
                match self.compact(false, ctl).await {
                    Ok(Compacted::Done) => {}
                    Ok(Compacted::Aborted) => return Ended::Stopped,
                    Err(e) => return Ended::Failed { reason: e.to_string() },
                }
            }
            let (reply, model) = match self.turn(ctl).await {
                TurnEnd::Good { reply, model } => (reply, model),
                TurnEnd::Park(reason) => return Ended::Parked { reason },
                TurnEnd::Aborted => return Ended::Stopped,
                TurnEnd::Failed(reason) => return Ended::Failed { reason },
            };
            self.turns += 1;
            let seq = self.next_seq;
            let parsed: Vec<Result<Value, String>> =
                reply.calls.iter().map(|c| args::parse(&c.name, &c.arguments)).collect();
            let calls: Vec<ToolCall> = reply
                .calls
                .iter()
                .zip(&parsed)
                .map(|(c, p)| ToolCall {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    arguments: args::echo(&c.arguments, p.as_ref().ok()),
                })
                .collect();
            self.note_alone(&calls);
            let message = ChatMessage::Assistant {
                reasoning: (!reply.reasoning.is_empty()).then_some(reply.reasoning),
                text: (!reply.text.trim().is_empty()).then_some(reply.text),
                tool_calls: calls.clone(),
            };
            if let Err(e) = self.push(message, Some(&model)).await {
                return Ended::Failed { reason: e.to_string() };
            }
            match self.run_calls(seq, &calls, parsed, &HashSet::new(), ctl).await {
                Ok(CallsEnd::Continue) => {}
                Ok(CallsEnd::End) => return Ended::Finished,
                Ok(CallsEnd::Park(reason)) => return Ended::Parked { reason },
                Ok(CallsEnd::Aborted) => return Ended::Stopped,
                Err(e) => return Ended::Failed { reason: e.to_string() },
            }
        }
    }

    /// What to tell the agent when its turns run low. It is stored as the conversation's newest
    /// message, so the provider's cache of everything before it stays valid. A session with few
    /// turns is not told in its first half.
    fn turns_left_note(&self) -> Option<String> {
        let left = self.spec.max_turns.saturating_sub(self.turns);
        if !TURNS_LEFT_NOTES.contains(&left) || self.turns < left {
            return None;
        }
        let submit =
            self.spec.tools.iter().find(|t| is_terminal_tool(&t.name) || t.name == "finish_desk").map_or_else(
                || "hand in what you have".to_owned(),
                |t| format!("submit what you have with `{}`", t.name),
            );
        Some(format!(
            "[andaime] {left} turns are left in this session. Start nothing new: complete the change you are on, \
             then {submit} and say what is still open. When the turns run out, work that was not submitted is lost."
        ))
    }

    /// Counts the replies that held one light call, and has the session told when there are many in a row,
    /// or when its checklist went alone, which moves nothing. Like [`Self::turns_left_note`] it becomes the
    /// newest message.
    fn note_alone(&mut self, calls: &[ToolCall]) {
        let [call] = calls else {
            self.alone = 0;
            return;
        };
        if !LIGHT_TOOLS.contains(&call.name.as_str()) {
            self.alone = 0;
            return;
        }
        self.alone = self.alone.saturating_add(1);
        let many = self.alone >= ALONE && (self.alone - ALONE).is_multiple_of(ALONE_AGAIN);
        self.alone_note = if many {
            Some(format!(
                "[andaime] Your last {} replies held one call each. A reply takes as long with one call as with six, \
                 so put several into one: all the files you want to read next, or a change and the command that tries \
                 it. They run in the order you write them.",
                self.alone
            ))
        } else if call.name == "todo" {
            Some("[andaime] `todo` went alone. Send it in one reply with your next step.".to_owned())
        } else {
            None
        };
    }

    /// Runs the calls a previous life of this session left unanswered, with the same exec ids.
    async fn resume_pending(&mut self, ctl: &Ctl) -> Result<Option<Ended>, JournalError> {
        let Some(at) = self.live.iter().rposition(|(_, m)| matches!(m, ChatMessage::Assistant { .. })) else {
            return Ok(None);
        };
        let Some((seq, ChatMessage::Assistant { tool_calls, .. })) = self.live.get(at) else { return Ok(None) };
        let (seq, calls) = (*seq, tool_calls.clone());
        let answered: HashSet<String> = self
            .live
            .iter()
            .skip(at + 1)
            .filter_map(|(_, m)| match m {
                ChatMessage::Tool { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        if calls.iter().all(|c| answered.contains(&c.id)) {
            return Ok(None);
        }
        tracing::info!(agent = %self.spec.agent, pending = calls.len() - answered.len(), "resuming unanswered tool calls");
        let parsed = calls.iter().map(|c| args::parse(&c.name, &c.arguments)).collect();
        Ok(match self.run_calls(seq, &calls, parsed, &answered, ctl).await? {
            CallsEnd::Continue => None,
            CallsEnd::End => Some(Ended::Finished),
            CallsEnd::Park(reason) => Some(Ended::Parked { reason }),
            CallsEnd::Aborted => Some(Ended::Stopped),
        })
    }

    async fn push(&mut self, message: ChatMessage, model: Option<&str>) -> Result<(), JournalError> {
        let seq = self.next_seq;
        self.journal.message(seq, &message, model).await?;
        self.live.push((seq, message));
        self.next_seq += 1;
        Ok(())
    }

    /// The messages of a request: the packet (with the checkpoint after it), then the live turns.
    fn messages(&self) -> Vec<ChatMessage> {
        let mut first = self.packet.clone();
        if let Some(cp) = &self.checkpoint {
            first.push_str(&compact::block(cp));
        }
        let mut out = Vec::with_capacity(self.live.len() + 2);
        out.push(ChatMessage::user_text(first));
        out.extend(self.live.iter().map(|(_, m)| m.clone()));
        out
    }

    /// The request before a route is chosen: its model and max_tokens are filled in per route.
    fn base_request(&self, retry: &Retry) -> ChatRequest {
        let mut messages = self.messages();
        if let Some(nudge) = retry.nudge {
            messages.push(ChatMessage::user_text(format!("[andaime] {}", nudge.text())));
        }
        ChatRequest {
            model: String::new(),
            system: self.spec.system.clone(),
            messages,
            tools: self.spec.tools.clone(),
            max_tokens: None,
            temperature: None,
            tool_choice: if retry.force_tool { ToolChoice::Required } else { ToolChoice::Auto },
        }
    }

    /// The messages of `base` as `route` takes them: the tools' pictures laid out, then all of it
    /// shortened to what the route gives its model whole. The order matters, since the lines of
    /// the pictures are text as well. `None` when they cannot be made short enough: the model
    /// would see only the end of them, so they are never sent.
    fn messages_for(base: &ChatRequest, route: &ModelRoute) -> Option<Vec<ChatMessage>> {
        let messages = pictures::lay_out(&base.messages, route.accepts_images);
        match route.breaker.reach().limit() {
            Some(limit) => shorten::fit(messages, reach::fixed_bytes(base), limit),
            None => Some(messages),
        }
    }

    /// The request for `route`: its model and answer limit, and the messages as it takes them.
    fn request_with(base: &ChatRequest, route: &ModelRoute, max_tokens: u32) -> Option<ChatRequest> {
        Some(ChatRequest {
            model: route.model.clone(),
            system: base.system.clone(),
            messages: Self::messages_for(base, route)?,
            tools: base.tools.clone(),
            max_tokens: Some(max_tokens),
            temperature: base.temperature,
            tool_choice: base.tool_choice.clone(),
        })
    }

    fn output_tokens(route: &ModelRoute, retry: &Retry) -> u32 {
        if retry.more_tokens { route.max_tokens.saturating_mul(2).min(MAX_TOKENS_CEILING) } else { route.max_tokens }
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
    fn summary_candidates(&self) -> Vec<ModelRoute> {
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

    /// The eligible routes for `kind`, ordered best first for failover. A route is eligible
    /// only when it accepts images (if a person attached any) and the prompt plus its answer fits
    /// its context window. When none is eligible the error says why, before anything is sent.
    /// A tool's pictures do not exclude a route, since their lines stand for them, but as long as
    /// no model has seen them the routes that can come first.
    fn plan_route(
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

    fn plan_routes_from(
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
        let total = candidates.len().max(1);
        let needs_images = request_needs_images(template);
        let prompt = self.prompt_tokens(template);
        let shown = pictures::tokens(&template.messages);
        let bytes = reach::text_bytes(template);
        let mut eligible: Vec<(usize, ModelRoute, u32)> = Vec::new();
        let mut saw_context = false;
        let mut max_window = 0u64;
        let mut min_needed = u64::MAX;
        let mut out_of_reach = None;
        let any_vision = candidates.iter().any(|r| r.accepts_images);
        let route_set: String =
            candidates.iter().map(|r| format!("{}/{}", r.provider.id(), r.model)).collect::<Vec<_>>().join("|");
        for (index, route) in candidates.into_iter().enumerate() {
            if needs_images && !route.accepts_images {
                continue;
            }
            let mut prompt = prompt;
            if let Some(limit) = route.breaker.reach().limit() {
                if Self::messages_for(template, &route).is_none() {
                    out_of_reach = out_of_reach.max(Some(limit));
                    continue;
                }
                prompt = prompt.min(estimate_text_tokens(limit));
            }
            let window = u64::from(route.context_window);
            let prompt = prompt.saturating_add(if route.accepts_images { shown } else { 0 });
            let max_tokens = match answer {
                Some(room) => {
                    let left = u32::try_from(window.saturating_sub(prompt)).unwrap_or(u32::MAX);
                    left.clamp(*room.start(), *room.end())
                }
                None => Self::output_tokens(&route, retry),
            };
            let needed = prompt.saturating_add(u64::from(max_tokens));
            if needed > window {
                saw_context = true;
                max_window = max_window.max(window);
                min_needed = min_needed.min(needed);
                continue;
            }
            eligible.push((index, route, max_tokens));
        }
        if eligible.is_empty() {
            if needs_images && !any_vision {
                return Err(ProviderError::Capability(
                    "no route for this role accepts images (set accepts_images = true on a provider)".into(),
                ));
            }
            if saw_context {
                return Err(ProviderError::ContextWindow(format!(
                    "needs about {min_needed} tokens with room for the answer; the largest eligible context window is {max_window}"
                )));
            }
            if let Some(limit) = out_of_reach {
                return Err(ProviderError::ContextWindow(format!(
                    "{bytes} characters without anything left to shorten; the most a route gives its model whole is \
                     {limit}"
                )));
            }
            return Err(ProviderError::Capability("no route can serve this request".into()));
        }
        let cursor = global_cursor(&route_set, total);
        let priority = self.ticket().priority;
        let outlooks: Vec<Outlook> = eligible
            .iter()
            .map(|(index, route, _)| {
                let sched = route.scheduler.snapshot();
                let load = with_rank(priority.rank(), || route.provider.load());
                let breaker = route.breaker.snapshot();
                let key = route_key(route);
                // A request takes its stream before it queues at the limiter, so the scheduler
                // counts the ones queued there too. Take the larger count, never their sum.
                let at_provider = load.in_use.saturating_add(load.queued);
                let active = u64::from(sched.in_use.max(at_provider))
                    .saturating_add(u64::try_from(sched.waiting.len()).unwrap_or(u64::MAX));
                let capacity =
                    u64::from(if load.capacity == 0 { sched.total } else { sched.total.min(load.capacity) }.max(1));
                // The provider can be full before this scheduler is: others use it too, and it
                // allows less at once after a refusal.
                let provider_rounds = if load.capacity > 0 && at_provider >= load.capacity {
                    f64::from(at_provider - load.capacity + 1) / f64::from(load.capacity)
                } else {
                    0.0
                };
                let health_permille = if breaker.turns == 0 {
                    0
                } else {
                    u64::from(breaker.bad).saturating_mul(1000) / u64::from(breaker.turns)
                };
                Outlook {
                    // The candidates come in the owner's order.
                    rank: if route.model == self.routes.main.model { 0 } else { index + 1 },
                    blocked: route.breaker.blocked_for(),
                    paused: Duration::from_millis(load.paused_ms),
                    failures: self.recent_failures(&key).saturating_add(self.route_penalty(&key)),
                    start_wait: Duration::from_millis(load.start_wait_ms),
                    rounds: route.scheduler.rounds_ahead(priority).max(provider_rounds),
                    pace: route.provider.pace(&route.model),
                    load_permille: active.saturating_mul(1000) / capacity,
                    active,
                    health_permille,
                    requests: load.requests,
                    rr: (index + total - cursor) % total,
                    sticky: use_sticky && self.sticky.as_ref() == Some(&key),
                }
            })
            .collect();
        let mut planned: Vec<PlannedRoute> = routing::order(&outlooks)
            .into_iter()
            .filter_map(|at| eligible.get(at))
            .map(|(index, route, max_tokens)| PlannedRoute {
                index: *index,
                route: route.clone(),
                max_tokens: *max_tokens,
            })
            .collect();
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

    /// This turn's failures on `key`; failures from earlier turns are expired.
    fn recent_failures(&self, key: &RouteKey) -> u32 {
        self.route_failures.get(key).map_or(0, |failure| {
            if self.turns.saturating_sub(failure.turn) < ROUTE_FAILURE_TURNS { failure.count } else { 0 }
        })
    }

    fn note_route_failure(&mut self, key: &RouteKey) {
        let turn = self.turns;
        let failure = self.route_failures.entry(key.clone()).or_insert(RouteFailure { count: 0, turn });
        bump_failure(failure, turn);
        if self.sticky.as_ref() == Some(key) {
            self.sticky = None;
        }
    }

    fn note_route_success(&mut self, key: &RouteKey) {
        self.route_failures.remove(key);
    }

    /// How long a model limit holds the route `key` back: what the server asked, the first time
    /// in a turn. When it refuses again after that wait, the wait it names is too short, and the
    /// route is held back for at least the usual one, for every session.
    fn model_wait(&mut self, key: &RouteKey, asked: Duration) -> Duration {
        let first = self.model_limited.insert(key.clone());
        if first { asked } else { asked.max(DEFAULT_MODEL_WAIT) }.min(MAX_ROUTE_COOLDOWN)
    }

    /// The selection penalty of a route flagged after repeated lazy or cut-off turns: another
    /// eligible route wins while one exists, without making the flagged route unusable outright.
    fn route_penalty(&self, key: &RouteKey) -> u32 {
        let lazy = if self.lazy_flagged.contains(key) { 100 } else { 0 };
        let truncated = if self.truncated_flagged.contains(key) { 50 } else { 0 };
        lazy + truncated
    }

    /// Counts one lazy or cut-off bad attempt on `key` for the session-wide streak.
    fn bump_quality_streak(&mut self, lazy: bool, key: &RouteKey) -> u32 {
        let map = if lazy { &mut self.lazy_streaks } else { &mut self.truncated_streaks };
        let n = map.entry(key.clone()).or_insert(0);
        *n = n.saturating_add(1);
        *n
    }

    fn flag_route(&mut self, lazy: bool, key: &RouteKey) {
        if lazy {
            self.lazy_flagged.insert(key.clone());
        } else {
            self.truncated_flagged.insert(key.clone());
        }
    }

    /// The route compaction should size by: among usable routes that accept the content, prefer
    /// ones that are not blocked, then those a turn starts on (main and pool) over the fallback
    /// and the rescue route, then the one that takes the most. Falls back to main.
    fn compaction_route(&self, needs_images: bool) -> &ModelRoute {
        let first = std::iter::once(&self.routes.main).chain(self.routes.pool.iter()).map(|route| (true, route));
        let later = self.routes.fallback.iter().chain(self.routes.rescue.iter()).map(|route| (false, route));
        first
            .chain(later)
            .filter(|(_, route)| self.route_usable(route) && (!needs_images || route.accepts_images))
            .max_by_key(|(first, route)| (route.breaker.blocked_for().is_zero(), *first, takes(route)))
            .map_or(&self.routes.main, |(_, route)| route)
    }

    fn needs_compaction(&self) -> bool {
        let base = self.base_request(&plain());
        let route = self.compaction_route(request_needs_images(&base));
        // With everything shortened as far as it goes, the agent's turns leave too little room for
        // the results it works with.
        if let Some(limit) = route.breaker.reach().limit() {
            let messages = pictures::lay_out(&base.messages, route.accepts_images);
            // The first message is the task with its checkpoint, which no compaction drops.
            let turns = messages.get(1..).unwrap_or_default();
            let all = reach::fixed_bytes(&base) + reach::bytes_of(&messages);
            if all > limit {
                if shorten::in_circles(turns) {
                    return true;
                }
                let own = reach::bytes_of(&shorten::shortest(turns));
                return reach::crowded(own, all - reach::bytes_of(turns), limit);
            }
        }
        let Some(req) = Self::request_with(&base, route, Self::output_tokens(route, &plain())) else { return true };
        let limit = u64::from(route.context_window) * u64::from(self.spec.compact_at_pct.min(95)) / 100;
        // `estimate_tokens` already includes the route's answer limit (as set on the request).
        estimate_tokens(&req) > limit
    }

    /// One good turn, through the ladder.
    async fn turn(&mut self, ctl: &Ctl) -> TurnEnd {
        let has_fallback = self.fallback_usable();
        let has_rescue = self.rescue_usable();
        let mut ladder = Ladder::new(self.spec.ladder, has_fallback, has_rescue);
        let mut retry = plain();
        let mut bads: Vec<Bad> = Vec::new();
        let mut compacted = false;
        // This turn's per-route failures start empty; the sticky route from the last good turn
        // is kept for cache locality and honored only while healthy and near the best load.
        self.route_failures.clear();
        self.model_limited.clear();
        self.lazy_attempts_turn.clear();
        self.turn_lazy_counted.clear();
        self.turn_truncated_counted.clear();
        self.turn_had_lazy = false;
        self.turn_had_truncated = false;
        loop {
            // No answer is under way while the retry waits: a stop lands here.
            if !retry.wait.is_zero() {
                tokio::select! {
                    biased;
                    () = ctl.abort.cancelled() => return TurnEnd::Aborted,
                    () = ctl.stop.cancelled() => return TurnEnd::Aborted,
                    () = tokio::time::sleep(retry.wait) => {}
                }
            }
            let Some(result) = self.attempt(retry.route, &retry, ctl, true).await else { return TurnEnd::Aborted };
            match result {
                Ok((reply, model)) => {
                    if !bads.is_empty() {
                        let resolution = match retry.route {
                            Route::Rescue => Resolution::Rescue,
                            Route::Fallback => Resolution::Fallback,
                            Route::Main if compacted => Resolution::Compaction,
                            Route::Main => Resolution::Retry,
                        };
                        self.journal.bad_turns(&bads, resolution).await;
                    }
                    // A turn with no lazy or cut-off attempt ends that streak; the next such
                    // answer starts from one again.
                    if !self.turn_had_lazy {
                        self.lazy_streaks.clear();
                        self.lazy_flagged.clear();
                    }
                    if !self.turn_had_truncated {
                        self.truncated_streaks.clear();
                        self.truncated_flagged.clear();
                    }
                    return TurnEnd::Good { reply, model };
                }
                Err(bad) => {
                    tracing::info!(agent = %self.spec.agent, kind = ?bad.kind, detail = %bad.detail, "bad turn");
                    let (kind, retry_after) = (bad.kind, bad.retry_after);
                    bads.push(bad);
                    // A route that became unavailable (cap reached, key refused) was dropped by
                    // the attempt. While the main route or a pool route remains, go back to it
                    // at once instead of letting the ladder park the session.
                    if kind == BadKind::Unavailable && self.main_usable() {
                        retry = Retry {
                            wait: Duration::ZERO,
                            route: Route::Main,
                            force_tool: false,
                            nudge: None,
                            more_tokens: false,
                        };
                        self.sticky = None;
                        continue;
                    }
                    ladder.set_routes(self.fallback_usable(), self.rescue_usable());
                    match ladder.on_bad(kind, retry_after, jitter()) {
                        Step::Retry(mut r) => {
                            // `Routes::get` gives the main route for the fallback once it moved.
                            let moved_now =
                                kind == BadKind::Unavailable && r.route == Route::Fallback && self.fallback_usable();
                            if moved_now {
                                self.move_to_fallback();
                            }
                            // A fallback or rescue route that turned out unavailable is not an
                            // option any more; use the remaining main/pool routes instead. Keep
                            // the wait: a route cooldown (model limit) may still be running.
                            if r.route == Route::Fallback && !moved_now && !self.fallback_usable() && self.main_usable()
                            {
                                r.route = Route::Main;
                            }
                            if r.route == Route::Rescue && !self.rescue_usable() && self.main_usable() {
                                r.route = Route::Main;
                            }
                            retry = r;
                        }
                        Step::Compact => {
                            match self.compact(kind == BadKind::Overflow, ctl).await {
                                Ok(Compacted::Done) => {}
                                Ok(Compacted::Aborted) => return TurnEnd::Aborted,
                                Err(e) => return TurnEnd::Failed(e.to_string()),
                            }
                            compacted = true;
                            self.sticky = None;
                            retry = plain();
                        }
                        Step::Park => {
                            self.journal.bad_turns(&bads, Resolution::Parked).await;
                            let last = bads.last().map_or(BadKind::Failed, |b| b.kind);
                            return TurnEnd::Park(format!(
                                "{} bad attempts in a row; the last: {}",
                                bads.len(),
                                last.label()
                            ));
                        }
                    }
                }
            }
        }
    }

    /// One attempt on the route kind: capability/context eligibility, the order of the pool
    /// ([`routing`]), failover across eligible routes on a start failure another route may not
    /// have, the breaker, a stream from the scheduler, the request. `None` when the session was aborted, or
    /// stopped before the request went out (nothing paid is lost then; once it is out, a stop
    /// waits for the answer).
    async fn attempt(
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
        let planned = match self.plan_route(kind, &template, retry, None, use_sticky) {
            Ok(planned) => planned,
            Err(error) => {
                self.journal.activity(Activity::Queued).await;
                return Some(Err(reply::classify_start(&error)));
            }
        };
        self.journal.activity(Activity::Queued).await;
        let role = self.spec.role.usage_role();
        let mut planned = VecDeque::from(planned);
        // The stream of the route it comes to from another one's line.
        let mut found: Option<Stream> = None;
        while let Some(candidate) = planned.pop_front() {
            let route = &candidate.route;
            let key = route_key(route);
            let held = found.take();
            if ctl.stop.is_cancelled() || ctl.abort.is_cancelled() {
                return None;
            }
            // A route cooling down after a model limit (shared through its breaker) is not sent
            // to: the ladder waits or switches to another route instead.
            if let Some(wait) = route.breaker.cooldown_remaining() {
                if self.sticky.as_ref() == Some(&key) {
                    self.sticky = None;
                }
                tracing::info!(
                    agent = %self.spec.agent,
                    provider = %route.provider.id(),
                    model = %route.model,
                    wait_ms = wait.as_millis(),
                    "the route is cooling down after a model limit"
                );
                return Some(Err(Bad {
                    kind: BadKind::ModelLimited,
                    detail: format!("the model is cooling down after a usage limit for {wait:?}"),
                    retry_after: Some(wait),
                    usage: None,
                }));
            }
            // The route may give less of a prompt than when the routes were planned.
            let Some(req) = Self::request_with(&template, route, candidate.max_tokens) else { continue };
            let admitted = tokio::select! {
                biased;
                () = ctl.stop.cancelled() => return None,
                admitted = route.breaker.admit(&ctl.abort) => admitted?,
            };
            let probe = matches!(admitted, Admit::Probe);
            let others = planned.iter().map(|other| other.route.clone());
            let others = others.filter(|other| self.no_worse(other)).collect();
            let slots = self.slots(route, ctl).or_elsewhere(held, others);
            let slots = Arc::new(if probe { slots } else { slots.unless_open(Arc::clone(&route.breaker)) });
            self.journal.activity(Activity::Thinking { model: &route.model }).await;
            let ceiling = Ceiling::of(&req);
            let sent = Sent::of(&req);
            let taken_for = estimate_prompt_tokens(&req);
            self.journal.streaming(Streaming::Started);
            let source: Arc<dyn SlotSource> = Arc::clone(&slots) as _;
            let Some(started) = start(&self.caller, route, role, self.ticket().priority, req, ctl, source).await else {
                if probe {
                    route.breaker.abandon_probe();
                }
                self.journal.streaming(Streaming::Dropped);
                return None;
            };
            if ctl.stop.is_cancelled() && started.as_ref().err().is_some_and(|e| matches!(e, ProviderError::Cancelled))
            {
                if probe {
                    route.breaker.abandon_probe();
                }
                self.journal.streaming(Streaming::Dropped);
                return None;
            }
            if let Some((free, stream)) = slots.left_for() {
                // A long line here and a free stream there, or this server is out: it goes there, and this one
                // is the next choice.
                if probe {
                    route.breaker.abandon_probe();
                }
                self.journal.streaming(Streaming::Dropped);
                let at = planned.iter().position(|other| route_key(&other.route) == free);
                let next = at.and_then(|at| planned.remove(at));
                planned.push_front(candidate);
                if let Some(next) = next {
                    planned.push_front(next);
                    found = stream;
                }
                continue;
            }
            let events = match started {
                Ok(events) => events,
                Err(error) => {
                    let mut bad = reply::classify_start(&error);
                    let cancelled = matches!(error, ProviderError::Cancelled);
                    let route_down = error.is_route_unavailable();
                    if route_down {
                        self.unusable.insert(key.clone());
                    }
                    if !cancelled {
                        self.note_route_failure(&key);
                    }
                    // Rate limits, model limits, route refusals and 4xx answers are not provider
                    // health faults; only real failures count for the breaker.
                    route.breaker.record_outcome(breaker_outcome_for_start(&error, bad.kind));
                    if let Some(mut wait) = route_cooldown(&error) {
                        if bad.kind == BadKind::ModelLimited {
                            wait = self.model_wait(&key, wait);
                            bad.retry_after = Some(wait);
                        }
                        route.breaker.cool_down(wait);
                    }
                    let failover = !cancelled && (error.may_fail_over() || bad.kind == BadKind::Overflow);
                    if failover && !planned.is_empty() {
                        self.journal.streaming(Streaming::Dropped);
                        tracing::warn!(
                            agent = %self.spec.agent,
                            provider = %route.provider.id(),
                            model = %route.model,
                            error = %error,
                            "failed over to another route in the pool"
                        );
                        continue;
                    }
                    self.journal.streaming(Streaming::Dropped);
                    if ctl.abort.is_cancelled() {
                        return None;
                    }
                    return Some(Err(bad));
                }
            };
            self.sticky = Some(key.clone());
            let collected = reply::collect(events, |e| self.journal.streaming(Streaming::Event(e))).await;
            let billed = collected.billed(ceiling);
            let nobodys_fault = matches!(
                &collected,
                reply::Collected::Failed { error, .. } if is_nobodys_fault(error)
            );
            let cut = self.was_cut(route, sent, &collected);
            if let reply::Collected::Done(reply) = &collected
                && let Some(usage) = reply.usage
                && !sent.pictures
                && taken_for >= COUNTED_FROM
            {
                self.counted = Some((taken_for, usage.input_tokens));
            }
            let mut outcome = reply::classify(collected);
            if let Some(cut) = cut {
                outcome = Err(cut);
            }
            if outcome.is_err() || ctl.abort.is_cancelled() {
                self.journal.streaming(Streaming::Dropped);
            }
            if let Some(u) = billed {
                self.journal.usage(role, route.provider.id(), &route.model, &u).await;
            }
            if ctl.abort.is_cancelled() {
                return None;
            }
            match &mut outcome {
                Ok(_) => {
                    route.breaker.record_outcome(BreakerOutcome::Success);
                    self.note_route_success(&key);
                    self.sticky = Some(key);
                }
                Err(bad) => {
                    let breaker_outcome = if nobodys_fault {
                        BreakerOutcome::Neutral
                    } else if bad.kind.is_provider_fault() {
                        BreakerOutcome::Fault
                    } else {
                        BreakerOutcome::Neutral
                    };
                    route.breaker.record_outcome(breaker_outcome);
                    if bad.kind == BadKind::ModelLimited {
                        let wait = self.model_wait(&key, bad.retry_after.unwrap_or(DEFAULT_MODEL_WAIT));
                        bad.retry_after = Some(wait);
                        route.breaker.cool_down(wait);
                    }
                    if bad.kind == BadKind::Unavailable {
                        self.unusable.insert(key.clone());
                    }
                    if bad.kind.is_provider_fault()
                        || nobodys_fault
                        || matches!(
                            bad.kind,
                            BadKind::Refused | BadKind::Overflow | BadKind::ModelLimited | BadKind::Unavailable
                        )
                    {
                        self.note_route_failure(&key);
                    }
                    match bad.kind {
                        BadKind::Lazy => {
                            self.turn_had_lazy = true;
                            let attempts = {
                                let n = self.lazy_attempts_turn.entry(key.clone()).or_insert(0);
                                *n = n.saturating_add(1);
                                *n
                            };
                            // One streak step per route per turn: repeated lazy answers inside
                            // one turn are the ladder's to retry, compact, rescue and park.
                            let streak = if self.turn_lazy_counted.insert(key.clone()) {
                                self.bump_quality_streak(true, &key)
                            } else {
                                self.lazy_streaks.get(&key).copied().unwrap_or(0)
                            };
                            tracing::info!(
                                agent = %self.spec.agent,
                                provider = %route.provider.id(),
                                model = %route.model,
                                streak,
                                attempts,
                                detail = %bad.detail,
                                "bad turn: the model answered without a tool call"
                            );
                            // Repeated lazy answers stop being sticky after the second turn (or
                            // the second attempt of this one) and flag the route after the
                            // limit, so another eligible route wins.
                            if streak >= 2 || attempts >= 2 {
                                self.sticky = None;
                            }
                            if streak >= LAZY_STREAK_LIMIT {
                                self.flag_route(true, &key);
                                self.note_route_failure(&key);
                            }
                        }
                        BadKind::Truncated => {
                            self.turn_had_truncated = true;
                            let streak = if self.turn_truncated_counted.insert(key.clone()) {
                                self.bump_quality_streak(false, &key)
                            } else {
                                self.truncated_streaks.get(&key).copied().unwrap_or(0)
                            };
                            tracing::info!(
                                agent = %self.spec.agent,
                                provider = %route.provider.id(),
                                model = %route.model,
                                streak,
                                detail = %bad.detail,
                                "bad turn: the answer hit the output limit"
                            );
                            if streak >= TRUNCATED_STREAK_LIMIT {
                                self.flag_route(false, &key);
                                self.note_route_failure(&key);
                            }
                        }
                        _ => {
                            // Any other bad turn clears the sticky preference: the route is not
                            // the safe choice for the next turn.
                            self.sticky = None;
                        }
                    }
                }
            }
            return Some(outcome.map(|reply| (reply, route.model.clone())));
        }
        let error = ProviderError::ContextWindow("no route gives its model the whole request any more".into());
        Some(Err(reply::classify_start(&error)))
    }

    /// Tokens of the prompt of `req`: the rough count, corrected by what the last one came to when that was more.
    fn prompt_tokens(&self, req: &ChatRequest) -> u64 {
        let rough = estimate_prompt_tokens(req);
        match self.counted {
            Some((taken_for, came_to)) if came_to > taken_for => {
                rough.saturating_mul(came_to).div_ceil(taken_for.max(1))
            }
            _ => rough,
        }
    }

    /// Where a request to `route` takes its stream.
    fn slots(&self, route: &ModelRoute, ctl: &Ctl) -> SchedulerSlots {
        SchedulerSlots::new(Arc::clone(&route.scheduler), self.ticket(), ctl.stop.clone(), ctl.gate.clone())
    }

    /// Whether `route` has given no reason lately to go there last.
    fn no_worse(&self, route: &ModelRoute) -> bool {
        let key = route_key(route);
        !self.unusable.contains(&key) && self.recent_failures(&key) == 0 && self.route_penalty(&key) == 0
    }

    /// Tells the route's [`Reach`](crate::Reach) how much of a request the model was given. When it
    /// was only a part, the answer is worth nothing, whatever it says: the bad turn to record.
    fn was_cut(&self, route: &ModelRoute, sent: Sent, collected: &reply::Collected) -> Option<Bad> {
        let given = collected.prompt_tokens();
        // Pictures are tokens as well, so a prompt with some that looks whole says nothing.
        if sent.pictures && !reach::is_cut(sent.bytes, given) {
            return None;
        }
        let sent = sent.bytes;
        if !route.breaker.reach().saw(sent, given) {
            return None;
        }
        let limit = route.breaker.reach().limit().unwrap_or(sent);
        tracing::warn!(
            agent = %self.spec.agent,
            provider = %route.provider.id(),
            model = %route.model,
            sent,
            given_tokens = given,
            limit,
            "the provider gave the model only part of the prompt: requests on this route are kept shorter for now"
        );
        Some(Bad {
            // Within the lowest limit there is: a retry would send the same again, and get the same.
            kind: if sent <= limit { BadKind::Overflow } else { BadKind::Cut },
            detail: format!(
                "the provider gave the model only {given} tokens of a prompt of {sent} characters; requests on this \
                 route now stay below {limit}"
            ),
            retry_after: None,
            usage: None,
        })
    }

    /// Replaces the older live turns with a checkpoint. A summarizer that fails leaves a plainer
    /// checkpoint; an abort while the summary is written leaves the turns as they are. Nothing
    /// here fails but the journal. After a request that was `too_long`, the next one must be shorter
    /// even if there seemed to be room for all of it: then only the last turn stays.
    async fn compact(&mut self, too_long: bool, ctl: &Ctl) -> Result<Compacted, JournalError> {
        // Each compaction of one task keeps fewer turns, so a stuck agent ends up close to a
        // fresh start with its notes. Size the kept turns by the largest capable pool route.
        let keep_pct: u64 = match self.compactions {
            0 => 20,
            1 => 10,
            _ => 0,
        };
        let only: Vec<ChatMessage> = self.live.iter().map(|(_, m)| m.clone()).collect();
        let has_images = messages_have_images(&only);
        let route = self.compaction_route(has_images);
        let at = if let Some(limit) = route.breaker.reach().limit() {
            // Requests on this route hold little and shorten the older turns themselves: the turns
            // that stay are counted as short as they get, a tenth of what the rules, the tools, the
            // task and the new checkpoint leave. The two files the agent read last stay as well when
            // that takes little more, since it would read them again straight away. It comes here
            // often, which does not mean that it is stuck.
            let fixed = reach::fixed_bytes(&self.base_request(&plain())) + self.packet.len();
            let room = limit.saturating_sub(fixed + compact::CHECKPOINT_CHARS);
            let mut short = shorten::shortest(&only);
            for message in &mut short {
                // The limit is on text: the pictures of one look are no reason to drop the turns
                // before it.
                if let ChatMessage::Tool { pictures, .. } = message {
                    pictures.clear();
                }
            }
            let files = shorten::newest_files(&only)
                .into_iter()
                .filter(|from| reach::bytes_of(short.get(*from..).unwrap_or_default()) <= room / 6);
            files.fold(compact::split(&short, estimate_text_tokens(room / 10)), usize::min)
        } else {
            compact::split(&only, takes(route) * keep_pct / 100)
        };
        let at = if at == 0 && too_long { compact::split(&only, 0) } else { at };
        if at == 0 {
            return Ok(Compacted::Done);
        }
        let Some(first_kept) = self.live.get(at).map(|(seq, _)| *seq) else { return Ok(Compacted::Done) };
        let dropped = only.get(..at).unwrap_or_default();
        let mut again = true;
        let text = loop {
            let previous = self.checkpoint.as_deref();
            let limit = self.summary_candidates().iter().filter_map(|r| r.breaker.reach().limit()).min();
            let most = compact::transcript_room(limit.unwrap_or(usize::MAX), &self.packet, previous);
            // The transcript keeps only text: a summary never sends images to a text-only route.
            let req = compact::request("", &self.packet, previous, dropped, most, *SUMMARY_TOKENS.end());
            match self.summarize(req, ctl).await {
                Summary::Text(text) => break text,
                // How much the route takes is known now: once more, with a shorter transcript.
                Summary::Cut if again => again = false,
                Summary::Cut | Summary::Failed => break compact::fallback(self.checkpoint.as_deref(), dropped),
                // The stop is not the summarizer's failure: the turns stay for the next life.
                Summary::Aborted => return Ok(Compacted::Aborted),
            }
        };
        let text = compact::within_limit(&text);
        self.journal.checkpoint(first_kept, &text).await?;
        tracing::info!(agent = %self.spec.agent, dropped = at, "compacted the live turns");
        self.checkpoint = Some(text);
        self.live.drain(..at);
        self.compactions += 1;
        Ok(Compacted::Done)
    }

    async fn summarize(&mut self, template: ChatRequest, ctl: &Ctl) -> Summary {
        'tries: for _ in 0..3 {
            if let Some(gate) = &ctl.gate
                && !gate.wait(&ctl.stop, &ctl.abort).await
            {
                return Summary::Aborted;
            }
            let candidates = self.summary_candidates();
            if candidates.is_empty() {
                tracing::info!(agent = %self.spec.agent, "no route for the compaction summary");
                return Summary::Failed;
            }
            let planned = match self.plan_routes_from(candidates, &template, &plain(), Some(&SUMMARY_TOKENS), false) {
                Ok(planned) => planned,
                Err(error) => {
                    tracing::info!(agent = %self.spec.agent, error = %error, "no route for the compaction summary");
                    return Summary::Failed;
                }
            };
            let routes_len = planned.len();
            for (pos, candidate) in planned.iter().enumerate() {
                let route = &candidate.route;
                let key = route_key(route);
                if ctl.stop.is_cancelled() || ctl.abort.is_cancelled() {
                    return Summary::Aborted;
                }
                if route.breaker.cooldown_remaining().is_some() {
                    if pos + 1 < routes_len {
                        continue;
                    }
                    tracing::info!(agent = %self.spec.agent, provider = %route.provider.id(), model = %route.model, "the summary route is cooling down");
                    return Summary::Failed;
                }
                let Some(req) = Self::request_with(&template, route, candidate.max_tokens) else { continue };
                let Some(admitted) = route.breaker.admit(&ctl.abort).await else { return Summary::Aborted };
                let probe = matches!(admitted, Admit::Probe);
                let slots: Arc<dyn SlotSource> = Arc::new(self.slots(route, ctl));
                let ceiling = Ceiling::of(&req);
                let sent = Sent::of(&req);
                let Some(started) =
                    start(&self.caller, route, UsageRole::Summary, self.ticket().priority, req, ctl, slots).await
                else {
                    if probe {
                        route.breaker.abandon_probe();
                    }
                    return Summary::Aborted;
                };
                if (ctl.abort.is_cancelled() || ctl.stop.is_cancelled())
                    && started.as_ref().err().is_some_and(|e| matches!(e, ProviderError::Cancelled))
                {
                    if probe {
                        route.breaker.abandon_probe();
                    }
                    return Summary::Aborted;
                }
                let collected = match started {
                    Ok(events) => reply::collect(events, |_| {}).await,
                    // Not started: the provider layer booked whatever it was billed.
                    Err(error) => {
                        tracing::info!(agent = %self.spec.agent, error = %error, "the compaction summary failed");
                        let bad = reply::classify_start(&error);
                        let cancelled = matches!(error, ProviderError::Cancelled);
                        let route_down = error.is_route_unavailable();
                        if route_down {
                            self.unusable.insert(key.clone());
                        }
                        if !cancelled {
                            self.note_route_failure(&key);
                        }
                        route.breaker.record_outcome(breaker_outcome_for_start(&error, bad.kind));
                        if let Some(wait) = route_cooldown(&error) {
                            route.breaker.cool_down(wait);
                        }
                        if !matches!(bad.kind, BadKind::Refused | BadKind::Overflow) {
                            self.sticky = None;
                        }
                        let failover = !cancelled && (error.may_fail_over() || bad.kind == BadKind::Overflow);
                        if failover && pos + 1 < routes_len {
                            continue;
                        }
                        if cancelled {
                            return Summary::Aborted;
                        }
                        // A model limit or an out-of-quota wait is not retried immediately: the
                        // route cooldown holds it, and the plainer digest stands in for now.
                        if error.is_model_limited()
                            || error.retry_after().is_some_and(|wait| wait > MAX_RETRY_PAUSE)
                            || !error.is_retryable()
                        {
                            return Summary::Failed;
                        }
                        continue 'tries;
                    }
                };
                let billed = collected.billed(ceiling);
                let nobodys_fault = matches!(
                    &collected,
                    reply::Collected::Failed { error, .. } if is_nobodys_fault(error)
                );
                let cut = self.was_cut(route, sent, &collected).is_some();
                // A summary answer is plain text (no tool call), so it is accepted from a Done
                // stream directly rather than through the turn classifier.
                let (summary_text, bad) = match collected {
                    reply::Collected::Done(r) if !r.text.trim().is_empty() => (Some(r.text), None),
                    other => (None, reply::classify(other).err()),
                };
                if let Some(u) = billed {
                    self.journal.usage(UsageRole::Summary, route.provider.id(), &route.model, &u).await;
                }
                if ctl.abort.is_cancelled() {
                    return Summary::Aborted;
                }
                if cut {
                    return Summary::Cut;
                }
                if let Some(text) = summary_text {
                    route.breaker.record_outcome(BreakerOutcome::Success);
                    self.note_route_success(&key);
                    self.sticky = Some(key);
                    return Summary::Text(text);
                }
                if let Some(bad) = bad {
                    let breaker_outcome = if nobodys_fault {
                        BreakerOutcome::Neutral
                    } else if bad.kind.is_provider_fault() {
                        BreakerOutcome::Fault
                    } else {
                        BreakerOutcome::Neutral
                    };
                    route.breaker.record_outcome(breaker_outcome);
                    if bad.kind == BadKind::ModelLimited {
                        let wait = bad.retry_after.unwrap_or(DEFAULT_MODEL_WAIT).min(MAX_ROUTE_COOLDOWN);
                        route.breaker.cool_down(wait);
                    }
                    if bad.kind == BadKind::Unavailable {
                        self.unusable.insert(key.clone());
                    }
                    if bad.kind.is_provider_fault()
                        || nobodys_fault
                        || matches!(
                            bad.kind,
                            BadKind::Refused | BadKind::Overflow | BadKind::ModelLimited | BadKind::Unavailable
                        )
                    {
                        self.note_route_failure(&key);
                    }
                    self.sticky = None;
                }
                continue 'tries;
            }
        }
        Summary::Failed
    }

    /// Runs one answer's calls and stores their results in order. Calls in `answered` already
    /// have results stored.
    async fn run_calls(
        &mut self,
        seq: u64,
        calls: &[ToolCall],
        parsed: Vec<Result<Value, String>>,
        answered: &HashSet<String>,
        ctl: &Ctl,
    ) -> Result<CallsEnd, JournalError> {
        let mut end = false;
        let mut park: Option<String> = None;
        // Consecutive read-only calls form a group that runs at once.
        let mut i = 0;
        let work: Vec<(usize, &ToolCall, Result<Value, String>)> = calls
            .iter()
            .zip(parsed)
            .enumerate()
            .map(|(n, (c, p))| (n, c, p))
            .filter(|(_, c, _)| !answered.contains(&c.id))
            .collect();
        while i < work.len() {
            let parallel = work.get(i).is_some_and(|(_, c, _)| self.spec.parallel.contains(&c.name));
            let mut j = i + 1;
            while parallel && work.get(j).is_some_and(|(_, c, _)| self.spec.parallel.contains(&c.name)) {
                j += 1;
            }
            let group = work.get(i..j).unwrap_or_default();
            let results = {
                let futures = group.iter().map(|(n, call, parsed)| self.one_call(seq, *n, call, parsed, ctl));
                tokio::select! {
                    biased;
                    () = ctl.abort.cancelled() => return Ok(CallsEnd::Aborted),
                    r = futures::future::join_all(futures) => r,
                }
            };
            // A call that saw the abort answers "cancelled": that is not its result. It is asked
            // again, with the same exec id, when the session resumes.
            if ctl.abort.is_cancelled() {
                return Ok(CallsEnd::Aborted);
            }
            for ((_, call, _), result) in group.iter().zip(results) {
                end |= result.end;
                // A session-ending tool failing with the identical error in a row is a stuck loop
                // (a state error such as `finish` on a task this session no longer owns, or a
                // terminal tool that is missing or refuses). Park with the error instead of
                // spending turns on it forever. Other tools' repeated errors belong to the
                // watchdog and the model's own retry loop.
                if result.is_error && is_terminal_tool(&call.name) {
                    let signature = tool_error_signature(call, &result.content);
                    let count = match self.repeated_tool_error.take() {
                        Some((prev, n)) if prev == signature => n.saturating_add(1),
                        _ => 1,
                    };
                    if count >= REPEATED_TOOL_ERRORS {
                        let first: String =
                            result.content.lines().next().unwrap_or_default().chars().take(160).collect();
                        park = Some(format!(
                            "the tool `{}` failed the same way {count} times in a row: {first}",
                            call.name
                        ));
                    }
                    self.repeated_tool_error = Some((signature, count));
                } else if !result.is_error {
                    self.repeated_tool_error = None;
                }
                let HostResult { content, images, .. } = result;
                self.push(ChatMessage::Tool { call_id: call.id.clone(), content, pictures: images }, None).await?;
            }
            i = j;
        }
        if let Some(reason) = park {
            return Ok(CallsEnd::Park(reason));
        }
        Ok(if end { CallsEnd::End } else { CallsEnd::Continue })
    }

    async fn one_call(
        &self,
        seq: u64,
        n: usize,
        call: &ToolCall,
        parsed: &Result<Value, String>,
        ctl: &Ctl,
    ) -> HostResult {
        if !self.spec.tools.iter().any(|t| t.name == call.name) {
            let mut names: Vec<&str> = self.spec.tools.iter().map(|t| t.name.as_str()).collect();
            names.sort_unstable();
            return HostResult::error(format!(
                "Error: there is no tool `{}`. Available tools: {}.",
                call.name,
                names.join(", ")
            ));
        }
        let args = match parsed {
            Ok(v) => v,
            Err(e) => return HostResult::error(e.clone()),
        };
        if let Err(refused) = self.spec.rules.check(&call.name, args) {
            return HostResult::error(refused);
        }
        if shorten::has_note(args) {
            return HostResult::error(
                "Error: these arguments hold the machine's note for a text that was left out of an earlier call, not \
                 the text itself. Nothing was run. Call the tool again with the whole text.",
            );
        }
        let detail = describe(&call.name, args);
        self.journal.activity(Activity::Tool { name: &call.name, detail: &detail }).await;
        let exec_id = format!("{}.{}.{seq}.{n}", self.spec.agent, self.spec.session);
        self.tools.call(HostCall { exec_id, name: &call.name, args, cancel: &ctl.abort }).await
    }
}

enum CallsEnd {
    Continue,
    End,
    /// Repeated identical tool errors: the session parks with the reason.
    Park(String),
    Aborted,
}

/// The identity of a failing tool result for the stuck-loop guard: the tool, its arguments and
/// the first part of the error text.
fn tool_error_signature(call: &ToolCall, content: &str) -> String {
    let head: String = content.chars().take(300).collect();
    format!("{}|{}|{}", call.name, call.arguments, head)
}

/// Tools that end a session when they succeed: their repeated identical errors are a stuck
/// loop no retry can fix.
fn is_terminal_tool(name: &str) -> bool {
    matches!(name, "finish" | "finish_review" | "verdict")
}

/// How a compaction ended.
enum Compacted {
    /// The live turns fit (again), with a new checkpoint if any were dropped.
    Done,
    /// The session was aborted while the summary was written: nothing changed.
    Aborted,
}

/// What a request had, to tell from its answer whether the model was given all of it.
#[derive(Clone, Copy)]
struct Sent {
    bytes: usize,
    /// Whether it showed pictures.
    pictures: bool,
}

impl Sent {
    fn of(req: &ChatRequest) -> Self {
        let picture = |p: &ContentPart| !matches!(p, ContentPart::Text { .. });
        let pictures =
            req.messages.iter().any(|m| matches!(m, ChatMessage::User { content } if content.iter().any(picture)));
        Self { bytes: reach::text_bytes(req), pictures }
    }
}

/// The compaction summarizer's answer.
enum Summary {
    Text(String),
    /// The route gave its model only part of the turns to summarize.
    Cut,
    /// Three tries brought no summary: the plain digest stands in.
    Failed,
    Aborted,
}

/// Tokens of a prompt that `route` can take: its context window or, when it is known to give its
/// model less than that, as much.
fn takes(route: &ModelRoute) -> u64 {
    let window = u64::from(route.context_window);
    route.breaker.reach().limit().map_or(window, |limit| window.min(estimate_text_tokens(limit)))
}

fn plain() -> Retry {
    Retry { wait: Duration::ZERO, route: Route::Main, force_tool: false, nudge: None, more_tokens: false }
}

/// Starts `req` on `route` for `caller`'s `role`, as urgent as `priority`. `None` when the session is aborted before the stream
/// reaches it: the request is dropped, and the provider layer books an attempt that was out.
/// Once it is here, an abort ends the stream where it is, so the caller books what arrived as an
/// answer cut short: each attempt is booked once, by one of the two.
async fn start(
    caller: &Arc<Caller>,
    route: &ModelRoute,
    role: UsageRole,
    priority: Priority,
    req: ChatRequest,
    ctl: &Ctl,
    slots: Arc<dyn SlotSource>,
) -> Option<Result<EventStream, ProviderError>> {
    let started = tokio::select! {
        biased;
        () = ctl.abort.cancelled() => return None,
        // The limiter's line goes by the same priority as the scheduler's: where starts are short, it
        // is there that a turn waits.
        started = at_rank(
            priority.rank(),
            on_behalf_of(
                Arc::clone(caller),
                booked_to(role, route.provider.stream_with_slot(req, ctl.abort.child_token(), Some(slots))),
            ),
        ) => started,
    };
    Some(started.map(|events| events.take_until(ctl.abort.clone().cancelled_owned()).boxed()))
}

fn jitter() -> Duration {
    use rand::RngExt as _;
    Duration::from_millis(rand::rng().random_range(0..=250))
}

/// Whether a person attached a picture: only a model that takes pictures can answer then.
fn request_needs_images(req: &ChatRequest) -> bool {
    messages_have_images(&req.messages)
}

fn messages_have_images(messages: &[ChatMessage]) -> bool {
    messages.iter().any(|m| match m {
        ChatMessage::User { content } => content.iter().any(|p| matches!(p, ContentPart::Image { .. })),
        _ => false,
    })
}

fn text_of(content: &[ContentPart]) -> String {
    content
        .iter()
        .filter_map(|p| match p {
            ContentPart::Text { text } => Some(text.as_str()),
            ContentPart::Image { .. } | ContentPart::Picture(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A short line for the panel: what a call does.
#[must_use]
pub fn describe(tool: &str, args: &Value) -> String {
    let field = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or_default();
    let s = match tool {
        "shell" => field("command").to_owned(),
        "read" | "write" | "edit" | "list" => field("path").to_owned(),
        "grep" | "glob" => field("pattern").to_owned(),
        _ => String::new(),
    };
    let s: String = s.lines().next().unwrap_or_default().chars().take(120).collect();
    if s.is_empty() { tool.to_owned() } else { format!("{tool}: {s}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_failure_entry_is_reset_not_revived() {
        let mut failure = RouteFailure { count: 5, turn: 2 };
        bump_failure(&mut failure, 3);
        assert_eq!((failure.count, failure.turn), (1, 3), "a failure next turn starts from one");
        bump_failure(&mut failure, 3);
        assert_eq!((failure.count, failure.turn), (2, 3), "failures in the same turn add up");
        bump_failure(&mut failure, 4);
        assert_eq!((failure.count, failure.turn), (1, 4));
    }

    #[test]
    fn rate_limits_and_refusals_are_neutral_for_the_breaker() {
        let rate = ProviderError::Status {
            status: 429,
            message: "slow down".into(),
            retry_after: Some(Duration::from_secs(5)),
        };
        assert_eq!(breaker_outcome_for_start(&rate, BadKind::Failed), BreakerOutcome::Neutral);
        assert_eq!(route_cooldown(&rate), None, "a short 429 is paced by the limiter");
        let concurrency = ProviderError::Status {
            status: 429,
            message: "Temporarily limited to 1 request at a time".into(),
            retry_after: None,
        };
        assert_eq!(
            route_cooldown(&concurrency),
            Some(CONCURRENCY_ROUTE_COOLDOWN),
            "a concurrency-limited route cools down briefly so another route is tried"
        );
        assert_eq!(breaker_outcome_for_start(&concurrency, BadKind::Failed), BreakerOutcome::Neutral);
        let quota = ProviderError::Status {
            status: 429,
            message: "out of quota".into(),
            retry_after: Some(Duration::from_secs(3600)),
        };
        assert_eq!(route_cooldown(&quota), Some(MAX_ROUTE_COOLDOWN));
        let limited = ProviderError::ModelLimited {
            status: Some(429),
            message: "shared usage limit".into(),
            retry_after: Duration::from_secs(30),
        };
        assert_eq!(breaker_outcome_for_start(&limited, BadKind::ModelLimited), BreakerOutcome::Neutral);
        assert_eq!(route_cooldown(&limited), Some(Duration::from_secs(30)));
        let refused = ProviderError::Status { status: 400, message: "bad".into(), retry_after: None };
        assert_eq!(breaker_outcome_for_start(&refused, BadKind::Refused), BreakerOutcome::Neutral);
        let server = ProviderError::Status { status: 503, message: "busy".into(), retry_after: None };
        assert_eq!(breaker_outcome_for_start(&server, BadKind::Failed), BreakerOutcome::Fault);
    }
}
