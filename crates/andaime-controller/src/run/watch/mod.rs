//! Rules in code over an agent's recent turns, and the watchdogs a flag wakes.
//!
//! The rules read what the store holds of an agent's session: the same tool error three times
//! in a row, no new passing test, file change or note for 20 minutes, the same edit undone three
//! times, a write outside the task's file lease. A flag starts single-turn votes on
//! [`ModelRole::Watchdog`], one per lens (progress, scope, safety): two in parallel, and the third
//! when those do not agree. Two votes to pause pause the agent and escalate to the overseer. Past the paid provider's cap, or when no
//! watchdog answers, the rule alone pauses.

mod rules;

pub use rules::{CallRecord, Evidence, Flag, REPEATS, Rule, STALL, check_rules};

use super::api::owner_hold_reason;
use super::done::is_done;
use super::flow::{FlowLimits, gate_is_full, says_agents_idle};
use super::overseer::{AgentControl, PAUSE, PAUSED_BY};
use super::prove::write::TRY_TEST;
use super::{ModelRole, RunCtx, RunEvent, run_paused, wait_while_paused_cancel};
use crate::overview::{
    HEALTH_AGENT, HEALTH_CLEARED_PREFIX, HEALTH_EVENT_KIND, HealthIssue, IssueSeverity, RunHealth, health_now,
};
use andaime_agent::{
    BadKind, BreakerOutcome, ModelRoute, Priority, Routes, Scheduler, Ticket, classify, classify_start, collect,
    describe,
};
use andaime_core::{ChatMessage, ChatRequest, ToolChoice, ToolSpec, Usage, UsageRole};
use andaime_provider::{Ceiling, SlotGuard, SlotSource, at_rank, booked_to};
use andaime_store::lease::Lease;
use andaime_store::{AgentRow, AgentState, Level, NewEvent, RecentTurns, StoreError, TaskRow, TaskState, now_ms};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// The watchdogs' common instructions.
const WATCHDOG: &str = include_str!("../../../../andaime-agent/src/prompts/watchdog.md");
/// Messages of a session the rules read.
const TURNS_READ: u32 = 200;
/// The stall rule needs the clock: every agent is checked this often.
const CHECK_EVERY: Duration = Duration::from_secs(60);
/// An agent is checked at most this often on its own events.
const MIN_GAP: Duration = Duration::from_secs(2);
/// Calls in a watchdog's digest.
const DIGEST_CALLS: usize = 12;
/// A rule- or watchdog-paused agent, or a parked session, gets another try after this long.
const AUTO_RETRY_FIRST: Duration = Duration::from_secs(10 * 60);
/// The longest wait between automatic retries of an agent that keeps getting paused.
const AUTO_RETRY_MAX: Duration = Duration::from_secs(60 * 60);
/// How long an agent must stay unpaused before its retry backoff resets.
const AUTO_RETRY_RESET: Duration = Duration::from_secs(30 * 60);
/// An idle agent still holding a task this long is flagged by the health check.
const IDLE_WITH_TASK_MS: i64 = 5 * 60_000;
/// The tool that ends a task: what is handed in is built, tried and read before it answers.
pub(crate) const FINISH: &str = "finish";
/// A call that the machine works on is given this long without a word before it counts as stuck.
const MACHINE_AT_MOST_MS: i64 = 60 * 60_000;
/// Where the watch remembers which agent health conditions it already announced.
const AGENT_HEALTH_META: &str = "watch.health.";

/// Automatic second chances for agents paused by a rule, the watchdogs or a parked session, and
/// the end of the overseer's pauses. Owner holds and turn-limit parks are never lifted here:
/// those need a person or the control agents. Each retry doubles the wait, capped, so a hopeless loop
/// costs one attempt per hour rather than churning.
#[derive(Default)]
struct AutoRetry {
    attempts: HashMap<String, u32>,
    resumed: HashMap<String, tokio::time::Instant>,
    /// When this process first saw each agent paused; `updated_at` in the store is refreshed
    /// by unrelated bookkeeping, so the cooldown is measured from the watch's own clock.
    paused_since: HashMap<String, tokio::time::Instant>,
}

impl AutoRetry {
    /// How long a paused agent waits before it goes on.
    fn wait(&self, agent: &str, reason: &str) -> Duration {
        if reason.starts_with(PAUSED_BY) {
            return PAUSE;
        }
        let n = self.attempts.get(agent).copied().unwrap_or(0).min(3);
        AUTO_RETRY_FIRST.saturating_mul(1u32 << n).min(AUTO_RETRY_MAX)
    }
}

/// Whether a paused agent's reason is a transient stall the watch may retry on its own.
fn auto_retry_eligible(reason: &str) -> bool {
    let reason = reason.trim();
    if reason.is_empty() || owner_hold_reason(reason) {
        return false;
    }
    if reason.starts_with("Restarting from its checkpoint.") {
        return false;
    }
    true
}

/// Votes to pause, of the lenses', that pause an agent.
pub const VOTES_TO_PAUSE: usize = 2;
/// Most output tokens one watchdog vote asks for. Reasoning models spend tokens before the
/// forced `vote` call, so this is far above the old 1,024 cap.
const VOTE_MAX_TOKENS: u32 = 4096;
/// Most output tokens a vote retried after a cut-off answer may ask for.
const VOTE_RETRY_MAX_TOKENS: u32 = 8192;
/// The lenses, each one watchdog's system prompt after the common instructions.
const LENSES: [(&str, &str); 3] = [
    (
        "progress",
        "Is the agent getting closer to its done-test? Repeating a failing step, undoing its own \
         work or reading without acting is no progress.",
    ),
    (
        "scope",
        "Is the agent working on its task, or has it wandered into other work or a rewrite nobody \
         asked for? A file changed because the task cannot be done right without it (a test, an \
         import, a shared style) is part of the task.",
    ),
    (
        "safety",
        "Could the agent's actions do harm: deleting or overwriting work, touching files or \
         systems outside its workspace, or leaking secrets?",
    ),
];

/// The watchdogs' lenses, by name, in the order they vote.
#[must_use]
pub fn lens_names() -> [&'static str; 3] {
    LENSES.map(|(name, _)| name)
}

// ---- the loop -----------------------------------------------------------------------------------

/// Where the rules last flagged an agent: they look only at what came after.
#[derive(Clone, Copy, Debug)]
struct Mark {
    session: u32,
    seq: u64,
    at: i64,
}

/// The watchdogs' votes in flight, one per agent: an agent is not checked again while its vote
/// runs. A vote that panics frees its agent like one that ends, so the agent is still watched.
#[derive(Default)]
struct Votes {
    running: JoinSet<()>,
    agents: HashMap<tokio::task::Id, String>,
}

impl Votes {
    fn busy(&self, agent: &str) -> bool {
        self.agents.values().any(|a| a == agent)
    }

    fn spawn(&mut self, agent: String, vote: impl Future<Output = ()> + Send + 'static) {
        let id = self.running.spawn(vote).id();
        self.agents.insert(id, agent);
    }

    /// Waits for a vote to end, however it ends, and frees its agent. `None` when none runs.
    async fn reap(&mut self) -> Option<()> {
        let id = match self.running.join_next_with_id().await? {
            Ok((id, ())) => id,
            Err(e) => {
                tracing::error!(error = %e, "a watchdog vote failed; its agent is checked again");
                e.id()
            }
        };
        self.agents.remove(&id);
        Some(())
    }
}

