//! The overseer: reviews the run every `review_every` when something changed, and at once on an
//! escalation, but not twice within [`MIN_GAP`] unless the owner asks: what comes in meanwhile
//! joins the next review. It reads a compact digest of the run and acts only through controller tools: it
//! pauses, resumes or messages agents, asks for a re-plan, splits or reprioritizes a task, moves
//! the phase, and flags things for the owner. It never edits code. For a project without a
//! done-test it also ends the run (`finish_run`), which the controller refuses while a task is
//! open; once the run is done it reviews no more.
//!
//! Its system prompt and the head of its digest never change within a run, so the paid
//! provider's prompt cache serves them. When no eligible route is left past the daily caps it
//! records one event and waits for the next UTC day. A capped primary with a usable pool route
//! keeps reviewing normally: the session routes to the pool automatically.
//!
//! What agents wrote (titles, statuses, escalation reasons) reaches the digest quoted and
//! escaped, as data: it cannot forge a section of the digest or speak as the owner. The overseer
//! never lifts or changes a hold the owner set from the panel.
//!
//! It reaches the owner only on the owner's own matters (`run::desk`): `ask_owner` puts a
//! question on the owner's desk, `flag_owner` tells without asking. Anything else, the machine's
//! own work, it decides itself. The owner's answer comes back as an owner's escalation.

mod digest;
mod tools;

pub(crate) use digest::{DATA_NOTE, digest};
pub use tools::answer_line;
#[allow(unused_imports, reason = "re-exported for the run module and its tests")]
pub(super) use tools::ask_owner;

use super::desk::DESK;
use super::done::is_done;
use super::journal::{StoreJournal, encode_packet};
use super::plan::{CONTROL_CLUSTER, ControllerHost, PlanAsk, control_priority, ended_label, run_control_session};
use super::prove::{steers, words::OVERSEER_RULES};
use super::{Caller, LiveSessions, ModelRole, RunCtx, RunEvent, Unavailable, run_paused};
use crate::overview::HEALTH_AGENT;
use andaime_agent::{Ended, PathRules, Role, Saved, Spec, Ticket, system_prompt};
use andaime_store::{AgentState, Level, NewAgent, NewEvent, StoreError, now_ms};
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;
use tools::{offers_finish_run, tools};

pub use super::names::OVERSEER;

/// Who an escalation from the panel's owner comes from: the only escalations not quoted as data.
pub const OWNER: &str = "owner";
/// The title of the event that keeps what the owner wrote to an agent, up to the agent's name.
pub(super) const OWNER_WROTE: &str = "The owner wrote to ";
/// How the title of the event about a message of its own begins.
pub(super) const OVERSEER_WROTE: &str = "The overseer wrote to ";
/// Escalations the digest remembers, until a review finishes; the owner's are never dropped.
const MAX_ESCALATIONS: usize = 16;
/// The least time between two reviews the owner did not ask for: a plan or an agent needs that
/// long to show what the last one did.
const MIN_GAP: Duration = Duration::from_secs(4 * 60);
const DAY_MS: i64 = 86_400_000;
/// How the reason of a pause the overseer made starts.
pub(super) const PAUSED_BY: &str = "overseer:";
/// How long such a pause lasts. Agents were left paused for a whole night behind another task.
pub(super) const PAUSE: Duration = Duration::from_secs(45 * 60);
/// Most turns of one review: a review reads one digest and acts a little.
const REVIEW_TURNS: u32 = 12;

/// What the run's control agents need from the supervisor that runs the worker agents. The
/// controller implements it over the supervisor's handle.
#[async_trait]
pub trait AgentControl: Send + Sync {
    /// Pauses the agent at its next turn boundary, keeping its state.
    async fn pause(&self, agent: &str, reason: &str);
    /// Resumes a paused or stopped agent; `Err` says why it cannot (its task overlaps
    /// another task's file lease).
    async fn resume(&self, agent: &str) -> Result<(), String>;
    /// Delivers a message to the agent at its next turn boundary, or keeps it for its next session.
    async fn message(&self, agent: &str, text: &str) -> Told;
    /// Takes `task` off `agent` for good: its session on the task stops now and never resumes,
    /// the agent no longer holds the task, and its own hold stays.
    async fn release(&self, agent: &str, task: &str);
}

/// What became of a message to an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Told {
    /// Its session reads it at its next turn.
    Now,
    /// It is paused or between two sessions: it reads it when it goes on with its task.
    Later,
    /// It has no task, so there is nothing the message could be about.
    NoTask,
}

/// What the overseer acts through.
#[derive(Clone)]
pub struct Overseer {
    pub control: Arc<dyn AgentControl>,
    /// Re-plan requests for [`super::plan::run_plan_master`].
    pub replan: mpsc::Sender<PlanAsk>,
    /// The project's phases, in order (`[project] phases`).
    pub phases: Vec<String>,
    /// The tasks live sessions still work on, for the digest's occupancy oracle.
    pub live: LiveSessions,
}

