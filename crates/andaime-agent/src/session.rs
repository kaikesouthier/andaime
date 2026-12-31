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

mod attempt;
mod calls;
mod compaction;
mod notes;
mod outside;
mod request;
mod routes;
mod turn;

pub use outside::{
    Activity, Ended, Gate, HostCall, HostResult, Journal, JournalError, Resolution, Streaming, ToolHost,
};
pub use routes::{ModelRoute, Routes};
pub(crate) use routes::{RouteKey, route_key};

use crate::context::Role;
use crate::ladder::LadderConfig;
use crate::reply::Reply;
use crate::rules::PathRules;
use crate::scheduler::{Priority, Ticket};
use crate::talk::Talk;
use crate::urgency::Urgency;
use crate::{args, compact};
use andaime_core::{ChatMessage, ChatRequest, ToolCall, ToolSpec, UsageRole};
use andaime_provider::{Caller, EventStream, ProviderError, SlotSource, at_rank, booked_to, on_behalf_of};
use calls::CallsEnd;
use compaction::Compacted;
use futures::StreamExt;
use request::text_of;
use routes::RouteFailure;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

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

/// Stop at the next turn boundary (`stop`), or now (`abort`).
#[derive(Clone, Default)]
pub struct Ctl {
    pub stop: CancellationToken,
    pub abort: CancellationToken,
    /// Held at turn boundaries while the run is paused; `None` when there is no pause.
    pub gate: Option<Arc<dyn Gate>>,
    /// How urgent its turns are from now on, when that changes.
    pub urgency: Urgency,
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
    /// What the last good answer's prompt was taken for and what it came to, in tokens, per
    /// route and replay capability. Tables and code have more of them than a rough count by
    /// length says, and much of the next prompt is the same text; a ratio learned on one route
    /// does not hold for another tokenizer or wire.
    counted: HashMap<(RouteKey, bool), (u64, u64)>,
    /// What each model was sent last and what that came to, to notice an answer that was given less.
    talk: Talk,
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
            counted: HashMap::new(),
            talk: Talk::default(),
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
            if let Some(priority) = ctl.urgency.get() {
                self.spec.ticket.priority = priority;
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