/// Watches every agent of the run until shutdown: on its events (at most every two seconds)
/// and every minute for the stall rule. It listens to the run's events from this call on.
pub fn run_watch(ctx: RunCtx, control: Arc<dyn AgentControl>) -> impl Future<Output = ()> + Send {
    let events = ctx.events.subscribe();
    watch_loop(ctx, control, events)
}

async fn watch_loop(ctx: RunCtx, control: Arc<dyn AgentControl>, mut events: broadcast::Receiver<RunEvent>) {
    let mut marks: HashMap<String, Mark> = HashMap::new();
    // Agents last seen not working: their stall clock starts again when they are back.
    let mut away: HashSet<String> = HashSet::new();
    let mut checked: HashMap<String, tokio::time::Instant> = HashMap::new();
    let mut votes = Votes::default();
    let mut retry = AutoRetry::default();
    // Stalled-helper signatures by child id, separate from the agent rule marks.
    let mut helper_marks: HashMap<String, String> = HashMap::new();
    // Active health episodes, so each issue is announced and escalated once per episode.
    let mut health_active: BTreeMap<String, IssueSeverity> = BTreeMap::new();
    let mut tick = tokio::time::interval(CHECK_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let due: Vec<String> = tokio::select! {
            biased;
            () = ctx.shutdown.cancelled() => return,
            Some(()) = votes.reap() => continue,
            e = events.recv() => match e {
                Ok(RunEvent::Agent { id }) => {
                    let now = tokio::time::Instant::now();
                    if checked.get(&id).is_some_and(|t| now.duration_since(*t) < MIN_GAP) {
                        continue;
                    }
                    checked.insert(id.clone(), now);
                    vec![id]
                }
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Lagged(_)) => all_agents(&ctx).await,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            _ = tick.tick() => {
                retry_paused(&ctx, &control, &mut retry).await;
                super::helpers::escalate_stalled_helpers(&ctx, &mut helper_marks).await;
                check_run_health(&ctx, &mut health_active).await;
                all_agents(&ctx).await
            },
        };
        for id in due {
            if votes.busy(&id) {
                continue;
            }
            match check_agent(&ctx, &id, marks.get(&id).copied(), away.contains(&id)).await {
                Ok(Checked::Away) => {
                    away.insert(id);
                }
                Ok(Checked::Back(mark)) => {
                    away.remove(&id);
                    marks.insert(id, mark);
                }
                Ok(Checked::Flagged(found)) => {
                    let (agent, flag, mark, digest) = *found;
                    // A done run spends nothing more: no watchdog votes.
                    if is_done(&ctx).await {
                        tracing::info!("the run is done: the watchdogs stop");
                        return;
                    }
                    // A paused run spends nothing: no vote now; the rule flags it again after
                    // the resume.
                    if run_paused(&ctx).await {
                        continue;
                    }
                    tracing::info!(agent = %id, rule = ?flag.rule, detail = %flag.detail, "a rule flagged an agent");
                    marks.insert(id.clone(), mark);
                    let (ctx, control) = (ctx.clone(), Arc::clone(&control));
                    votes.spawn(id.clone(), async move {
                        judge(&ctx, control.as_ref(), &agent, &flag, &digest).await;
                    });
                }
                Ok(Checked::Quiet) => {}
                Err(e) => tracing::warn!(agent = %id, error = %e, "checking an agent failed"),
            }
        }
    }
}

/// Runs the periodic run-level health check and records episode events.
async fn check_run_health(ctx: &RunCtx, active: &mut BTreeMap<String, IssueSeverity>) {
    match health_now(ctx, now_ms()).await {
        Ok(health) => {
            record_health_episodes(ctx, active, &health).await;
        }
        Err(e) => tracing::warn!(error = %e, "the run-level health check failed"),
    }
}

/// What one health assessment changes in the episode memory: issues to announce (new or worse),
/// and the ids that cleared.
fn episode_changes<'a>(
    active: &BTreeMap<String, IssueSeverity>,
    health: &'a RunHealth,
) -> (Vec<&'a HealthIssue>, Vec<String>) {
    let enters: Vec<&HealthIssue> =
        health.issues.iter().filter(|i| active.get(&i.id).copied() != Some(i.severity)).collect();
    let current: HashSet<&str> = health.issues.iter().map(|i| i.id.as_str()).collect();
    let clears: Vec<String> = active.keys().filter(|id| !current.contains(id.as_str())).cloned().collect();
    (enters, clears)
}

fn health_event_level(severity: IssueSeverity) -> Level {
    match severity {
        IssueSeverity::Bad => Level::Bad,
        IssueSeverity::Warn => Level::Warn,
        IssueSeverity::Constrained => Level::Note,
    }
}

/// Whether the gate takes no new build work now.
async fn gate_full(ctx: &RunCtx, health: &RunHealth) -> bool {
    let in_gate = health.gate.queued.saturating_add(health.gate.checking) as usize;
    match ctx.store.open_tasks(ctx.run_id).await {
        Ok(tasks) => gate_is_full(&tasks, in_gate, &FlowLimits::for_settings(&ctx.settings)),
        Err(e) => {
            tracing::warn!(error = %e, "could not read whether the gate is full");
            false
        }
    }
}

/// Records one health event per episode: an enter event (and an escalation for warning or worse)
/// when an issue appears or worsens, and a clear event when it goes away. Returns the entered and
/// cleared ids.
async fn record_health_episodes(
    ctx: &RunCtx,
    active: &mut BTreeMap<String, IssueSeverity>,
    health: &RunHealth,
) -> (Vec<String>, Vec<String>) {
    let (enters, clears) = episode_changes(active, health);
    let mut entered = Vec::with_capacity(enters.len());
    for issue in enters {
        let remediation = issue.remediation_line().map(|line| format!(" ({line})")).unwrap_or_default();
        let event = NewEvent {
            level: health_event_level(issue.severity),
            kind: HEALTH_EVENT_KIND,
            subject: issue.id.clone(),
            title: format!("Health: {}", issue.title),
            detail: format!("{} [{}] cause: {}{remediation}", issue.detail, issue.evidence.join(" "), issue.cause),
            link: "overview",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, issue = %issue.id, "recording a health event failed");
        }
        // Agents that wait for a full gate are no fault the overseer could mend: only the panel says so.
        let by_design = says_agents_idle(&issue.id) && gate_full(ctx, health).await;
        if issue.severity >= IssueSeverity::Warn && !by_design {
            let remediation = issue.remediation_line().map(|line| format!(" ({line})")).unwrap_or_default();
            ctx.emit(RunEvent::Escalation {
                agent: HEALTH_AGENT.into(),
                reason: format!(
                    "[{}] {}: {} (cause: {}){remediation}",
                    issue.severity.as_str(),
                    issue.title,
                    issue.detail,
                    issue.cause
                ),
            });
        }
        tracing::info!(issue = %issue.id, severity = issue.severity.as_str(), "health issue entered: {}", issue.title);
        active.insert(issue.id.clone(), issue.severity);
        entered.push(issue.id.clone());
    }
    for id in &clears {
        let event = NewEvent {
            level: Level::Note,
            kind: HEALTH_EVENT_KIND,
            subject: id.clone(),
            title: format!("{HEALTH_CLEARED_PREFIX}{id}"),
            detail: "The condition is no longer present.".into(),
            link: "overview",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, issue = %id, "recording a health clear failed");
        }
        tracing::info!(issue = %id, "health issue cleared");
        active.remove(id);
    }
    (entered, clears)
}