/// When to review: at once on an escalation, at the next tick if anything else changed.
#[derive(Debug, Default)]
struct Trigger {
    /// The overseer's own name.
    me: String,
    dirty: bool,
    /// The owner wrote: that review does not wait for the gap.
    owner: bool,
}

impl Trigger {
    /// Takes in one event; `true` means review now.
    fn event(&mut self, event: &RunEvent) -> bool {
        match event {
            RunEvent::Escalation { agent, reason } => {
                self.owner |= agent == OWNER;
                self.dirty = true;
                !can_wait(agent, reason)
            }
            // The overseer's own activity is not news, nor its own questions to the owner.
            RunEvent::Agent { id } if *id == self.me => false,
            RunEvent::Desk => false,
            _ => {
                self.dirty = true;
                false
            }
        }
    }

    /// Something may have changed unseen: missed events, or a review that did not happen.
    fn changed(&mut self) {
        self.dirty = true;
    }

    fn tick(&self) -> bool {
        self.dirty
    }

    fn reviewed(&mut self) {
        (self.dirty, self.owner) = (false, false);
    }
}

/// Whether an escalation waits for the next regular review. The desk's hand-backs were open for
/// ten minutes already, and a warning about the run's health tells of the last quarter of an
/// hour: at once, these two made a review every five minutes of a whole night, most of which
/// changed nothing.
fn can_wait(agent: &str, reason: &str) -> bool {
    agent == DESK || (agent == HEALTH_AGENT && reason.starts_with("[warn]"))
}

/// Runs the overseer until the run shuts down. It listens to the run's events from this call
/// on, before the future is first polled, so nothing sent after it is missed.
pub fn run_overseer(ctx: RunCtx, overseer: Overseer) -> impl Future<Output = ()> + Send {
    let events = ctx.events.subscribe();
    overseer_loop(ctx, overseer, events)
}

/// Takes in one event: an escalation is kept for the next review that finishes. `true` means
/// review now.
fn take_in(event: &RunEvent, trigger: &mut Trigger, escalations: &mut VecDeque<(String, String)>) -> bool {
    if let RunEvent::Escalation { agent, reason } = event {
        let escalation = (agent.clone(), reason.clone());
        if !escalations.contains(&escalation) {
            let oldest = escalations.iter().position(|(from, _)| from != OWNER);
            if let Some(i) = oldest.filter(|_| escalations.len() >= MAX_ESCALATIONS) {
                escalations.remove(i);
            }
            escalations.push_back(escalation);
        }
    }
    trigger.event(event)
}