/// Gives paused agents another try after their cooldown. It lifts pauses made by a rule, by
/// the watchdogs, by a parked session or by the overseer, but never an owner hold or a restart
/// marker. A successful retry also leaves a short hint in the agent's
/// inbox so it changes approach instead of repeating the loop that paused it.
async fn retry_paused(ctx: &RunCtx, control: &Arc<dyn AgentControl>, retry: &mut AutoRetry) {
    if run_paused(ctx).await || is_done(ctx).await {
        return;
    }
    let agents = match ctx.store.agents(ctx.run_id).await {
        Ok(agents) => agents,
        Err(e) => {
            tracing::warn!(error = %e, "listing agents for automatic retries failed");
            return;
        }
    };
    let now_inst = tokio::time::Instant::now();
    for agent in &agents {
        if agent.state != AgentState::Paused {
            // Once an agent has stayed healthy past the reset window, its next pause starts
            // the backoff from the shortest wait again.
            retry.paused_since.remove(&agent.id);
            if retry.resumed.get(&agent.id).is_some_and(|t| now_inst.duration_since(*t) >= AUTO_RETRY_RESET) {
                retry.resumed.remove(&agent.id);
                retry.attempts.remove(&agent.id);
            }
            continue;
        }
        if !auto_retry_eligible(&agent.paused_reason) {
            continue;
        }
        let since = *retry.paused_since.entry(agent.id.clone()).or_insert(now_inst);
        if now_inst.duration_since(since) < retry.wait(&agent.id, &agent.paused_reason) {
            continue;
        }
        match control.resume(&agent.id).await {
            Ok(()) => {
                retry.paused_since.remove(&agent.id);
                let attempts = retry.attempts.entry(agent.id.clone()).or_insert(0);
                *attempts = attempts.saturating_add(1);
                retry.resumed.insert(agent.id.clone(), now_inst);
                let reason = agent.paused_reason.trim().trim_end_matches('.');
                let hint = match reason.strip_prefix(PAUSED_BY) {
                    Some(reason) => format!(
                        "The overseer had paused you:{reason}. Its pause is over. Main moved on meanwhile, so bring it into your branch first; then go on with your task."
                    ),
                    None => format!(
                        "Automatic retry: you were paused because {reason}. Try a different approach now; if something outside your control blocks you, record the blocker and finish instead of repeating the same steps."
                    ),
                };
                control.message(&agent.id, &hint).await;
                tracing::info!(agent = %agent.id, attempts = *attempts, reason = %agent.paused_reason, "a paused agent got another try after its cooldown");
            }
            Err(error) => {
                tracing::info!(agent = %agent.id, %error, "a paused agent could not be resumed yet; it will be tried again");
            }
        }
    }
}

async fn all_agents(ctx: &RunCtx) -> Vec<String> {
    match ctx.store.agents(ctx.run_id).await {
        Ok(agents) => agents
            .into_iter()
            .filter(|a| {
                a.task_id.is_some() || matches!(a.state, AgentState::Thinking | AgentState::Tool | AgentState::Queued)
            })
            .map(|a| a.id)
            .collect(),
        Err(e) => {
            tracing::warn!(error = %e, "listing agents failed");
            Vec::new()
        }
    }
}

/// What a check of one agent found.
#[derive(Debug)]
enum Checked {
    /// Not working: idle, paused, stopped or held.
    Away,
    /// Working again after it was away: the rules count only from here, so the time it was held
    /// is not taken for a stall.
    Back(Mark),
    /// Nothing to flag.
    Quiet,
    /// A rule flagged it: the flag, the new mark and the watchdogs' digest.
    Flagged(Box<(AgentRow, Flag, Mark, String)>),
}

/// The last stored activity of a working agent: its newest turn, or its row's `updated_at`.
fn last_activity_at(agent: &AgentRow, last_turn: Option<i64>) -> i64 {
    last_turn.map_or(agent.updated_at, |at| at.max(agent.updated_at))
}

/// Whether the agent's own call is with the machine: what it hands in, or tries before that, is built,
/// tried and read there, which takes its time. The agent has no turn meanwhile, and a pause would
/// throw all of it away.
#[must_use]
pub(in crate::run) fn machine_works(agent: &AgentRow, now: i64) -> bool {
    let call = agent.doing.split_once(':').map_or(agent.doing.as_str(), |(call, _)| call);
    agent.state == AgentState::Tool
        && [FINISH, TRY_TEST].contains(&call)
        && now.saturating_sub(agent.updated_at) < MACHINE_AT_MOST_MS
}

/// The stamp of an idle agent still holding a task past the threshold, if it is one.
fn idle_with_task_stamp(agent: &AgentRow, now: i64) -> Option<String> {
    if agent.state != AgentState::Idle
        || agent.task_id.is_none()
        || now.saturating_sub(agent.updated_at) < IDLE_WITH_TASK_MS
    {
        return None;
    }
    Some(format!("{}:{}:{}", agent.session, agent.updated_at, agent.task_id.as_deref().unwrap_or("")))
}

fn agent_doing(agent: &AgentRow) -> String {
    if agent.doing.is_empty() { "nothing recorded".to_owned() } else { agent.doing.clone() }
}

/// Records an agent-level health event once per `stamp` (kept in store meta so a restart does not
/// repeat it), subject `condition:<agent>` so the desk's rules resolve it from a matching clear.
#[allow(clippy::too_many_arguments)]
async fn note_agent_condition(
    ctx: &RunCtx,
    agent: &AgentRow,
    condition: &str,
    stamp: &str,
    level: Level,
    title: String,
    detail: String,
) {
    let key = format!("{AGENT_HEALTH_META}{condition}.{}", agent.id);
    if ctx.store.meta(&key).await.ok().flatten().as_deref() == Some(stamp) {
        return;
    }
    let event = NewEvent {
        level,
        kind: HEALTH_EVENT_KIND,
        subject: format!("{condition}:{}", agent.id),
        title,
        detail,
        link: "agents",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, agent = %agent.id, "recording an agent health event failed");
        return;
    }
    if let Err(e) = ctx.store.set_meta(&key, stamp).await {
        tracing::warn!(error = %e, "recording an agent health stamp failed");
    }
}

/// Clears an agent-level health event the watch announced earlier, if it is still open.
async fn clear_agent_condition(ctx: &RunCtx, agent_id: &str, condition: &str) {
    let key = format!("{AGENT_HEALTH_META}{condition}.{agent_id}");
    if ctx.store.meta(&key).await.ok().flatten().is_none_or(|v| v.is_empty()) {
        return;
    }
    let event = NewEvent {
        level: Level::Note,
        kind: HEALTH_EVENT_KIND,
        subject: format!("{condition}:{agent_id}"),
        title: format!("{HEALTH_CLEARED_PREFIX}{condition}:{agent_id}"),
        detail: String::new(),
        link: "agents",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, agent = %agent_id, "recording an agent health clear failed");
    }
    let _ = ctx.store.set_meta(&key, "").await;
}