async fn overseer_loop(ctx: RunCtx, overseer: Overseer, mut events: broadcast::Receiver<RunEvent>) {
    // After a (re)start the overseer has not seen the run yet.
    let mut trigger = Trigger { me: ctx.names.overseer(), dirty: true, owner: false };
    let mut escalations: VecDeque<(String, String)> = VecDeque::new();
    let every = ctx.settings.review_every.max(Duration::from_secs(1));
    let mut next = Instant::now() + every;
    // When the last review is far enough back for another.
    let mut rested = Instant::now();
    loop {
        let now = tokio::select! {
            biased;
            () = ctx.shutdown.cancelled() => return,
            e = events.recv() => match e {
                Ok(event) => {
                    let now = take_in(&event, &mut trigger, &mut escalations);
                    // A paused run's changes wait; resuming the run reviews them at once.
                    now || (matches!(event, RunEvent::Run) && trigger.tick())
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    trigger.changed();
                    false
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
            () = tokio::time::sleep_until(next) => {
                next = Instant::now() + every;
                trigger.tick()
            }
        };
        if !now {
            continue;
        }
        if !trigger.owner && Instant::now() < rested {
            trigger.changed();
            next = next.min(rested);
            continue;
        }
        // Escalations that arrived together are one review, not one paid review each: take in
        // everything already waiting.
        loop {
            match events.try_recv() {
                Ok(event) => {
                    take_in(&event, &mut trigger, &mut escalations);
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => trigger.changed(),
                Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => break,
            }
        }
        // A done run is reviewed no more: nothing in it spends money again.
        if is_done(&ctx).await {
            tracing::info!("the run is done: the overseer stops");
            return;
        }
        // A paused run is reviewed no more while it is paused; its review waits for the resume.
        if run_paused(&ctx).await {
            trigger.changed();
            next = Instant::now() + every;
            continue;
        }
        // Reset first: whatever happens during the review is news for the next one.
        trigger.reviewed();
        match review(&ctx, &overseer, &escalations).await {
            Ok(true) => escalations.clear(),
            // Out of turns, failed or parked: the escalations wait for the next review, at the
            // next escalation or tick.
            Ok(false) => trigger.changed(),
            Err(ReviewError::Unavailable(Unavailable::OverBudget { provider })) => {
                wait_for_tomorrow(&ctx, &provider).await;
                trigger.changed();
            }
            Err(ReviewError::Unavailable(Unavailable::NotConfigured(_))) => {
                record(&ctx, Level::Warn, "No model is configured for the overseer", String::new()).await;
                return;
            }
            Err(e @ (ReviewError::Store(_) | ReviewError::Journal(_))) => {
                tracing::error!(error = %e, "an overseer review failed");
                trigger.changed();
            }
        }
        next = Instant::now() + every;
        rested = Instant::now() + MIN_GAP;
    }
}

/// Records one event and sleeps until the next UTC day, or shutdown.
async fn wait_for_tomorrow(ctx: &RunCtx, provider: &str) {
    let wait = until_next_utc_day(now_ms());
    record(
        ctx,
        Level::Note,
        "The overseer waits for tomorrow",
        format!("The {provider} budget for today is used up and no pool route is left; reviews resume at 00:00 UTC."),
    )
    .await;
    tokio::select! {
        () = ctx.shutdown.cancelled() => {}
        () = tokio::time::sleep(wait) => {}
    }
}

/// How long until the next UTC midnight, from `now_ms` (Unix milliseconds).
fn until_next_utc_day(now_ms: i64) -> Duration {
    let left = DAY_MS - now_ms.rem_euclid(DAY_MS);
    Duration::from_millis(u64::try_from(left).unwrap_or(0))
}

async fn record(ctx: &RunCtx, level: Level, title: &str, detail: String) {
    let event = NewEvent {
        level,
        kind: "overseer",
        subject: ctx.names.overseer(),
        title: title.into(),
        detail,
        link: "overview",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::error!(error = %e, "recording an overseer event failed");
    }
}

#[derive(Debug, thiserror::Error)]
enum ReviewError {
    #[error(transparent)]
    Unavailable(#[from] Unavailable),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Journal(#[from] andaime_agent::JournalError),
}

/// One review: a session on the digest, ended by `finish_review`. Returns whether it finished
/// that way; only then have the escalations been dealt with.
async fn review(
    ctx: &RunCtx,
    overseer: &Overseer,
    escalations: &VecDeque<(String, String)>,
) -> Result<bool, ReviewError> {
    let routes = ctx.models.routes(ModelRole::Overseer)?;
    let me = ctx.names.overseer();
    let agent =
        NewAgent { id: me.clone(), run_id: ctx.run_id, cluster: CONTROL_CLUSTER.into(), role: "overseer".into() };
    ctx.store.upsert_agent(agent).await?;
    let working = overseer.live.working_on();
    let packet = review_packet(ctx, escalations, &working).await?;
    let session = ctx.store.start_agent_session(&me, "review", None, &encode_packet(&packet)?).await?;
    let tools = tools(overseer, &ctx.settings);
    let spec = Spec {
        agent: me.clone(),
        session,
        role: Role::Overseer,
        system: system_prompt(Role::Overseer, None),
        tools: tools.iter().map(|t| t.spec()).collect(),
        parallel: std::collections::HashSet::new(),
        rules: PathRules::default(),
        ladder: ctx.settings.ladder,
        compact_at_pct: ctx.settings.compact_at_pct,
        max_turns: ctx.settings.max_turns.min(REVIEW_TURNS),
        // Behind the workers while the masters are moved to the bulk provider.
        ticket: Ticket {
            agent: me.clone(),
            what: "review".into(),
            priority: control_priority(ctx.models.as_ref()),
            unblocks: 0,
        },
    };
    let caller = Caller { agent: me.clone(), session, role: Role::Overseer, task: None };
    let host = Arc::new(ControllerHost::new(ctx.clone(), caller, tools, None));
    let journal = Arc::new(StoreJournal::new(ctx.clone(), &me, session));
    let ended = run_control_session(ctx, spec, routes, host, journal, Saved::new(packet)).await;
    ctx.store.end_agent_session(&me, session, ended_label(&ended)).await?;
    ctx.store.set_agent_activity(&me, AgentState::Idle, "").await?;
    if !matches!(ended, Ended::Finished | Ended::Stopped) {
        record(ctx, Level::Warn, "An overseer review did not finish", format!("{ended:?}")).await;
    }
    Ok(ended == Ended::Finished)
}

/// The review's packet: the digest, then what the overseer does with it.
pub(super) async fn review_packet(
    ctx: &RunCtx,
    escalations: &VecDeque<(String, String)>,
    working: &std::collections::HashSet<String>,
) -> Result<String, StoreError> {
    let mut d = digest(ctx, escalations, working).await?;
    let steered = steers(ctx).await;
    if steered {
        d.push_str("\n## How this project is steered\n\n");
        d.push_str(OVERSEER_RULES);
    }
    d.push_str("\nAct only where it helps, then call `finish_review`.\n");
    if !steered && offers_finish_run(&ctx.settings) {
        d.push_str(
            "This project has no done-test: when every task is merged and the goal is met, call `finish_run` with \
             a summary instead; it ends the run.\n",
        );
    }
    Ok(d)
}

#[cfg(test)]
mod tests;