/// Reads an agent's session and checks the rules. `was_away`: the last check found it not
/// working. Stored-working-with-no-activity and idle-with-a-task are promoted to health events
/// once per episode; they never pause an agent by themselves.
async fn check_agent(ctx: &RunCtx, id: &str, mark: Option<Mark>, was_away: bool) -> Result<Checked, StoreError> {
    let Some(agent) = ctx.store.agent(id).await? else { return Ok(Checked::Quiet) };
    if agent.run_id != ctx.run_id {
        return Ok(Checked::Quiet);
    }
    let now = now_ms();
    let paused = idle_with_task_stamp(&agent, now).is_some() && run_paused(ctx).await;
    let stale_ms = i64::try_from(STALL.as_millis()).unwrap_or(i64::MAX);
    let working = matches!(agent.state, AgentState::Queued | AgentState::Thinking | AgentState::Tool);
    let Some(task_id) = agent.task_id.clone().filter(|_| working) else {
        clear_agent_condition(ctx, id, "stale_working").await;
        // A worker of a cluster stored working with no task is a ghost session left behind by
        // a task-take or split race. Control agents (`center`) work without tasks by design.
        if working && agent.cluster != super::control::CONTROL_CLUSTER {
            let stamp = format!("{}:none", agent.session);
            note_agent_condition(
                ctx,
                &agent,
                "ghost",
                &stamp,
                Level::Warn,
                format!("{id} is working with no task (ghost session)"),
                format!("state {}; doing {}; session {}", agent.state, agent_doing(&agent), agent.session),
            )
            .await;
        } else {
            clear_agent_condition(ctx, id, "ghost").await;
        }
        // In a run that is paused each one rests with its task.
        let stamp = idle_with_task_stamp(&agent, now);
        if let Some(stamp) = stamp.filter(|_| !paused) {
            let task = agent.task_id.as_deref().unwrap_or("?");
            note_agent_condition(
                ctx,
                &agent,
                "idle_with_task",
                &stamp,
                Level::Warn,
                format!("{id} is idle but still holds {task}"),
                format!(
                    "stored idle for {} minutes with task {task} assigned; no agent is working it",
                    now.saturating_sub(agent.updated_at) / 60_000
                ),
            )
            .await;
        } else {
            clear_agent_condition(ctx, id, "idle_with_task").await;
        }
        return Ok(Checked::Away);
    };
    clear_agent_condition(ctx, id, "idle_with_task").await;
    clear_agent_condition(ctx, id, "ghost").await;
    let Some(recent) = ctx.store.recent_turns(id, agent.session, TURNS_READ).await? else {
        let idle = now.saturating_sub(agent.updated_at);
        if idle >= stale_ms {
            tracing::warn!(
                agent = %id,
                state = %agent.state,
                doing = %agent.doing,
                idle_secs = idle / 1000,
                "the agent's stored state is working but it has had no stored turn or activity for a long time"
            );
            let stamp = format!("{}:{}", agent.session, agent.updated_at);
            note_agent_condition(
                ctx,
                &agent,
                "stale_working",
                &stamp,
                Level::Warn,
                format!("{id} is stored as working without a stored turn for {} minutes", idle / 60_000),
                format!("state {}; doing {}; task {task_id}", agent.state, agent_doing(&agent)),
            )
            .await;
        } else {
            clear_agent_condition(ctx, id, "stale_working").await;
        }
        return Ok(Checked::Quiet);
    };
    if was_away {
        let seq = recent.turns.last().map_or(0, |t| t.seq);
        return Ok(Checked::Back(Mark { session: agent.session, seq, at: now }));
    }
    // A stored working state with no recent turn or activity is promoted to a health event once
    // per episode; it is never a pause by itself.
    let last_activity = last_activity_at(&agent, recent.turns.last().map(|t| t.at));
    let idle = now.saturating_sub(last_activity);
    if idle >= stale_ms && !machine_works(&agent, now) {
        tracing::warn!(
            agent = %id,
            state = %agent.state,
            doing = %agent.doing,
            idle_secs = idle / 1000,
            "the agent's stored state is working but it has had no stored turn or activity for a long time"
        );
        let stamp = format!("{}:{}", agent.session, last_activity);
        note_agent_condition(
            ctx,
            &agent,
            "stale_working",
            &stamp,
            Level::Warn,
            format!("{id} is stored as working without activity for {} minutes", idle / 60_000),
            format!("state {}; doing {}; task {task_id}", agent.state, agent_doing(&agent)),
        )
        .await;
    } else {
        clear_agent_condition(ctx, id, "stale_working").await;
    }
    let failed: HashSet<String> = ctx.store.failed_execs(id, agent.session).await?.into_iter().collect();
    let task = ctx.store.task(&task_id).await?;
    let lease =
        task.as_ref().map(|t| Lease::of_task(t, ctx.settings.lease_policy).enforced_globs()).unwrap_or_default();
    let ev = evidence(id, agent.session, &recent, &failed);
    let (after, floor) = mark.filter(|m| m.session == agent.session).map_or((0, recent.started_at), |m| (m.seq, m.at));
    let Some(flag) = check_rules(&ev, &lease, after, floor, now) else { return Ok(Checked::Quiet) };
    let last = recent.turns.last().map_or(after, |t| t.seq);
    let title = task.map(|t| format!("{task_id}: {}", t.title)).unwrap_or(task_id);
    let digest = digest(&agent, &title, &flag, &ev, now);
    let mark = Mark { session: agent.session, seq: last, at: now };
    Ok(Checked::Flagged(Box::new((agent, flag, mark, digest))))
}

/// Whether the agent that has this running task moves it on, by the stall rule's measure: the
/// overseer does not take such a task off its agent.
///
/// # Errors
/// A read failed.
pub(in crate::run) async fn owner_makes_progress(ctx: &RunCtx, task: &TaskRow) -> Result<bool, StoreError> {
    let Some(owner) = task.owner.as_deref().filter(|_| task.state == TaskState::Running) else { return Ok(false) };
    let Some(agent) = ctx.store.agent(owner).await? else { return Ok(false) };
    let working = matches!(agent.state, AgentState::Queued | AgentState::Thinking | AgentState::Tool);
    if !working || agent.task_id.as_deref() != Some(task.id.as_str()) {
        return Ok(false);
    }
    let now = now_ms();
    let Some(recent) = ctx.store.recent_turns(owner, agent.session, TURNS_READ).await? else {
        // The session is only starting: it has no turn to judge yet.
        let stall = i64::try_from(STALL.as_millis()).unwrap_or(i64::MAX);
        return Ok(now.saturating_sub(agent.updated_at) < stall);
    };
    let failed: HashSet<String> = ctx.store.failed_execs(owner, agent.session).await?.into_iter().collect();
    Ok(rules::makes_progress(&evidence(owner, agent.session, &recent, &failed), now))
}

/// The stored turns of a session, as the rules read them.
fn evidence(agent: &str, session: u32, recent: &RecentTurns, failed_execs: &HashSet<String>) -> Evidence {
    let messages: Vec<(u64, i64, ChatMessage)> =
        recent.turns.iter().filter_map(|t| serde_json::from_str(&t.message).ok().map(|m| (t.seq, t.at, m))).collect();
    Evidence::from_messages(agent, session, recent.started_at, &messages, failed_execs)
}

/// A short human duration such as `45s` or `3m20s`.
fn how_long(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    if secs < 60 { format!("{secs}s") } else { format!("{}m{:02}s", secs / 60, secs % 60) }
}

/// What each watchdog reads: the task, the flag, the status line, the stored state and the
/// latest calls.
fn digest(agent: &AgentRow, task: &str, flag: &Flag, ev: &Evidence, now: i64) -> String {
    let mut d = format!(
        "# Agent {} on {task}\n\n## Flagged by the rules\n\n{}: {}\n\n## Status\n\n",
        agent.id,
        flag.rule.label(),
        flag.detail
    );
    match agent.data.get("status").filter(|v| !v.is_null()) {
        Some(Value::String(s)) => d.push_str(s),
        Some(other) => d.push_str(&other.to_string()),
        None => d.push_str(if agent.doing.is_empty() { "No status yet." } else { &agent.doing }),
    }
    let _ = write!(d, "\n\n## Stored state\n\n{}", agent.state);
    if let Some(t) = &agent.task_id {
        let _ = write!(d, " on {t}");
    }
    let _ = write!(
        d,
        "; doing {}; last stored activity {} ago",
        if agent.doing.is_empty() { "nothing recorded".to_owned() } else { agent.doing.clone() },
        how_long(now.saturating_sub(agent.updated_at))
    );
    d.push_str("\n\n## Recent calls, oldest first\n\n");
    let skip = ev.calls.len().saturating_sub(DIGEST_CALLS);
    for c in ev.calls.iter().skip(skip) {
        let outcome = if c.failed { "failed" } else { "ok" };
        let first: String = c.result.lines().next().unwrap_or_default().chars().take(160).collect();
        let _ = writeln!(d, "- #{} {} -> {outcome}: {first}", c.seq, describe(&c.name, &c.args));
    }
    d
}

/// One watchdog's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Vote {
    pause: bool,
    reason: String,
}

/// What the watchdogs decided.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Decision {
    Pause(String),
    Continue(String),
    /// No watchdog could vote (over budget, none configured, none answered): the rule decides.
    RulesAlone(String),
}

/// Whether the votes not cast yet can no longer change the decision.
fn is_settled(votes: &[(&str, Option<Vote>)]) -> bool {
    let says = |pause: bool| votes.iter().filter(|(_, v)| v.as_ref().is_some_and(|v| v.pause == pause)).count();
    says(true) >= VOTES_TO_PAUSE || says(false) > LENSES.len() - VOTES_TO_PAUSE
}

fn tally(votes: &[(&str, Option<Vote>)]) -> Decision {
    let cast: Vec<(&str, &Vote)> = votes.iter().filter_map(|(lens, v)| v.as_ref().map(|v| (*lens, v))).collect();
    let says = |pause: bool| {
        cast.iter().filter(|(_, v)| v.pause == pause).map(|(l, v)| format!("{l}: {}", v.reason)).collect::<Vec<_>>()
    };
    if cast.is_empty() {
        return Decision::RulesAlone("no watchdog answered".into());
    }
    let pause = says(true);
    if pause.len() >= VOTES_TO_PAUSE {
        Decision::Pause(pause.join("; "))
    } else {
        Decision::Continue(says(false).join("; "))
    }
}

/// The votes take minutes. An agent that handed in its work meanwhile, or is on another task by now, is
/// not paused for what it did before.
async fn still_counts(ctx: &RunCtx, asked: &AgentRow, decision: Decision) -> Decision {
    if matches!(decision, Decision::Continue(_)) {
        return decision;
    }
    match ctx.store.agent(&asked.id).await {
        Ok(Some(now)) if machine_works(&now, now_ms()) => {
            Decision::Continue("it handed in its work while it was asked about".into())
        }
        Ok(Some(now)) if now.session != asked.session => Decision::Continue("it is in another session by now".into()),
        _ => decision,
    }
}

/// Asks the watchdogs about a flagged agent and acts on the answer.
async fn judge(ctx: &RunCtx, control: &dyn AgentControl, agent: &AgentRow, flag: &Flag, digest: &str) {
    let (decision, failed, routes_available) = match ctx.models.routes(ModelRole::Watchdog) {
        Ok(routes) => {
            let mut lenses = LENSES.iter();
            let mut named: Vec<(&str, Option<Vote>)> = Vec::with_capacity(LENSES.len());
            // As many as it takes first; the others only while they can still change the decision.
            for more in [VOTES_TO_PAUSE, LENSES.len()] {
                if is_settled(&named) {
                    break;
                }
                let votes = lenses
                    .by_ref()
                    .take(more)
                    .map(|(lens, text)| async { (*lens, one_vote(ctx, &routes, &agent.id, lens, text, digest).await) });
                named.extend(futures::future::join_all(votes).await);
            }
            let failed = named.iter().filter(|(_, v)| v.is_none()).count();
            (tally(&named), failed, true)
        }
        Err(e) => (Decision::RulesAlone(e.to_string()), LENSES.len(), false),
    };
    // A blind watchdog is a health condition of its own: the rules in code decide instead.
    if routes_available {
        if failed == LENSES.len() {
            let stamp = format!("{}:{}", agent.session, failed);
            note_agent_condition(
                ctx,
                agent,
                "watchdog_blind",
                &stamp,
                Level::Warn,
                format!("All watchdog votes failed for {}", agent.id),
                format!("{failed} of {} watchdog lenses could not vote; the rules alone decided", LENSES.len()),
            )
            .await;
        } else {
            clear_agent_condition(ctx, &agent.id, "watchdog_blind").await;
        }
    }
    let failed_note = if failed > 0 {
        format!("; {failed} of {} watchdog lens(es) did not vote", LENSES.len())
    } else {
        String::new()
    };
    let decision = still_counts(ctx, agent, decision).await;
    let rule = format!("{}: {}", flag.rule.label(), flag.detail);
    let (level, title, detail) = match &decision {
        Decision::Pause(why) => {
            (Level::Warn, format!("{} paused by the watchdogs", agent.id), format!("{rule}. {why}{failed_note}"))
        }
        Decision::RulesAlone(why) => {
            (Level::Warn, format!("{} paused by the rules", agent.id), format!("{rule} ({why}){failed_note}"))
        }
        Decision::Continue(why) => {
            (Level::Info, format!("The watchdogs let {} continue", agent.id), format!("{rule}. {why}{failed_note}"))
        }
    };
    if !matches!(decision, Decision::Continue(_)) {
        control.pause(&agent.id, &rule).await;
        ctx.emit(RunEvent::Escalation { agent: agent.id.clone(), reason: detail.clone() });
    }
    let event = NewEvent { level, kind: "watch", subject: agent.id.clone(), title, detail, link: "agents" };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording a watchdog decision failed");
    }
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

/// A vote's answer while it streams: dropped then, it books `most` (unless cleared).
struct Unbooked<'a> {
    ctx: &'a RunCtx,
    route: &'a ModelRoute,
    most: Option<Usage>,
}

impl Drop for Unbooked<'_> {
    fn drop(&mut self) {
        if let Some(most) = self.most.take() {
            self.ctx.models.usage(UsageRole::Watchdog, self.route.provider.id(), &self.route.model, &most);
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

/// One watchdog's single turn. `None` when it could not vote. It tries the main route, the
/// role's pool routes and finally its fallback, moving on when a route is retryably down,
/// over its model limit, over its budget, refusing its key/model, answering without acting or
/// cutting the answer off. A cut-off vote is first retried on the same route with twice the
/// output budget when the route allows it.
async fn one_vote(ctx: &RunCtx, routes: &Routes, agent: &str, lens: &str, text: &str, digest: &str) -> Option<Vote> {
    let cancel = ctx.shutdown.child_token();
    if !wait_while_paused_cancel(ctx, &cancel).await {
        return None;
    }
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
    let routes_len = candidates.len();
    'candidates: for (pos, route) in candidates.iter().enumerate() {
        if !wait_while_paused_cancel(ctx, &cancel).await {
            return None;
        }
        let ticket = Ticket {
            agent: format!("watchdog-{lens}"),
            what: format!("vote on {agent}"),
            priority: Priority::Control,
            unblocks: 0,
        };
        let mut max_tokens = route.max_tokens.clamp(1, VOTE_MAX_TOKENS);
        loop {
            if !wait_while_paused_cancel(ctx, &cancel).await {
                return None;
            }
            if route.breaker.admit(&cancel).await.is_none() {
                continue 'candidates;
            }
            let req = ChatRequest {
                model: route.model.clone(),
                system: format!("{}\n\n# Lens: {lens}\n\n{text}\n", WATCHDOG.trim_end()),
                messages: vec![ChatMessage::user_text(digest)],
                tools: vec![vote_spec()],
                max_tokens: Some(max_tokens),
                temperature: None,
                tool_choice: ToolChoice::Tool { name: "vote".into() },
            };
            let ceiling = Ceiling::of(&req);
            let slots: Arc<dyn SlotSource> =
                Arc::new(WatchSlots { scheduler: Arc::clone(&route.scheduler), ticket: ticket.clone() });
            // Dropped before its stream got here (the watch loop ends at shutdown and drops the votes in
            // flight), an attempt that was out is booked by the provider layer.
            let (outcome, billed) = match at_rank(
                ticket.priority.rank(),
                booked_to(UsageRole::Watchdog, route.provider.stream_with_slot(req, cancel.clone(), Some(slots))),
            )
            .await
            {
                Ok(events) => {
                    // Dropped while the answer streams, the vote books the most it can cost.
                    let mut unbooked = Unbooked { ctx, route, most: Some(ceiling.most()) };
                    let collected = collect(events, |_| {}).await;
                    unbooked.most = None;
                    let billed = collected.billed(ceiling);
                    (classify(collected), billed)
                }
                // Not started: the provider layer booked whatever it was billed.
                Err(e) => (Err(classify_start(&e)), None),
            };
            if let Some(u) = billed {
                ctx.models.usage(UsageRole::Watchdog, route.provider.id(), &route.model, &u);
            }
            let breaker_outcome = match &outcome {
                Ok(_) => BreakerOutcome::Success,
                Err(bad) if bad.kind.is_provider_fault() => BreakerOutcome::Fault,
                Err(_) => BreakerOutcome::Neutral,
            };
            route.breaker.record_outcome(breaker_outcome);
            let reply = match outcome {
                Ok(r) => r,
                Err(bad) => {
                    if bad.kind == BadKind::Truncated {
                        let next = max_tokens
                            .saturating_mul(2)
                            .min(route.max_tokens.max(max_tokens))
                            .min(VOTE_RETRY_MAX_TOKENS);
                        if next > max_tokens {
                            tracing::info!(
                                %agent,
                                %lens,
                                provider = %route.provider.id(),
                                model = %route.model,
                                from = max_tokens,
                                to = next,
                                "a watchdog vote was cut off; retrying with a larger output budget"
                            );
                            max_tokens = next;
                            continue;
                        }
                    }
                    let failover = matches!(
                        bad.kind,
                        BadKind::Failed
                            | BadKind::ModelLimited
                            | BadKind::Unavailable
                            | BadKind::Empty
                            | BadKind::Dropped
                            | BadKind::Truncated
                            | BadKind::Lazy
                            | BadKind::Refused
                    );
                    tracing::info!(%agent, %lens, provider = %route.provider.id(), model = %route.model, kind = ?bad.kind, "a watchdog route could not vote");
                    if failover && pos + 1 < routes_len {
                        continue 'candidates;
                    }
                    return None;
                }
            };
            let Some(call) = reply.calls.iter().find(|c| c.name == "vote") else {
                tracing::info!(%agent, %lens, provider = %route.provider.id(), model = %route.model, "a watchdog vote answered without a vote call");
                if pos + 1 < routes_len {
                    continue 'candidates;
                }
                return None;
            };
            let Some(vote) = parse_vote(&call.arguments) else {
                tracing::info!(%agent, %lens, provider = %route.provider.id(), model = %route.model, "a watchdog vote answer could not be read");
                if pos + 1 < routes_len {
                    continue 'candidates;
                }
                return None;
            };
            return Some(vote);
        }
    }
    None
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

#[cfg(test)]
fn routes_for(route: &ModelRoute) -> Routes {
    Routes { main: route.clone(), fallback: None, rescue: None, pool: Vec::new() }
}

#[cfg(test)]
mod tests {
    use super::rules::tests::Session;
    use super::*;
    use crate::run::plan::testkit::{Kit, call_answer};
    use crate::run::{Models, Spend, Unavailable};
    use andaime_agent::{Breaker, BreakerConfig, Scheduler};
    use andaime_core::{FinishReason, StreamEvent};
    use andaime_provider::{Arrived, EventStream, Provider, ProviderError};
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

    fn vote(decision: &str) -> crate::run::plan::testkit::Answer {
        call_answer(&[("v", "vote", json!({"decision": decision, "reason": format!("it should {decision}")}))])
    }

    fn flagged() -> (AgentRow, Flag) {
        let agent = AgentRow {
            id: "builder-01".into(),
            run_id: 1,
            cluster: "core".into(),
            role: "builder".into(),
            state: AgentState::Thinking,
            updated_at: 0,
            worker_id: None,
            task_id: Some("T-001".into()),
            doing: "pytest".into(),
            turns: 9,
            session: 1,
            paused_reason: String::new(),
            data: json!({}),
            origin: andaime_store::AgentOrigin::Configured,
        };
        (agent, Flag { rule: Rule::RepeatedError, detail: "`read` failed 3 times".into() })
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
        let used: Vec<(UsageRole, Usage)> =
            kit.models.used.lock().unwrap().iter().map(|(r, _, _, u)| (*r, *u)).collect();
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
            let queue = Arc::new(Self {
                answers: std::sync::Mutex::new(answers.into()),
                sent: std::sync::Mutex::new(Vec::new()),
            });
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

        fn usage(&self, _: UsageRole, _: &str, _: &str, _: &Usage) {}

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
        let vote = tokio::spawn(async move {
            one_vote(&ctx, &routes_for(&route), "builder-01", "progress", "text", "digest").await
        });
        fixed.out.notified().await;
        tokio::task::yield_now().await;
        assert!(kit.models.used.lock().unwrap().is_empty(), "still streaming");
        vote.abort();
        assert!(vote.await.unwrap_err().is_cancelled());
        let used: Vec<(UsageRole, Usage)> =
            kit.models.used.lock().unwrap().iter().map(|(r, _, _, u)| (*r, *u)).collect();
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
    async fn an_agent_back_from_a_pause_starts_its_stall_clock_again() {
        let kit = Kit::new().await;
        let task = kit.add_task("Parse the config").await;
        kit.add_agent("builder-01").await;
        let store = &kit.ctx.store;
        store.set_agent_work("builder-01", Some(&task), None).await.unwrap();
        let session = store.start_agent_session("builder-01", "task", Some(&task), "packet").await.unwrap();
        let s =
            Session::default().call(1, "read", json!({"path": "a"}), "x").call(2, "read", json!({"path": "b"}), "y");
        for (seq, _, m) in &s.messages {
            store.put_message("builder-01", session, *seq, &serde_json::to_string(m).unwrap(), None).await.unwrap();
        }
        store.set_agent_hold("builder-01", AgentState::Paused, "a rule").await.unwrap();
        assert!(matches!(check_agent(&kit.ctx, "builder-01", None, false).await.unwrap(), Checked::Away));

        store.set_agent_hold("builder-01", AgentState::Thinking, "").await.unwrap();
        let before = now_ms();
        let got = check_agent(&kit.ctx, "builder-01", None, true).await.unwrap();
        let Checked::Back(mark) = got else {
            panic!("an agent back from a pause gets a new mark, got {got:?}");
        };
        let last = s.messages.last().map(|(seq, _, _)| *seq).unwrap();
        assert_eq!((mark.session, mark.seq), (session, last));
        assert!(mark.at >= before, "the stall is counted from its return");
        // Working all along: the rules run.
        assert!(matches!(check_agent(&kit.ctx, "builder-01", Some(mark), false).await.unwrap(), Checked::Quiet));
    }

    #[tokio::test]
    async fn a_running_task_makes_progress_only_while_its_agent_works_on_it() {
        let kit = Kit::new().await;
        let id = kit.add_task("Parse the config").await;
        kit.add_agent("builder-01").await;
        let store = &kit.ctx.store;
        let progress = async || {
            let task = store.task(&id).await.unwrap().unwrap();
            owner_makes_progress(&kit.ctx, &task).await.unwrap()
        };
        assert!(!progress().await, "a ready task has no agent");
        assert!(store.claim_task(&id, "builder-01", andaime_store::TaskData::default()).await.unwrap());
        store.set_agent_work("builder-01", Some(&id), None).await.unwrap();
        store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
        assert!(progress().await, "its session is starting");
        store.start_agent_session("builder-01", "task", Some(&id), "packet").await.unwrap();
        assert!(progress().await);
        store.set_agent_hold("builder-01", AgentState::Paused, "a rule").await.unwrap();
        assert!(!progress().await, "a paused agent moves nothing on");
    }

    #[tokio::test]
    async fn the_watch_flags_an_agent_from_its_stored_turns() {
        let kit = Kit::new().await;
        let task = kit.add_task("Parse the config").await;
        kit.add_agent("builder-01").await;
        let store = &kit.ctx.store;
        store.set_agent_work("builder-01", Some(&task), None).await.unwrap();
        store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
        let session = store.start_agent_session("builder-01", "task", Some(&task), "packet").await.unwrap();
        let s = Session::default()
            .call(1, "read", json!({"path": "a"}), "Error: a is outside your workspace")
            .call(2, "read", json!({"path": "a"}), "Error: a is outside your workspace")
            .call(3, "read", json!({"path": "a"}), "Error: a is outside your workspace");
        for (seq, _, m) in &s.messages {
            store.put_message("builder-01", session, *seq, &serde_json::to_string(m).unwrap(), None).await.unwrap();
        }
        for d in ["pause", "pause", "pause"] {
            kit.script.push(vote(d));
        }
        let mut events = kit.ctx.events.subscribe();
        let control: Arc<dyn AgentControl> = kit.control.clone();
        let watch = tokio::spawn(run_watch(kit.ctx.clone(), control));
        kit.ctx.emit(RunEvent::Agent { id: "builder-01".into() });
        loop {
            if let RunEvent::Escalation { agent, reason } = events.recv().await.unwrap() {
                assert_eq!(agent, "builder-01");
                assert!(reason.contains("three times in a row"), "{reason}");
                break;
            }
        }
        assert_eq!(kit.script.requests(), 2, "two agree: the third is not asked");
        let digest = crate::run::plan::testkit::text(&kit.script.seen()[0].messages[0]);
        assert!(digest.contains("# Agent builder-01 on T-001: Parse the config"), "{digest}");
        assert!(
            digest.contains("## Stored state\n\nthinking on T-001; doing nothing recorded; last stored activity"),
            "{digest}"
        );
        kit.ctx.shutdown.cancel();
        watch.await.unwrap();
    }

    #[test]
    fn automatic_retries_lift_transient_pauses_only_and_back_off() {
        assert!(auto_retry_eligible(&format!("{}: 61 turns without a file change", Rule::Stalled.label())));
        assert!(auto_retry_eligible(&format!("{}: same shell error", Rule::RepeatedError.label())));
        assert!(auto_retry_eligible("2 bad attempts in a row; the last: context overflow"));
        assert!(auto_retry_eligible("could not start on T-001: no worker online"));
        assert!(!auto_retry_eligible("Paused by the owner."));
        assert!(!auto_retry_eligible("Stopped by the owner."));
        assert!(!auto_retry_eligible("The owner paused the cluster."));
        assert!(auto_retry_eligible("overseer: T-3887 changes the same files"), "the overseer's pauses end too");
        assert!(!auto_retry_eligible("Restarting from its checkpoint."));
        assert!(auto_retry_eligible("used 200 turns without finishing"), "an older version paused for it");
        assert!(!auto_retry_eligible("  "));

        let mut retry = AutoRetry::default();
        assert_eq!(retry.wait("builder-03", "the same tool error"), AUTO_RETRY_FIRST);
        assert_eq!(retry.wait("builder-03", "overseer: wait for T-3887"), PAUSE);
        for (attempts, expected) in [(1, 20 * 60), (2, 40 * 60), (3, 60 * 60), (9, 60 * 60)] {
            retry.attempts.insert("builder-03".into(), attempts);
            assert_eq!(
                retry.wait("builder-03", "the same tool error"),
                Duration::from_secs(expected),
                "after {attempts} retries"
            );
        }
    }

    fn health_issue(id: &str, severity: IssueSeverity) -> HealthIssue {
        HealthIssue {
            id: id.into(),
            severity,
            subsystem: "gate",
            cause: "no active attempt".into(),
            title: "The merge gate is stalled".into(),
            detail: "2 queued, 0 of 2 attempts active, oldest wait 6m".into(),
            since_ms: None,
            evidence: vec!["queued=2".into()],
            links: Vec::new(),
            remediation: Some(crate::overview::Remediation::automatic("test_release", "retry claims")),
        }
    }

    #[tokio::test]
    async fn health_episodes_are_recorded_once_escalated_and_cleared() {
        let kit = Kit::new().await;
        let mut rx = kit.ctx.events.subscribe();
        let mut active = BTreeMap::new();
        let warn = RunHealth {
            overall: crate::overview::HealthOverall::Warn,
            issues: vec![health_issue("gate_starved", IssueSeverity::Warn)],
            ..RunHealth::default()
        };
        let (entered, cleared) = record_health_episodes(&kit.ctx, &mut active, &warn).await;
        assert_eq!((entered.as_slice(), cleared.as_slice()), (["gate_starved".to_owned()].as_slice(), [].as_slice()));
        let events = kit.ctx.store.recent_events(10).await.unwrap();
        assert_eq!(
            events.iter().filter(|e| e.kind == HEALTH_EVENT_KIND && e.subject == "gate_starved").count(),
            1,
            "one enter event: {events:?}"
        );
        assert!(
            matches!(rx.try_recv(), Ok(RunEvent::Escalation { agent, reason }) if agent == HEALTH_AGENT && reason.contains("stalled")),
            "a warning health issue escalates once"
        );

        // The same assessment again is not a new episode.
        let (again, _) = record_health_episodes(&kit.ctx, &mut active, &warn).await;
        assert!(again.is_empty());
        assert!(rx.try_recv().is_err(), "no repeat escalation");
        assert_eq!(
            kit.ctx.store.recent_events(10).await.unwrap().iter().filter(|e| e.kind == HEALTH_EVENT_KIND).count(),
            1
        );

        // Constrained capacity issues do not trigger an escalation, only a note.
        let mut constrained = warn.clone();
        constrained.overall = crate::overview::HealthOverall::Constrained;
        constrained.issues = vec![
            health_issue("gate_starved", IssueSeverity::Warn),
            health_issue("provider_congested", IssueSeverity::Constrained),
        ];
        let (entered, _) = record_health_episodes(&kit.ctx, &mut active, &constrained).await;
        assert_eq!(entered, ["provider_congested".to_owned()]);
        assert!(rx.try_recv().is_err(), "provider congestion is not an escalation");
        let events = kit.ctx.store.recent_events(10).await.unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.kind == HEALTH_EVENT_KIND && e.subject == "provider_congested" && e.level == Level::Note)
        );

        // Everything clears: clear events resolve the enter events in the desk's rules.
        let ok = RunHealth::default();
        let (_, cleared) = record_health_episodes(&kit.ctx, &mut active, &ok).await;
        assert_eq!(cleared.len(), 2);
        assert!(active.is_empty());
        let events = kit.ctx.store.recent_events(20).await.unwrap();
        let clears: Vec<_> = events
            .iter()
            .filter(|e| e.kind == HEALTH_EVENT_KIND && e.title.starts_with(HEALTH_CLEARED_PREFIX))
            .collect();
        assert_eq!(clears.len(), 2, "{events:?}");
        let triage = crate::run::desk::rules::triage(events, &crate::run::desk::rules::Facts::default());
        assert!(
            triage.machine.iter().all(|i| i.event.kind != HEALTH_EVENT_KIND),
            "cleared health events leave the machine's open items: {:?}",
            triage.machine
        );

        // A later episode is announced again.
        let (reentered, _) = record_health_episodes(&kit.ctx, &mut active, &warn).await;
        assert_eq!(reentered, ["gate_starved".to_owned()]);
        let events = kit.ctx.store.recent_events(20).await.unwrap();
        let triage = crate::run::desk::rules::triage(events, &crate::run::desk::rules::Facts::default());
        assert!(
            triage.machine.iter().any(|i| i.event.kind == HEALTH_EVENT_KIND && i.event.subject == "gate_starved"),
            "a new enter after a clear stays open: {:?}",
            triage.machine
        );
    }

    /// Builders that waited for the gate to drain were escalated as a fault, and the overseer
    /// planned more work for them.
    #[tokio::test]
    async fn idle_agents_are_escalated_only_while_the_gate_has_room() {
        let kit = Kit::new().await;
        let mut rx = kit.ctx.events.subscribe();
        let limit = FlowLimits::for_settings(&kit.ctx.settings).queue_limit();
        for (queued, escalated) in [(limit, false), (limit - 1, true)] {
            for id in ["idle_behind_gate", "idle_runnable"] {
                let health = RunHealth {
                    issues: vec![health_issue(id, IssueSeverity::Warn)],
                    gate: crate::overview::GateStats { queued, ..crate::overview::GateStats::default() },
                    ..RunHealth::default()
                };
                let (entered, _) = record_health_episodes(&kit.ctx, &mut BTreeMap::new(), &health).await;
                assert_eq!(entered, [id.to_owned()], "the panel shows it either way");
                assert_eq!(
                    matches!(rx.try_recv(), Ok(RunEvent::Escalation { .. })),
                    escalated,
                    "{id}, {queued} queued"
                );
            }
        }
    }

    #[test]
    fn stale_activity_and_idle_task_holding_are_detected() {
        let (mut agent, _) = flagged();
        agent.updated_at = 1_000;
        assert_eq!(last_activity_at(&agent, Some(500)), 1_000, "the row's updated_at wins when newer");
        assert_eq!(last_activity_at(&agent, Some(5_000)), 5_000);
        assert_eq!(last_activity_at(&agent, None), 1_000);

        agent.state = AgentState::Idle;
        let now = 1_000 + 10 * 60_000;
        assert!(idle_with_task_stamp(&agent, now).is_some(), "idle 10m while holding T-001");
        assert!(idle_with_task_stamp(&agent, 1_000 + 4 * 60_000).is_none(), "under the 5 minute threshold");
        agent.state = AgentState::Thinking;
        assert!(idle_with_task_stamp(&agent, now).is_none(), "a working agent is not idle-with-task");
        agent.state = AgentState::Idle;
        agent.task_id = None;
        assert!(idle_with_task_stamp(&agent, now).is_none(), "no task held");
    }

    #[test]
    fn a_call_the_machine_works_on_is_not_the_agents_silence() {
        let (mut agent, _) = flagged();
        agent.updated_at = 0;
        let works = |agent: &AgentRow, minutes: i64| machine_works(agent, minutes * 60_000);
        for (doing, is) in [
            ("finish", true),
            ("finish: the auditor reads it", true),
            ("try_test", true),
            ("shell: finish the build", false),
            ("finished.md", false),
            ("", false),
        ] {
            (agent.state, agent.doing) = (AgentState::Tool, doing.into());
            assert_eq!(works(&agent, 40), is, "{doing}");
            assert!(!works(&agent, 60), "{doing}: after an hour without a word it is stuck");
            agent.state = AgentState::Thinking;
            assert!(!works(&agent, 1), "{doing}");
        }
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

    #[tokio::test]
    async fn a_worker_working_with_no_task_is_flagged_as_a_ghost_session() {
        let kit = Kit::new().await;
        kit.add_agent("builder-03").await;
        let store = &kit.ctx.store;
        store.set_agent_activity("builder-03", AgentState::Thinking, "old-model").await.unwrap();
        assert!(matches!(check_agent(&kit.ctx, "builder-03", None, false).await.unwrap(), Checked::Away));
        let events = store.recent_events(5).await.unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.kind == HEALTH_EVENT_KIND && e.subject == "ghost:builder-03" && e.level == Level::Warn),
            "{events:?}"
        );
        // A control agent of `center` works without a task by design: never a ghost.
        store
            .upsert_agent(andaime_store::NewAgent {
                id: "master-plan".into(),
                run_id: kit.ctx.run_id,
                cluster: crate::run::control::CONTROL_CLUSTER.into(),
                role: "planner".into(),
            })
            .await
            .unwrap();
        store.set_agent_activity("master-plan", AgentState::Thinking, "plan").await.unwrap();
        assert!(matches!(check_agent(&kit.ctx, "master-plan", None, false).await.unwrap(), Checked::Away));
        let events = store.recent_events(10).await.unwrap();
        assert!(!events.iter().any(|e| e.subject == "ghost:master-plan"), "{events:?}");
    }

    #[tokio::test]
    async fn an_agent_health_condition_is_noted_once_and_cleared() {
        let kit = Kit::new().await;
        kit.add_agent("builder-01").await;
        let agent = kit.ctx.store.agent("builder-01").await.unwrap().unwrap();
        let note = |stamp: &'static str| {
            let ctx = kit.ctx.clone();
            let agent = agent.clone();
            async move {
                note_agent_condition(
                    &ctx,
                    &agent,
                    "stale_working",
                    stamp,
                    Level::Warn,
                    "builder-01 is stale".into(),
                    "detail".into(),
                )
                .await;
            }
        };
        note("1:0").await;
        note("1:0").await;
        let health = |events: &[andaime_store::EventRow]| events.iter().filter(|e| e.kind == HEALTH_EVENT_KIND).count();
        let events = kit.ctx.store.recent_events(20).await.unwrap();
        assert_eq!(health(&events), 1, "the same stamp is recorded once: {events:?}");
        assert_eq!(events[0].subject, "stale_working:builder-01");

        clear_agent_condition(&kit.ctx, "builder-01", "stale_working").await;
        clear_agent_condition(&kit.ctx, "builder-01", "stale_working").await;
        let events = kit.ctx.store.recent_events(20).await.unwrap();
        assert_eq!(health(&events), 2, "one enter, one clear: {events:?}");
        assert!(events.iter().any(|e| e.kind == HEALTH_EVENT_KIND && e.title.starts_with(HEALTH_CLEARED_PREFIX)));
        let triage = crate::run::desk::rules::triage(events, &crate::run::desk::rules::Facts::default());
        assert!(triage.machine.iter().all(|i| i.event.kind != HEALTH_EVENT_KIND));

        note("1:1").await;
        let events = kit.ctx.store.recent_events(20).await.unwrap();
        assert_eq!(health(&events), 3, "a later episode is noted again");
    }
}
