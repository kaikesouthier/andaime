//! The planner pool: reads the repository and turns the project goal into the task graph, at
//! the start of a run and again when the overseer or feeder asks for a re-plan or the overseer
//! splits a task.
//!
//! Planners are [`Session`]s like any agent's, with [`Role::Planner`], the read-only worker tools
//! and two controller tools: [`AddTasks`] and `finish`. The base planner is [`PLANNER`]
//! (`master-plan`); when more than one plan request is in flight the pool brings up
//! `master-plan-2`, `master-plan-3` (at most [`MAX_PLANNERS`] at once), each with its own agent
//! row and session. Every session is stored like every other, so a plan cut short by a restart
//! is resumed, not started over.
//!
//! What the control agents share (the controller host, the control session loop with its
//! owner holds, and the packet helpers) lives in [`super::control`]; their sessions are kept
//! by the supervisor's [`StoreJournal`], like every agent's. What waits for a planner and what
//! runs is in [`queue`], the tool that closes an obsolete task in [`retire`]. Test doubles shared
//! by the control agents' tests live in `super::testkit`.

mod queue;
mod retire;

pub use queue::PlanAsk;
pub(crate) use queue::{Queued, queued_plans};
pub(crate) use retire::RetireTask;

use super::done::{RUN_DONE, is_done};
use super::flow::{FlowLimits, FlowSnapshot, configured_clusters};
use super::journal::{StoreJournal, encode_packet, saved_from_rows};
use super::lease::Occupancy;
use super::lease::blockers_note;
use super::lease_tools::{NarrowLease, ReleaseLease};
use super::prove::steers;
use super::{
    Caller, ControllerTool, LiveSessions, ModelRole, RunCtx, RunEvent, Unavailable, run_paused, wait_while_paused,
};
use andaime_agent::{
    Ended, HostResult, JournalError, PathRules, Priority, Role, Saved, Spec, Ticket, ToolHost, system_prompt,
};
use andaime_core::ToolSpec;
use andaime_store::{
    AdmissionPolicy, AgentState, AmendProblem, BatchOptions, LeaseMode, LeasePolicy, Level, NewAgent, NewEvent,
    NewTask, StoreError, TaskAmend, TaskData, TaskRow, TaskState, check_done_test, leases_overlap, valid_entry,
};
use async_trait::async_trait;
use queue::{EndedPlan, Pool, enqueue, pick_pending, publish, shown};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;
use tokio::sync::mpsc;

pub use super::control::{CONTROL_CLUSTER, control_priority};
pub(crate) use super::control::{
    ControllerHost, MAX_TITLE_CHARS, ended_label, held, quote, run_control_session, task_line,
};
#[cfg(test)]
pub(crate) use super::testkit;

pub use super::names::PLANNER;
/// Most planners that may run at once in the pool.
pub const MAX_PLANNERS: usize = 3;

/// The session kind of a plan.
const PLAN_KIND: &str = "plan";
/// A task's priorities, most urgent first: on the critical path, normal, improvement work.
pub const TASK_PRIORITIES: &[&str] = &["path", "normal", "improve"];
/// Most tasks one `add_tasks` call may add.
const MAX_BATCH: usize = 64;
/// The longest description or contract of a task, in characters.
const MAX_TEXT_CHARS: usize = 8000;
/// The longest done-test command, in characters.
const MAX_COMMAND_CHARS: usize = 2000;
/// Most globs in a task's lease, and most dependencies of one task.
const MAX_LIST: usize = 64;
/// The longest key, dependency or glob, in characters.
const MAX_NAME_CHARS: usize = 256;
/// Most tasks the packet lists.
const MAX_LISTED_TASKS: usize = 200;
/// The packet lists the last merged tasks, this many at least. The list starts at a multiple of
/// the number and grows at its end, so that its start stays the same from plan to plan and the
/// provider's prompt cache holds.
const MERGED_LISTED: u32 = 60;
/// How many tasks merged before those are searched for the request's cluster and files.
const MERGED_SEARCHED: u32 = 500;
/// Most of them listed.
const MERGED_NEAR: usize = 40;
/// Re-plan requests that may wait at once in the channel.
pub const REPLAN_QUEUE: usize = 8;
/// So much of the owner's brief the plan master gets in its first message; a longer one it reads on in the file.
const BRIEF_CHARS: usize = 24_000;
/// Prefix of a [`PlanRequest`] kept with its session (a plain string is an overseer's re-plan).
const PLAN_REQUEST_PREFIX: &str = "[andaime-plan]";
/// Store meta prefix holding the encoded plan request for one `(agent, session)`.
const PLAN_REQUEST_KEY_PREFIX: &str = "plan_request.";
/// Store meta prefix holding the tasks/ non-improve tasks already added in one session.
const PLAN_ADDED_KEY_PREFIX: &str = "plan_added.";
/// Most rows of the gate read for the packet's flow summary.
const PACKET_GATE_ROWS: u32 = 200;

/// Why a plan could not run.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Unavailable(#[from] Unavailable),
    #[error("the plan session could not be resumed: {0}")]
    Resume(String),
    #[error("the plan session broke off: {0}")]
    BrokeOff(String),
    #[error(transparent)]
    Journal(#[from] JournalError),
}

/// What a plan request asks for; the tool enforces the kind's budget and `replaces` rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanKind {
    /// The first plan of an empty run.
    Initial,
    /// A re-plan the overseer asked for.
    OverseerReplan,
    /// Split one task into pieces: only `replaces == target` is allowed.
    Split { target: String },
    /// Repair/reissue one or more paused, stuck or sent-back tasks: `add_tasks` may replace
    /// targets from this list (and `amend_task` may amend them in place).
    Reissue { targets: Vec<String> },
    /// Unblock a cluster's lease-blocked work: `add_tasks` is refused.
    Unblock { cluster: String },
    /// Fill genuinely empty idle capacity with a bounded, mostly-`improve` batch.
    Fill { cluster: String },
}

impl PlanKind {
    /// Scheduling rank: Unblock and Fill come after everything else.
    #[must_use]
    pub fn rank(&self) -> u8 {
        match self {
            Self::Initial | Self::Split { .. } | Self::Reissue { .. } | Self::OverseerReplan => 0,
            Self::Unblock { .. } => 1,
            Self::Fill { .. } => 2,
        }
    }

    #[must_use]
    pub fn is_fill(&self) -> bool {
        matches!(self, Self::Fill { .. })
    }

    #[must_use]
    pub fn is_unblock(&self) -> bool {
        matches!(self, Self::Unblock { .. })
    }

    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Initial => "Initial",
            Self::OverseerReplan => "OverseerReplan",
            Self::Split { .. } => "Split",
            Self::Reissue { .. } => "Reissue",
            Self::Unblock { .. } => "Unblock",
            Self::Fill { .. } => "Fill",
        }
    }
}

/// A structured, budgeted request to the planner pool, sent to it as a [`PlanAsk`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRequest {
    pub kind: PlanKind,
    pub reason: String,
    pub cluster: Option<String>,
    /// Maximum tasks this session may add in total; 0 means no limit. Fill sets it.
    pub max_tasks: usize,
    /// Maximum `path`/`normal` tasks this Fill session may add; `usize::MAX` means no limit.
    pub max_non_improve: usize,
    /// Default priority for tasks that omit it (`improve` for Fill).
    pub default_priority: Option<String>,
    /// Expiry for queued Fill/Unblock requests, in milliseconds since the epoch.
    pub expires_at: Option<i64>,
    /// Requested planner turn ceiling (clamped by the run's `max_turns`).
    pub max_turns: Option<u32>,
    pub created_at: i64,
}

impl PlanRequest {
    /// An unrestricted request, as the overseer makes it.
    #[must_use]
    pub fn overseer(reason: impl Into<String>) -> Self {
        Self {
            kind: PlanKind::OverseerReplan,
            reason: reason.into(),
            cluster: None,
            max_tasks: 0,
            max_non_improve: usize::MAX,
            default_priority: None,
            expires_at: None,
            max_turns: None,
            created_at: 0,
        }
    }

    /// The first plan of an empty run.
    #[must_use]
    pub fn initial(reason: impl Into<String>) -> Self {
        Self { kind: PlanKind::Initial, ..Self::overseer(reason) }
    }

    /// A split request for one task.
    #[must_use]
    pub fn split(target: &str, reason: impl Into<String>) -> Self {
        Self { kind: PlanKind::Split { target: target.to_owned() }, ..Self::overseer(reason) }
    }

    /// A reissue/repair request for one or more paused/stuck/sent-back tasks.
    #[must_use]
    pub fn reissue<S: AsRef<str>>(targets: &[S], reason: impl Into<String>) -> Self {
        Self {
            kind: PlanKind::Reissue {
                targets: targets.iter().map(|t| t.as_ref().trim().to_owned()).filter(|t| !t.is_empty()).collect(),
            },
            ..Self::overseer(reason)
        }
    }

    /// A bounded Fill request from the feeder: mostly `improve`, no `replaces`, expires if queued.
    #[must_use]
    pub fn fill(
        cluster: &str,
        reason: impl Into<String>,
        max_tasks: usize,
        max_non_improve: usize,
        limits: &FlowLimits,
        now: i64,
    ) -> Self {
        Self {
            kind: PlanKind::Fill { cluster: cluster.to_owned() },
            reason: reason.into(),
            cluster: Some(cluster.to_owned()),
            max_tasks,
            max_non_improve,
            default_priority: Some("improve".to_owned()),
            expires_at: Some(now.saturating_add(limits.plan_fill_expires_ms)),
            max_turns: Some(limits.plan_max_turns),
            created_at: now,
        }
    }

    /// An Unblock request from the feeder: no task additions allowed.
    #[must_use]
    pub fn unblock(cluster: &str, reason: impl Into<String>, limits: &FlowLimits, now: i64) -> Self {
        Self {
            kind: PlanKind::Unblock { cluster: cluster.to_owned() },
            reason: reason.into(),
            cluster: Some(cluster.to_owned()),
            max_tasks: 0,
            max_non_improve: usize::MAX,
            default_priority: None,
            expires_at: Some(now.saturating_add(limits.plan_fill_expires_ms)),
            max_turns: Some(limits.plan_max_turns),
            created_at: now,
        }
    }

    /// Encodes the request for the row kept with its session.
    #[must_use]
    pub fn encode(&self) -> String {
        match serde_json::to_string(self) {
            Ok(body) => format!("{PLAN_REQUEST_PREFIX}{body}"),
            Err(_) => self.reason.clone(),
        }
    }

    /// Parses an encoded request; a plain string is an overseer re-plan.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        if let Some(body) = raw.strip_prefix(PLAN_REQUEST_PREFIX)
            && let Ok(req) = serde_json::from_str::<Self>(body)
        {
            return req;
        }
        Self::overseer(raw)
    }

    #[must_use]
    pub fn is_fill(&self) -> bool {
        self.kind.is_fill()
    }

    #[must_use]
    pub fn is_unblock(&self) -> bool {
        self.kind.is_unblock()
    }

    #[must_use]
    pub fn cluster_name(&self) -> Option<&str> {
        match &self.kind {
            PlanKind::Fill { cluster } | PlanKind::Unblock { cluster } => Some(cluster),
            _ => self.cluster.as_deref(),
        }
    }

    #[must_use]
    pub fn replace_target(&self) -> Option<&str> {
        match &self.kind {
            PlanKind::Split { target } => Some(target),
            _ => None,
        }
    }

    /// Every task a Split/Reissue request asks the planner to repair/replace; empty for other
    /// request kinds.
    #[must_use]
    pub fn replace_targets(&self) -> Vec<String> {
        match &self.kind {
            PlanKind::Split { target } => vec![target.clone()],
            PlanKind::Reissue { targets } => targets.clone(),
            _ => Vec::new(),
        }
    }

    /// Whether the request is a repair request (Split or Reissue) with target tasks.
    #[must_use]
    pub fn is_repair(&self) -> bool {
        matches!(self.kind, PlanKind::Split { .. } | PlanKind::Reissue { .. })
    }

    /// Whether this request may still be planned at `now`.
    #[must_use]
    pub fn is_expired(&self, now: i64) -> bool {
        (self.is_fill() || self.is_unblock()) && self.expires_at.is_some_and(|at| at < now)
    }

    /// The reason shown at the top of the packet, including the enforced budget.
    #[must_use]
    pub fn display_reason(&self) -> String {
        let reason = self.reason.trim();
        match &self.kind {
            PlanKind::Fill { cluster } => format!(
                "{reason}\n\nStructured plan request: Fill for cluster `{cluster}`. Your request budget: add at \
                 most {} task(s) in this session and at most {} of them with priority `path` or `normal` (the rest \
                 default to `improve`). Do not use `replaces`.",
                self.max_tasks, self.max_non_improve
            ),
            PlanKind::Unblock { cluster } => format!(
                "{reason}\n\nStructured plan request: Unblock for cluster `{cluster}`. Do not call `add_tasks`: use \
                 `narrow_lease`, `release_lease` or `finish`.",
            ),
            PlanKind::Split { target } => format!(
                "{reason}\n\nStructured plan request: Split `{target}`. `add_tasks` may only be called with \
                 `replaces` = \"{target}\" (all pieces in one call); `amend_task` may also amend `{target}` in place.",
            ),
            PlanKind::Reissue { targets } => format!(
                "{reason}\n\nStructured plan request: Reissue/repair {}. Use `amend_task` to repair a task's packet in \
                 place (done_test/files/deps/description) or `add_tasks` with `replaces` naming only tasks from that \
                 list; do not replace any other task. Do not pause the task first: it is replaced only when the batch \
                 is accepted.{}",
                targets.join(", "),
                if targets.len() > 1 {
                    " Repair each on its own: one `add_tasks` call for each task replaced."
                } else {
                    ""
                }
            ),
            PlanKind::OverseerReplan if self.max_tasks > 0 => {
                format!("{reason}\n\nAdd at most {} task(s) for it in this session.", self.max_tasks)
            }
            PlanKind::Initial | PlanKind::OverseerReplan => reason.to_owned(),
        }
    }
}

/// The planner's turn priority: audits/overseer keep Control while healthy; Fill/Unblock
/// planners yield to them at Improve (which ages up in the scheduler), and capped masters fall
/// behind the workers as before.
#[must_use]
pub(crate) fn planner_priority(models: &dyn super::Models, kind: &PlanKind) -> Priority {
    if models.masters_moved() || kind.is_fill() || kind.is_unblock() {
        Priority::Improve
    } else {
        control_priority(models)
    }
}

fn request_key(agent: &str, session: u32) -> String {
    format!("{PLAN_REQUEST_KEY_PREFIX}{agent}.{session}")
}

fn added_key(agent: &str, session: u32) -> String {
    format!("{PLAN_ADDED_KEY_PREFIX}{agent}.{session}")
}

/// Tasks and non-improve tasks already added in one plan session (for Fill quotas).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct PlanAdded {
    tasks: usize,
    non_improve: usize,
}

async fn stored_request(ctx: &RunCtx, agent: &str, session: u32) -> Option<PlanRequest> {
    match ctx.store.meta(&request_key(agent, session)).await {
        Ok(Some(raw)) => Some(PlanRequest::parse(&raw)),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(%agent, session, error = %e, "could not read the plan request of a session");
            None
        }
    }
}

/// The read-only worker tools (read, grep, glob, list) a master reads the repository with.
#[derive(Clone)]
pub struct ReadTools {
    pub specs: Vec<ToolSpec>,
    /// Runs those tools for the master, on a worker that has the repository checked out.
    pub host: Arc<dyn ToolHost>,
    /// The checkout's absolute path on the worker.
    pub workspace: Option<String>,
}

/// Runs the planner pool for the whole run: resumes every plan session a restart cut short
/// (open or `stopped`), plans at once on [`PLANNER`] when the run has no tasks, then runs every
/// request (from the overseer's `replan`/`split_task` and the feeder) on a free planner,
/// bringing up `master-plan-2`, `master-plan-3` on demand. Returns at shutdown, when every
/// sender is gone, or once the run is done: a done run plans nothing, and a request that comes
/// then is answered so.
pub async fn run_plan_master(ctx: RunCtx, tools: ReadTools, live: LiveSessions, mut requests: mpsc::Receiver<PlanAsk>) {
    let mut events = ctx.events.subscribe();
    if is_done(&ctx).await {
        tracing::info!("{RUN_DONE}: the plan master plans nothing");
        return;
    }
    // A paused run plans nothing: wait for the resume, or shutdown.
    if !wait_while_paused(&ctx, &mut events).await {
        return;
    }
    let limits = FlowLimits::for_settings(&ctx.settings);

    // A plan session left open or `stopped` by a shutdown is resumed, not started over. When
    // none is waiting, an empty run starts with a fresh plan on the base planner.
    let mut resumes: VecDeque<(String, u32, PlanRequest)> = VecDeque::new();
    match resumable_sessions(&ctx).await {
        Ok(found) => {
            for (agent, session) in found {
                let req = stored_request(&ctx, &agent, session).await.unwrap_or_else(|| PlanRequest::overseer(""));
                resumes.push_back((agent, session, req));
            }
        }
        Err(e) => tracing::warn!(error = %e, "the planner pool could not read the plan sessions"),
    }
    let mut initial_pending = false;
    if resumes.is_empty() {
        match ctx.store.task_counts(ctx.run_id).await {
            // Outcomes ask for their work themselves, a piece at a time.
            Ok(counts) if counts.is_empty() => initial_pending = !steers(&ctx).await,
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "the planner pool could not read the run's tasks"),
        }
    }
    // A repair hold persisted from a previous controller process is only meaningful while its
    // Split/Reissue plan session is still resumable (its request is in `resumes`). Any other hold
    // came from a queued request lost with the old process: release it so the task can be
    // dispatched again instead of staying held forever.
    let resumed_targets: HashSet<String> = resumes.iter().flat_map(|(_, _, req)| req.replace_targets()).collect();
    match ctx.store.open_tasks(ctx.run_id).await {
        Ok(tasks) => {
            for t in tasks {
                if t.data.repair_pending
                    && !resumed_targets.contains(&t.id)
                    && let Err(e) = ctx.store.set_task_repair_pending(&t.id, false).await
                {
                    tracing::warn!(task = %t.id, error = %e, "could not release a stale repair hold");
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "could not reconcile stale repair holds"),
    }

    let mut pool = Pool::default();
    let mut pending: Vec<PlanRequest> = Vec::new();
    let mut requests_closed = false;
    // The queue of a controller that went away is gone with it.
    let mut published = String::new();
    publish(&ctx, &published).await;

    loop {
        if requests_closed && pending.is_empty() && resumes.is_empty() && !initial_pending && pool.running.is_empty() {
            break;
        }
        // Pausing the run or holding the base planner holds the whole pool: no extra planner
        // may do the work a hold is stopping.
        let blocked = held(&ctx, &ctx.names.planner(1)).await || run_paused(&ctx).await;
        let has_work = initial_pending || !resumes.is_empty() || !pending.is_empty();
        if !blocked && has_work && is_done(&ctx).await {
            if let Some(req) = pending.first() {
                let reason = req.reason.clone();
                tracing::info!(%reason, "{RUN_DONE}: a re-plan request is not planned");
                let detail = format!("{RUN_DONE}, so this request was not planned: {reason}");
                let event = NewEvent {
                    level: Level::Note,
                    kind: "plan",
                    subject: ctx.names.planner(1),
                    title: "A re-plan was asked for after the run was done".into(),
                    detail,
                    link: "overview",
                };
                if let Err(e) = ctx.store.add_event(event).await {
                    tracing::warn!(error = %e, "recording a plan event failed");
                }
            }
            let pending_targets: Vec<String> = pending.iter().flat_map(PlanRequest::replace_targets).collect();
            pending.clear();
            resumes.clear();
            initial_pending = false;
            requests_closed = true;
            clear_repair_pending(&ctx, &pending_targets).await;
            if pool.running.is_empty() {
                break;
            }
        }
        if !blocked {
            // Resumes of sessions cut short come before new requests.
            while pool.has_room(&limits) {
                let next = next_resume(&ctx, &resumes, &pool.running).await;
                let Some(i) = next else { break };
                let Some((agent, session, req)) = resumes.remove(i) else { break };
                let (ctx, tools, live, planner) = (ctx.clone(), tools.clone(), live.clone(), agent.clone());
                let plan = async move { resume_as(&ctx, &tools, &planner, session, &live).await };
                pool.start(agent, req, plan);
            }
            if initial_pending && pool.has_room(&limits) {
                initial_pending = false;
                let req = PlanRequest::initial("The run starts: plan the whole goal.");
                let planner = ctx.names.planner(1);
                let plan = plan_on(&ctx, &tools, &planner, req.clone(), &live);
                pool.start(planner, req, plan);
            }
            while pool.has_room(&limits) {
                let now = andaime_store::now_ms();
                let allow_fill = !ctx.models.masters_moved();
                let Some(i) = pick_pending(&mut pending, &pool.running, now, &limits, allow_fill) else {
                    if !allow_fill && pending.iter().any(PlanRequest::is_fill) {
                        pending.retain(|p| !p.is_fill());
                        let event = NewEvent {
                            level: Level::Note,
                            kind: "plan",
                            subject: ctx.names.planner(1),
                            title: "Planning paused: control routes capped".into(),
                            detail: "Queued Fill requests were dropped because every paid control route is capped \
                                     and masters run on the worker model."
                                .into(),
                            link: "tasks",
                        };
                        if let Err(e) = ctx.store.add_event(event).await {
                            tracing::warn!(error = %e, "recording a plan throttle event failed");
                        }
                    }
                    break;
                };
                let req = pending.remove(i);
                let Some(agent) = free_planner(&ctx, &pool.running, limits.max_planners()).await else {
                    pending.insert(i, req);
                    break;
                };
                let plan = plan_on(&ctx, &tools, &agent, req.clone(), &live);
                pool.start(agent, req, plan);
            }
        }
        let now_shown = shown(&pending, &pool.running);
        if now_shown != published {
            publish(&ctx, &now_shown).await;
            published = now_shown;
        }
        let needs_events = initial_pending || !resumes.is_empty() || !pending.is_empty();
        let can_recv = !requests_closed;
        tokio::select! {
            biased;
            () = ctx.shutdown.cancelled() => break,
            Some(ended) = pool.next_ended() => settle(&ctx, ended).await,
            // Wakes a held or paused pool when the owner lets it go on.
            _ = events.recv(), if needs_events => {}
            r = requests.recv(), if can_recv => match r {
                Some(ask) => {
                    let (req, answer) = ask.split();
                    let (kind, targets) = (req.kind.name(), req.replace_targets());
                    let queued = enqueue(&mut pending, &pool.running, req, andaime_store::now_ms(), &limits);
                    note_queued(&ctx, queued, kind, &targets, &limits).await;
                    answer.send(queued);
                }
                None => requests_closed = true,
            }
        }
    }

    // Shutdown stops every session at its next turn boundary; wait for each to record its end
    // before the pool returns.
    while let Some(ended) = pool.next_ended().await {
        settle(&ctx, ended).await;
    }
    publish(&ctx, "").await;
}

/// The session of `req` on a planner, for the pool to run.
fn plan_on(
    ctx: &RunCtx,
    tools: &ReadTools,
    planner: &str,
    req: PlanRequest,
    live: &LiveSessions,
) -> impl Future<Output = Result<Ended, PlanError>> + Send + 'static {
    let (ctx, tools, planner, live) = (ctx.clone(), tools.clone(), planner.to_owned(), live.clone());
    async move { plan_as(&ctx, &tools, &planner, &req, &live).await }
}

/// Records a request that got no place of its own in the queue. A refused one holds no task.
async fn note_queued(ctx: &RunCtx, queued: Queued, kind: &str, targets: &[String], limits: &FlowLimits) {
    let listed = if targets.is_empty() { String::new() } else { format!(" for {}", targets.join(", ")) };
    let (level, title, detail) = match queued {
        Queued::Waiting { .. } | Queued::Joined => return,
        Queued::Running => (
            Level::Note,
            "A plan request was coalesced with one already running",
            format!("A {kind} request{listed} was already being planned; the duplicate was not queued."),
        ),
        Queued::NoRoom => (
            Level::Note,
            "A plan request was not added to the one that waits",
            format!("A {kind} request{listed} belongs to a waiting request that has no room for more reasons."),
        ),
        Queued::Full => {
            tracing::warn!(kind, "a plan request was dropped: the plan queue is full");
            clear_repair_pending(ctx, targets).await;
            (
                Level::Warn,
                "A plan request was dropped: the plan queue is full",
                format!(
                    "A {kind} request{listed} was dropped because at most {} plan requests can wait. Any task held \
                     for repair was released; send the request again.",
                    limits.plan_queue_max.max(1)
                ),
            )
        }
    };
    let (subject, title) = (ctx.names.planner(1), title.to_owned());
    let event = NewEvent { level, kind: "plan", subject, title, detail, link: "tasks" };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording a plan queue event failed");
    }
}

/// Records how a planner's session ended. One that panicked closed nothing itself, so its session,
/// its planner and the tasks held for it are let go here.
async fn settle(ctx: &RunCtx, (planner, request, ended): EndedPlan) {
    let ended = match ended {
        Ok(ended) => ended,
        Err(e) => {
            tracing::error!(agent = %planner, error = %e, "a plan session broke off");
            if let Err(e) = close_broken_session(ctx, &planner).await {
                tracing::warn!(agent = %planner, error = %e, "could not close a broken plan session");
            }
            clear_repair_pending(ctx, &request.replace_targets()).await;
            Err(PlanError::BrokeOff(e.to_string()))
        }
    };
    report(ctx, &planner, ended).await;
}

async fn close_broken_session(ctx: &RunCtx, planner: &str) -> Result<(), StoreError> {
    let Some(agent) = ctx.store.agent(planner).await? else { return Ok(()) };
    let open = ctx.store.agent_session(planner, agent.session).await?.is_some_and(|s| s.ended.is_empty());
    if open {
        ctx.store.end_agent_session(planner, agent.session, "failed").await?;
    }
    ctx.store.set_agent_activity(planner, AgentState::Idle, "").await?;
    ctx.emit(RunEvent::Agent { id: planner.to_owned() });
    ctx.emit(RunEvent::Plan);
    Ok(())
}

/// The first resumable session whose planner is neither busy nor held on its own.
async fn next_resume(
    ctx: &RunCtx,
    resumes: &VecDeque<(String, u32, PlanRequest)>,
    busy: &HashMap<String, PlanRequest>,
) -> Option<usize> {
    for (i, (agent, _, _)) in resumes.iter().enumerate() {
        if !busy.contains_key(agent) && !held(ctx, agent).await {
            return Some(i);
        }
    }
    None
}

/// The first pool planner that is free and not held on its own. Extra planners are created
/// only when a session starts on them, so a run with one plan never brings them up.
async fn free_planner(ctx: &RunCtx, busy: &HashMap<String, PlanRequest>, max_planners: usize) -> Option<String> {
    for index in 1..=max_planners.min(MAX_PLANNERS) {
        let id = ctx.names.planner(index);
        if !busy.contains_key(&id) && !held(ctx, &id).await {
            return Some(id);
        }
    }
    None
}

async fn report(ctx: &RunCtx, agent: &str, ended: Result<Ended, PlanError>) {
    let (level, title, detail) = match ended {
        Ok(Ended::Finished) => return,
        Ok(Ended::Stopped) => (Level::Info, "The plan master stopped", String::new()),
        Ok(other) => (Level::Warn, "The plan master did not finish", format!("{other:?}")),
        Err(e) => (Level::Warn, "The plan master could not run", e.to_string()),
    };
    tracing::info!(agent, %title, %detail, "plan master");
    let event = NewEvent { level, kind: "plan", subject: agent.into(), title: title.into(), detail, link: "overview" };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::error!(error = %e, "recording a plan event failed");
    }
}

/// Starts a plan session for `reason` on the base planner and runs it to its end.
///
/// # Errors
/// No model serves the planner now, or the store failed.
pub async fn plan(ctx: &RunCtx, tools: &ReadTools, reason: &str) -> Result<Ended, PlanError> {
    let request = PlanRequest::overseer(reason);
    plan_as(ctx, tools, &ctx.names.planner(1), &request, &LiveSessions::none()).await
}

async fn plan_as(
    ctx: &RunCtx,
    tools: &ReadTools,
    agent: &str,
    request: &PlanRequest,
    live: &LiveSessions,
) -> Result<Ended, PlanError> {
    let ended = plan_session(ctx, tools, agent, request, live).await;
    settle_repair_request(ctx, request, &ended).await;
    ended
}

async fn plan_session(
    ctx: &RunCtx,
    tools: &ReadTools,
    agent: &str,
    request: &PlanRequest,
    live: &LiveSessions,
) -> Result<Ended, PlanError> {
    let routes = ctx.models.routes(ModelRole::Planner)?;
    let Some(request) = &hold_targets(ctx, request).await? else { return Ok(Ended::Finished) };
    ensure_agent(ctx, agent).await?;
    let working = live.working_on();
    let packet = packet_for(ctx, tools, request, &working).await?;
    let session = ctx.store.start_agent_session(agent, PLAN_KIND, None, &encode_packet(&packet)?).await?;
    // Persist the request with the session so a resumed or restarted plan keeps its budget and
    // kind, and `add_tasks` can enforce it.
    ctx.store.set_meta(&request_key(agent, session), &request.encode()).await?;
    tracing::info!(agent, session, reason = %request.reason, kind = request.kind.name(), "a planner starts a plan");
    Ok(run_session(ctx, tools, agent, routes, session, Saved::new(packet), request, live).await?)
}

/// Holds the tasks a Split/Reissue is about off dispatch, now that a planner works on them, and
/// returns the request for those: while it waited, an agent may have taken a task up or finished
/// it, and such a task is let be. `None`: no task is left to repair.
async fn hold_targets(ctx: &RunCtx, request: &PlanRequest) -> Result<Option<PlanRequest>, StoreError> {
    let (mut held, mut past) = (Vec::new(), Vec::new());
    for id in request.replace_targets() {
        if ctx.store.hold_for_repair(&id).await? {
            ctx.emit(RunEvent::Task { id: id.clone() });
            held.push(id);
        } else {
            let state = ctx.store.task(&id).await?.map_or_else(|| "gone".to_owned(), |t| t.state.to_string());
            past.push(format!("{id} is {state}"));
        }
    }
    if past.is_empty() {
        return Ok(Some(request.clone()));
    }
    let past = past.join(", ");
    let event = NewEvent {
        level: Level::Note,
        kind: "plan",
        subject: ctx.names.planner(1),
        title: "A repair was not needed any more".into(),
        detail: format!("When a planner was free, {past}: it goes on as it is."),
        link: "tasks",
    };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording a plan event failed");
    }
    if held.is_empty() {
        return Ok(None);
    }
    let mut request = request.clone();
    let _ = write!(request.reason, "\n\nLeave these as they are, whatever is said of them above: {past}.");
    request.kind = PlanKind::Reissue { targets: held };
    Ok(Some(request))
}

/// Clears the repair-pending marker on every target task that still has one, so a task held
/// for a split/reissue is dispatchable again once the planner request ends without replacing it.
async fn clear_repair_pending(ctx: &RunCtx, targets: &[String]) {
    for id in targets {
        match ctx.store.task(id).await {
            Ok(Some(task)) if task.data.repair_pending => {
                if let Err(e) = ctx.store.set_task_repair_pending(id, false).await {
                    tracing::warn!(task = %id, error = %e, "could not clear a task's repair marker");
                } else {
                    ctx.emit(RunEvent::Task { id: id.clone() });
                }
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(task = %id, error = %e, "could not read a task's repair marker"),
        }
    }
}

/// Releases a Split/Reissue request's targets when its planner session ends for good, or could
/// not run (a `Stopped` session resumes from its journal and keeps the hold).
async fn settle_repair_request(ctx: &RunCtx, request: &PlanRequest, ended: &Result<Ended, PlanError>) {
    if !matches!(ended, Ok(Ended::Stopped)) {
        clear_repair_pending(ctx, &request.replace_targets()).await;
    }
}

/// Every planner's latest session that is a plan left open or `stopped` by a shutdown, in pool
/// order. Each planner's own rows and session number make its plan independently resumable.
async fn resumable_sessions(ctx: &RunCtx) -> Result<Vec<(String, u32)>, PlanError> {
    let mut out = Vec::new();
    let mut agents = ctx.store.agents(ctx.run_id).await?;
    agents.sort_by_key(|a| ctx.names.planner_index(&a.id).unwrap_or(usize::MAX));
    for agent in agents {
        if ctx.names.planner_index(&agent.id).is_none() || agent.session == 0 {
            continue;
        }
        let Some(rows) = ctx.store.agent_session(&agent.id, agent.session).await? else { continue };
        if rows.kind == PLAN_KIND && (rows.ended.is_empty() || rows.ended == "stopped") {
            out.push((agent.id, agent.session));
        }
    }
    Ok(out)
}

async fn resume_as(
    ctx: &RunCtx,
    tools: &ReadTools,
    agent: &str,
    session: u32,
    live: &LiveSessions,
) -> Result<Ended, PlanError> {
    let request = stored_request(ctx, agent, session).await.unwrap_or_else(|| PlanRequest::overseer(""));
    let ended = resume_session(ctx, tools, agent, session, &request, live).await;
    settle_repair_request(ctx, &request, &ended).await;
    ended
}

async fn resume_session(
    ctx: &RunCtx,
    tools: &ReadTools,
    agent: &str,
    session: u32,
    request: &PlanRequest,
    live: &LiveSessions,
) -> Result<Ended, PlanError> {
    let routes = ctx.models.routes(ModelRole::Planner)?;
    let rows = ctx
        .store
        .agent_session(agent, session)
        .await?
        .ok_or_else(|| PlanError::Resume(format!("session {session} is gone")))?;
    let saved = saved_from_rows(&rows)?;
    tracing::info!(agent, session, kind = request.kind.name(), "a planner resumes its plan");
    Ok(run_session(ctx, tools, agent, routes, session, saved, request, live).await?)
}

async fn ensure_agent(ctx: &RunCtx, id: &str) -> Result<(), StoreError> {
    let agent = NewAgent { id: id.into(), run_id: ctx.run_id, cluster: CONTROL_CLUSTER.into(), role: "planner".into() };
    ctx.store.upsert_agent(agent).await
}

#[allow(clippy::too_many_arguments, reason = "one caller starts a session, one resumes it")]
async fn run_session(
    ctx: &RunCtx,
    tools: &ReadTools,
    agent: &str,
    routes: andaime_agent::Routes,
    session: u32,
    saved: Saved,
    request: &PlanRequest,
    live: &LiveSessions,
) -> Result<Ended, StoreError> {
    let mut specs = tools.specs.clone();
    let parallel: HashSet<String> = specs.iter().map(|s| s.name.clone()).collect();
    let own: Vec<Arc<dyn ControllerTool>> = vec![
        Arc::new(AddTasks),
        Arc::new(AmendTask),
        Arc::new(RetireTask::new(live.clone())),
        Arc::new(NarrowLease),
        Arc::new(ReleaseLease),
        Arc::new(FinishPlan),
    ];
    specs.extend(own.iter().map(|t| t.spec()));
    let limits = FlowLimits::for_settings(&ctx.settings);
    let max_turns = limits.planner_turns(ctx.settings.max_turns);
    let max_turns = request.max_turns.map_or(max_turns, |m| max_turns.min(m.max(1)));
    let spec = Spec {
        agent: agent.into(),
        session,
        role: Role::Planner,
        system: system_prompt(Role::Planner, ctx.settings.standards.as_ref()),
        tools: specs,
        parallel,
        // The planner changes no file: it has no writing tool, so no lease applies.
        rules: PathRules::new(tools.workspace.clone(), &[]).unwrap_or_default(),
        ladder: ctx.settings.ladder,
        compact_at_pct: ctx.settings.compact_at_pct,
        // Planner sessions are capped well below `settings.max_turns` (default 40, never above
        // the run's own ceiling or the request's) so a flood of plans cannot hold the control
        // model for hours.
        max_turns,
        ticket: Ticket {
            agent: agent.into(),
            what: "plan".into(),
            // Fill/Unblock planners yield to audits and the overseer while sharing Master.
            priority: planner_priority(ctx.models.as_ref(), &request.kind),
            unblocks: 0,
        },
    };
    let caller = Caller { agent: agent.into(), session, role: Role::Planner, task: None };
    let host = Arc::new(ControllerHost::new(ctx.clone(), caller, own, Some(Arc::clone(&tools.host))));
    let journal = Arc::new(StoreJournal::new(ctx.clone(), agent, session));
    let ended = run_control_session(ctx, spec, routes, host, journal, saved).await;
    ctx.store.end_agent_session(agent, session, ended_label(&ended)).await?;
    ctx.store.set_agent_activity(agent, AgentState::Idle, "").await?;
    ctx.emit(RunEvent::Plan);
    Ok(ended)
}

/// The owner's brief for the plan master: all of one that is not very long. With its beginning alone, tasks came out
/// that the rest of it forbids.
fn whole_brief(brief: &crate::brief::Brief) -> String {
    let text = brief.text.trim();
    let (shown, rest) = match text.char_indices().nth(BRIEF_CHARS) {
        None => (text, String::new()),
        Some((most, _)) => {
            let head = text.get(..most).unwrap_or(text);
            let head = head.rfind('\n').and_then(|end| head.get(..end)).unwrap_or(head);
            let place = if brief.outside { "The rest is not in the repository." } else { "Read the rest in BRIEF.md." };
            (head, format!("(It goes on. {place})\n\n"))
        }
    };
    format!(
        "## The owner's brief\n\n{}\n\n{rest}Every task you write keeps to it. When work comes back because it cannot be \
         done the way the brief says, do not plan another way that the brief rules out: plan for what the brief says \
         to do then, or leave it open and say so.\n\n",
        shown.trim_end()
    )
}

/// The plan master's first message: the goal, the clusters, what is merged, why it runs, and the
/// open tasks.
#[allow(dead_code, reason = "kept for tests and callers of the plain-reason packet")]
pub(crate) async fn packet(
    ctx: &RunCtx,
    tools: &ReadTools,
    reason: &str,
    working: &HashSet<String>,
) -> Result<String, StoreError> {
    let request = PlanRequest::overseer(reason);
    packet_for(ctx, tools, &request, working).await
}

/// [`packet`] for a structured request: adds the enforced budget to the reason and a flow
/// summary (per-cluster idle/runnable/gate/backlog and gate pressure) before the task list. What
/// stays the same from plan to plan comes first, for the provider's prompt cache.
pub(crate) async fn packet_for(
    ctx: &RunCtx,
    tools: &ReadTools,
    request: &PlanRequest,
    working: &HashSet<String>,
) -> Result<String, StoreError> {
    let s = &ctx.settings;
    let mut p = String::with_capacity(4096);
    p.push_str("# Plan\n\n");
    let brief = crate::brief::of(&ctx.store, &s.project).await?.filter(|brief| !brief.from_goal);
    // Of a long brief the goal is only the beginning.
    if brief.as_ref().is_none_or(|brief| crate::brief::goal(&brief.text) != s.goal.trim()) {
        let _ = write!(p, "## Goal\n\n{}\n\n", s.goal.trim());
    }
    if let Some(brief) = &brief {
        p.push_str(&whole_brief(brief));
    }
    match &s.done_test {
        Some(t) => {
            let _ = write!(p, "## The project's done-test\n\n`{t}`\n\n");
        }
        None => p.push_str("## The project's done-test\n\nNone is configured.\n\n"),
    }
    p.push_str("## Clusters\n\nEvery task goes to one cluster: build tasks to a builder cluster, research tasks to a researcher cluster.\n\n");
    for c in &s.clusters {
        let _ = writeln!(p, "- `{}`: {} agents, role {}", c.id, c.agents, c.role.label());
    }
    p.push_str("\n## Lease model\n\n");
    match s.lease_policy {
        LeasePolicy::Legacy => p.push_str(
            "The run policy is `legacy` (its kill switch): every task is enforced as `serial`, whatever its stored \
             `lease_mode` says.\n\nEvery task's `files` is a hard lease: overlapping tasks never run at the same time. \
             `exclusive` scopes are additional hard locks. `reads` never blocks.\n\n",
        ),
        LeasePolicy::Optimistic => p.push_str(
            "`files` is write intent: overlapping tasks run in their own task checkouts and the merge gate auto-merges \
             or sends the second back with the conflict files. Only `exclusive` scopes (path globs or \
             `resource:<name>`) serialize, and a serial task (`lease_mode: \"serial\"`) still waits for any overlapping \
             writer.\n\n",
        ),
    }
    p.push_str(
        "`files` (alias `writes`) is the task's declared write intent; `reads` is advisory and never blocks; \
         `exclusive` lists path globs or `resource:<name>` that serialize even in optimistic mode; `lease_mode` is \
         `serial` or `optimistic` (leave it unset to follow the run's model). `narrow_lease` and `release_lease` \
         edit a task's scopes monotonically using the `lease_rev` in its task line.\n\n",
    );
    if let Some(ws) = &tools.workspace {
        let _ = write!(
            p,
            "\n## Repository\n\nThe repository is checked out at `{ws}`. Read it with the read-only tools.\n"
        );
    }
    if let Some(services) = ctx.hub.services().and_then(|all| all.told_short(&s.project)) {
        let _ = write!(p, "\n## Services the agents may use\n\n{services}");
    }
    let counts = ctx.store.task_counts(ctx.run_id).await?;
    let count = |state: TaskState| counts.iter().find(|(s, _)| s == state.as_str()).map_or(0, |(_, n)| *n);
    let (merged, replaced) = (count(TaskState::Merged), count(TaskState::Replaced));
    let tasks = ctx.store.open_tasks(ctx.run_id).await?;
    p.push_str(&merged_list(ctx, merged, request, &tasks).await?);
    let _ = write!(p, "\n## Why you run now\n\n{}\n", request.display_reason().trim());

    let agents = ctx.store.agents(ctx.run_id).await?;
    let occ = Occupancy::of(&tasks, &agents, working, s.lease_policy);

    // Flow summary: what is runnable, what the gate holds and how full it is. The planner sees
    // the same truth as the feeder and dispatcher instead of an empty-looking task list.
    let limits = FlowLimits::for_settings(s);
    let gate_rows = ctx.store.gate_rows(ctx.run_id, PACKET_GATE_ROWS).await.unwrap_or_default();
    let configured = configured_clusters(s);
    let busy = HashSet::new();
    let flow = FlowSnapshot::snapshot(
        &tasks,
        &agents,
        working,
        &busy,
        s.lease_policy,
        &limits,
        &gate_rows,
        &configured,
        andaime_store::now_ms(),
    );
    p.push_str("\n## Flow now\n\n");
    let g = &flow.gate;
    let _ = writeln!(
        p,
        "- Gate: queue {}/{} (queued {}, checking {}), gate WIP {}/{}, oldest wait {}s, EWMA round {}s, ETA {}s, \
         merged 15m {} / 60m {}, sent back 60m {}{}",
        g.queue,
        g.queue_limit,
        g.queued,
        g.checking,
        g.wip,
        g.wip_limit,
        g.oldest_wait_ms / 1_000,
        g.ewma_round_ms / 1_000,
        g.eta_ms / 1_000,
        g.merged_15m,
        g.merged_60m,
        g.sent_back_60m,
        if g.saturated { " (saturated)" } else { "" }
    );
    for c in flow.clusters.values() {
        let wip_limit = if c.wip_limit == u32::MAX { "unlimited".to_owned() } else { c.wip_limit.to_string() };
        let _ = writeln!(
            p,
            "- `{}` ({}): idle {} (pinned {}, unplaced {}), ready {} (runnable {}, deferred by gate WIP {}, \
             lease-blocked {}, gate-blocked {}, paused-blocked {}, working {}), running {}, gate {}, sent_back {}, \
             waiting {} (soon {}), paused {}, open {} (gate-bound {}, research {}), WIP {}/{}",
            c.cluster,
            c.role,
            c.idle,
            c.idle_pinned,
            c.idle_unplaced,
            c.ready,
            c.runnable,
            c.deferred_gate,
            c.blocked_lease,
            c.blocked_gate,
            c.blocked_paused,
            c.blocked_working,
            c.running,
            c.gate,
            c.sent_back,
            c.waiting,
            c.waiting_soon,
            c.paused,
            c.open_tasks,
            c.open_gate_bound,
            c.open_research,
            c.wip,
            wip_limit
        );
    }

    p.push_str("\n## Open tasks\n\n");
    if tasks.is_empty() {
        p.push_str(if counts.is_empty() { "None yet.\n" } else { "None.\n" });
    }
    // The newest when there are too many, so that they are never hidden behind the oldest rows.
    let older = tasks.len().saturating_sub(MAX_LISTED_TASKS);
    for t in tasks.iter().skip(older) {
        let _ = writeln!(p, "{}{}", task_line(t, s.lease_policy), blockers_note(&occ, t));
    }
    if older > 0 {
        let _ = writeln!(p, "- … and {older} older open task(s) not listed");
    }
    if merged > 0 || replaced > 0 {
        let _ = writeln!(p, "\n{merged} task(s) are merged and {replaced} replaced so far.");
    }
    p.push_str("\nAdd tasks with `add_tasks`, then call `finish` with a short summary of the plan.\n");
    Ok(p)
}

/// What the project has already, by the titles of merged tasks, so that a planner need not read
/// the repository to find out: the last ones, oldest first, and of those merged before them the
/// ones in the request's cluster or on the files of the tasks it repairs.
async fn merged_list(ctx: &RunCtx, merged: u32, request: &PlanRequest, open: &[TaskRow]) -> Result<String, StoreError> {
    if merged == 0 {
        return Ok(String::new());
    }
    let mut out = String::from("\n## Merged so far\n\n");
    let line = |out: &mut String, t: &TaskRow| {
        let _ = writeln!(out, "- {} ({}) {}", t.id, t.cluster, quote(&t.title, MAX_TITLE_CHARS));
    };
    let before = merged.saturating_sub(MERGED_LISTED) / MERGED_LISTED * MERGED_LISTED;
    let last = ctx.store.merged_tasks(ctx.run_id, 0, merged - before).await?;
    for t in last.iter().rev() {
        line(&mut out, t);
    }
    if before == 0 {
        return Ok(out);
    }
    let targets = request.replace_targets();
    let files: Vec<String> =
        open.iter().filter(|t| targets.contains(&t.id)).flat_map(|t| lease_entries(&t.data)).collect();
    let near = |t: &TaskRow| {
        request.cluster_name() == Some(t.cluster.as_str())
            || (!files.is_empty() && leases_overlap(&files, &lease_entries(&t.data)))
    };
    let older = ctx.store.merged_tasks(ctx.run_id, merged - before, MERGED_SEARCHED).await?;
    let near: Vec<&TaskRow> = older.iter().filter(|t| near(t)).take(MERGED_NEAR).collect();
    if !near.is_empty() {
        out.push_str("\nMerged before those, near this request, the last first:\n\n");
        for t in near {
            line(&mut out, t);
        }
    }
    Ok(out)
}

// ---- add_tasks ----------------------------------------------------------------------------------

/// `add_tasks`: the plan master adds a batch of tasks to the graph, or the pieces of a task it
/// splits. The store refuses unknown dependencies and cycles; the refusal goes back to the model
/// as an error it can fix.
pub struct AddTasks;

/// One task as the model writes it, or as the owner sends it from the panel.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct TaskArg {
    #[serde(default)]
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) description: String,
    #[serde(default)]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) cluster: String,
    #[serde(default)]
    pub(crate) priority: Option<String>,
    #[serde(default)]
    pub(crate) deps: Vec<String>,
    #[serde(default)]
    pub(crate) contract: String,
    #[serde(default)]
    pub(crate) done_test: String,
    #[serde(default, alias = "writes")]
    pub(crate) files: Vec<String>,
    #[serde(default)]
    pub(crate) reads: Vec<String>,
    #[serde(default)]
    pub(crate) exclusive: Vec<String>,
    /// None: follow the run's lease model (optimistic under `lease_model = "optimistic"`, else serial).
    #[serde(default)]
    pub(crate) lease_mode: Option<LeaseMode>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ReplaceArg {
    One(String),
    Many(Vec<String>),
}

impl ReplaceArg {
    fn targets(&self) -> Vec<String> {
        match self {
            Self::One(id) => vec![id.clone()],
            Self::Many(ids) => ids.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct AddTasksArgs {
    tasks: Vec<TaskArg>,
    /// The tasks this batch replaces (a split/reissue), by id: one id or an array of ids.
    #[serde(default)]
    replaces: Option<ReplaceArg>,
}

/// The task ids a call replaces, trimmed, non-empty and unique in first-seen order.
fn parse_targets(replaces: Option<&ReplaceArg>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arg) = replaces {
        for id in arg.targets() {
            let id = id.trim();
            if !id.is_empty() && !out.iter().any(|existing| existing == id) {
                out.push(id.to_owned());
            }
        }
    }
    out
}

impl TaskArg {
    /// Checks the fields that depend only on the argument text: title, bounded texts, list
    /// limits and glob validation. Every problem is named after `name`.
    pub(crate) fn check_fields(&self, name: &str, problems: &mut Vec<String>) {
        let title = self.title.trim();
        if title.is_empty() {
            problems.push(format!("{name}: `title` is empty"));
        }
        if title.chars().any(char::is_control) {
            problems.push(format!("{name}: `title` must be one line, without line breaks or control characters"));
        }
        let n = title.chars().count();
        if n > MAX_TITLE_CHARS {
            problems.push(format!(
                "{name}: `title` has {n} characters; keep it to {MAX_TITLE_CHARS} and put the rest in `description`"
            ));
        }
        for (field, text, max) in [
            ("description", &self.description, MAX_TEXT_CHARS),
            ("contract", &self.contract, MAX_TEXT_CHARS),
            ("done_test", &self.done_test, MAX_COMMAND_CHARS),
        ] {
            let n = text.chars().count();
            if n > max {
                problems.push(format!("{name}: `{field}` has {n} characters; keep it to {max}"));
            }
        }
        for (field, list) in
            [("files", &self.files), ("deps", &self.deps), ("reads", &self.reads), ("exclusive", &self.exclusive)]
        {
            if list.len() > MAX_LIST {
                problems.push(format!("{name}: `{field}` has {} entries; give at most {MAX_LIST}", list.len()));
            }
            if list.iter().any(|x| x.chars().count() > MAX_NAME_CHARS) {
                problems.push(format!("{name}: an entry of `{field}` is longer than {MAX_NAME_CHARS} characters"));
            }
        }
        for entry in &self.files {
            if entry.trim().starts_with("resource:") {
                problems.push(format!("{name}: `files` names paths; put shared resources in `exclusive` ({entry:?})"));
            } else if let Err(e) = valid_entry("files", entry) {
                problems.push(format!("{name}: {e}"));
            }
        }
        for entry in &self.reads {
            if let Err(e) = valid_entry("reads", entry) {
                problems.push(format!("{name}: {e}"));
            }
        }
        for entry in &self.exclusive {
            if let Err(e) = valid_entry("exclusive", entry) {
                problems.push(format!("{name}: {e}"));
            }
        }
    }

    /// Checks one task against the run's clusters and the limits, and returns it as the store
    /// takes it. What is wrong goes to `problems`, each named after `name`.
    pub(crate) fn check(self, ctx: &RunCtx, name: &str, created_by: &str, problems: &mut Vec<String>) -> NewTask {
        self.check_with_priority(ctx, name, created_by, None, problems)
    }

    /// [`TaskArg::check`] with a request-level default priority (Fill requests default to
    /// `improve`; every other caller keeps `normal`).
    pub(crate) fn check_with_priority(
        self,
        ctx: &RunCtx,
        name: &str,
        created_by: &str,
        default_priority: Option<&str>,
        problems: &mut Vec<String>,
    ) -> NewTask {
        let mut t = self;
        let only_reads = ctx.settings.only_reads();
        if only_reads {
            // Only the owner's checks run there.
            t.done_test.clear();
        }
        t.check_fields(name, problems);
        let title = t.title.trim();
        let role = ctx.settings.clusters.iter().find(|c| c.id == t.cluster).map(|c| c.role);
        let want = match t.kind.as_str() {
            "build" => Some(Role::Builder),
            "research" => Some(Role::Researcher),
            _ => {
                problems.push(format!("{name}: `kind` must be `build` or `research`, not {:?}", t.kind));
                None
            }
        };
        match (role, want) {
            (None, _) => {
                let ids: Vec<&str> = ctx.settings.clusters.iter().map(|c| c.id.as_str()).collect();
                let cluster: String = t.cluster.chars().take(MAX_NAME_CHARS).collect();
                problems.push(format!("{name}: there is no cluster {cluster:?}; the clusters are {}", ids.join(", ")));
            }
            (Some(have), Some(want)) if have != want => problems.push(format!(
                "{name}: cluster `{}` is a {} cluster, so it cannot take a {} task",
                t.cluster,
                have.label(),
                t.kind
            )),
            _ => {}
        }
        if t.kind == "build" {
            if t.done_test.trim().is_empty() && !only_reads {
                problems
                    .push(format!("{name}: a build task needs a `done_test`, a command that passes when it is done"));
            }
            if t.files.is_empty() {
                problems.push(format!("{name}: a build task needs `files`, the globs of the files it may change"));
            }
        }
        let lease_mode = t.lease_mode.unwrap_or(ctx.settings.lease_policy.mode());
        let priority = t.priority.unwrap_or_else(|| default_priority.unwrap_or("normal").to_owned());
        if !TASK_PRIORITIES.contains(&priority.as_str()) {
            problems.push(format!("{name}: `priority` must be one of {}", TASK_PRIORITIES.join(", ")));
        }
        NewTask {
            key: t.key,
            cluster: t.cluster,
            title: title.to_owned(),
            kind: t.kind,
            priority,
            deps: t.deps,
            data: TaskData {
                description: t.description,
                contract: t.contract,
                done_test: t.done_test,
                files: t.files,
                reads: t.reads,
                exclusive: t.exclusive,
                lease_mode,
                created_by: created_by.to_owned(),
                ..TaskData::default()
            },
        }
    }
}

/// Whether a task packet is bookkeeping *about* other tasks rather than work on the project:
/// withdrawal records, supersession fragments/folds, canonical-owner memos, retirement
/// packets, no-op records or per-task paperwork guards. General across projects: it matches the
/// task-graph record-keeping vocabulary, not any project's names, files or live task ids.
/// Legitimate documentation, research and tests for the product are not matched.
pub(crate) fn bookkeeping_marker(title: &str, description: &str) -> Option<&'static str> {
    const MARKERS: [(&str, &str); 18] = [
        ("withdrawal record", "withdrawal record"),
        ("withdrawn-task", "withdrawn-task record"),
        ("withdrawn task", "withdrawn-task record"),
        ("withdrawn duplicate", "withdrawn duplicate record"),
        ("withdrawn packet", "withdrawn packet paperwork"),
        ("withdrawn-packet", "withdrawn packet paperwork"),
        ("supersession fragment", "supersession fragment"),
        ("supersession record", "supersession record"),
        ("supersession fold", "supersession fold"),
        ("supersession packet", "supersession packet"),
        ("supersession registry", "supersession registry"),
        ("retirement paperwork", "retirement paperwork"),
        ("retirement packet", "retirement packet"),
        ("no-op record", "no-op record"),
        ("cancellation manifest", "cancellation manifest"),
        ("canonical owner", "canonical-owner memo"),
        ("single owner of", "canonical-owner confirmation"),
        ("own-file stdlib", "per-task paperwork guard"),
    ];
    let title_norm = normalize_title(title);
    let text = format!("{title_norm} {}", description.to_ascii_lowercase());
    for (needle, label) in MARKERS {
        if text.contains(needle) {
            return Some(label);
        }
    }
    if title_norm.starts_with("retire t-") {
        return Some("retirement packet");
    }
    None
}

/// Whether a task only looks whether the lint or the checks are clean, which the gate's checks
/// say on every merge: its title sets out to verify that, and it writes nothing but a note, or
/// says itself that it records the outcome. A task that fixes something, or that writes the test,
/// is not matched.
pub(crate) fn only_rechecks(title: &str, files: &[String]) -> bool {
    let title = title.to_lowercase();
    let words: Vec<&str> = title
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|w| !w.is_empty())
        .collect();
    if !words.first().is_some_and(|w| matches!(*w, "verify" | "confirm" | "check" | "re-verify" | "recheck")) {
        return false;
    }
    let says_clean = words.iter().any(|w| w.ends_with("-clean") || w.ends_with("-green"))
        || words.windows(2).any(|w| {
            matches!(w, [before, "clean" | "green"]
                if matches!(*before, "is" | "are" | "stays" | "runs" | "fully" | "lint" | "baseline" | "ci"))
        });
    let records = words.iter().position(|w| *w == "record").is_some_and(|at| {
        words.iter().skip(at + 1).take(3).any(|w| matches!(*w, "evidence" | "result" | "results" | "outcome"))
    });
    let note = |f: &String| f.starts_with("docs/") || f.ends_with(".md") || f.ends_with(".txt");
    says_clean && (records || files.iter().all(note))
}

/// A title normalized for duplicate comparison: trimmed, case-folded and single-spaced.
pub(crate) fn normalize_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    for word in title.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        for ch in word.chars() {
            out.extend(ch.to_lowercase());
        }
    }
    out
}

/// A title normalized for duplicate comparison including punctuation variants: lowercase,
/// alphanumeric characters kept, every other run collapsed to one space, trimmed.
pub(crate) fn canonical_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut gap = false;
    for ch in title.chars() {
        if ch.is_alphanumeric() {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.extend(ch.to_lowercase());
        } else {
            gap = true;
        }
    }
    out
}

/// Splits a command into shell-ish words, honoring single/double quotes and backslash escapes.
fn command_tokens(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if q == '"' && c == '\\' {
                if let Some(e) = chars.next() {
                    cur.push(e);
                }
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '\\' => {
                if let Some(e) = chars.next() {
                    cur.push(e);
                }
            }
            c if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')') => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// A whitespace/token-normalized done-test key: quoted words unquoted, `./` stripped, lowercase.
fn command_key(cmd: &str) -> String {
    command_tokens(cmd)
        .into_iter()
        .map(|t| {
            let t = t.strip_prefix("./").unwrap_or(&t);
            t.to_ascii_lowercase()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The test targets a done-test command names: path-like file tokens and dotted test modules,
/// normalized to lowercase paths (so `tests.test_a` and `tests/test_a.py`-style targets dedupe
/// even when the command text differs).
fn test_targets(cmd: &str) -> Vec<String> {
    let toks = command_tokens(cmd);
    let mut out = Vec::new();
    let mut skip_next = false;
    let mut first_word = true;
    for tok in toks {
        if skip_next {
            skip_next = false;
            continue;
        }
        if first_word && !tok.contains('=') {
            first_word = false;
            continue;
        }
        if tok.starts_with('-') {
            if matches!(
                tok.as_str(),
                "-m" | "-c" | "-e" | "-f" | "-k" | "-p" | "-s" | "-o" | "--pattern" | "--start-directory"
            ) {
                skip_next = true;
            }
            continue;
        }
        if tok.contains('=') || tok.contains("://") || tok.starts_with('$') {
            continue;
        }
        let mut cleaned =
            tok.strip_prefix("./").unwrap_or(&tok).trim_end_matches([',', ';', ')', ']']).to_ascii_lowercase();
        if cleaned.is_empty() || cleaned.starts_with('/') || cleaned.starts_with('~') {
            continue;
        }
        for ext in [".py", ".rs", ".go", ".js", ".ts", ".tsx", ".jsx", ".rb", ".c", ".cc", ".cpp"] {
            if let Some(stripped) = cleaned.strip_suffix(ext) {
                cleaned = stripped.to_owned();
                break;
            }
        }
        if cleaned.contains('/') {
            out.push(cleaned);
        } else if cleaned.contains('.') && cleaned.chars().any(|c| c.is_ascii_alphabetic()) {
            out.push(cleaned.replace('.', "/"));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Explicit path-like files named by a done-test command (to check they are in the task's
/// write/read scope), as they are written: on the workers `FooTest.java` and `footest.java` are
/// two files. Directories without a source extension, flags and inline `-c` code are skipped.
fn referenced_paths(cmd: &str) -> Vec<String> {
    const EXTS: &[&str] = &[
        ".py", ".rs", ".go", ".js", ".ts", ".tsx", ".jsx", ".rb", ".java", ".c", ".cc", ".cpp", ".h", ".hpp", ".sh",
        ".bash", ".pl", ".php", ".cs", ".kt", ".swift", ".lua",
    ];
    let toks = command_tokens(cmd);
    let mut out = Vec::new();
    let mut skip_next = false;
    let mut first_word = true;
    for tok in toks {
        if skip_next {
            skip_next = false;
            continue;
        }
        if first_word && !tok.contains('=') {
            first_word = false;
            continue;
        }
        if tok.starts_with('-') {
            if matches!(tok.as_str(), "-c" | "-m" | "-e" | "-f" | "-k" | "-p" | "-s" | "-o" | "-d") {
                skip_next = true;
            }
            continue;
        }
        if tok.contains('=') || tok.contains("://") || tok.starts_with('$') {
            continue;
        }
        let cleaned = tok.strip_prefix("./").unwrap_or(&tok).trim_end_matches([',', ';', ')', ']']);
        if cleaned.is_empty() || cleaned.starts_with('/') || cleaned.starts_with('~') {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        if EXTS.iter().any(|ext| lower.ends_with(ext)) {
            out.push(cleaned.to_owned());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The Python test modules a done-test names to `python3 -m unittest`, such as
/// `tests.test_a.SomeCase`: what runs is a file of the repository, though the command names none.
fn referenced_modules(cmd: &str) -> Vec<String> {
    let toks = command_tokens(cmd);
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(found) = toks.get(at..).and_then(|rest| rest.windows(2).position(|w| w == ["-m", "unittest"])) {
        at += found + 2;
        // `discover` names folders, not modules.
        if toks.get(at).is_some_and(|t| t == "discover") {
            continue;
        }
        while let Some(tok) = toks.get(at) {
            let module = |t: &str| {
                t.contains('.')
                    && t.split('.').all(|part| {
                        part.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
                            && part.chars().all(|c| c.is_alphanumeric() || c == '_')
                    })
            };
            if tok == "-k" {
                at += 1;
            } else if module(tok) && !tok.ends_with(".py") {
                out.push(tok.clone());
            } else if !tok.starts_with('-') {
                break;
            }
            at += 1;
        }
    }
    out.sort();
    out.dedup();
    out
}

/// What a done-test runs that must be in the repository: how the command names it, and the files
/// any one of which would be it.
fn needed_tests(cmd: &str) -> Vec<(String, Vec<String>)> {
    // Names are relative to where the command stands, and Python looks where it is told to.
    if command_tokens(cmd).iter().any(|t| matches!(t.as_str(), "cd" | "pushd") || t.starts_with("PYTHONPATH=")) {
        return Vec::new();
    }
    let paths = referenced_paths(cmd).into_iter().map(|p| (p.clone(), vec![p]));
    let modules = referenced_modules(cmd).into_iter().map(|m| {
        let parts: Vec<&str> = m.split('.').collect();
        // `a.b.Case` is `a/b.py`, or `a/b/Case.py`: only Python can tell a class from a module.
        let mut files: Vec<String> =
            (1..=parts.len()).filter_map(|n| parts.get(..n)).map(|p| format!("{}.py", p.join("/"))).collect();
        files.push(format!("{}/__init__.py", parts.join("/")));
        (m, files)
    });
    paths.chain(modules).filter(|(_, files)| !files.iter().any(|f| f.split('/').any(|part| part == ".."))).collect()
}

/// The files a task may write, without the shared resources it names.
fn written(files: &[String], exclusive: &[String]) -> Vec<String> {
    files.iter().chain(exclusive).filter(|e| !e.starts_with("resource:")).cloned().collect()
}

/// A build task as the check for its test's files sees it.
struct TestNeed<'a> {
    /// How a refusal names the task, with a `: `, or nothing.
    label: String,
    done_test: &'a str,
    /// What the task may write.
    files: Vec<String>,
    /// What the tasks it depends on may write.
    deps_files: Vec<String>,
}

/// The tasks whose done-test can never pass: it runs a file that main does not have, that the
/// task may not write and that no task it depends on makes. An agent on such a task finds no way
/// to finish, and every task that waits on it waits with it.
///
/// Without a main to look at (a new project), or when git does not answer, nothing is refused.
async fn missing_tests(ctx: &RunCtx, needs: &[TestNeed<'_>]) -> Vec<String> {
    let mut open: Vec<(&TestNeed<'_>, String, Vec<String>)> = Vec::new();
    for need in needs {
        let writable = |file: &String| {
            // An empty list names every file.
            let file = std::slice::from_ref(file);
            leases_overlap(file, &need.files) || (!need.deps_files.is_empty() && leases_overlap(file, &need.deps_files))
        };
        for (name, files) in needed_tests(need.done_test) {
            if !files.iter().any(writable) {
                open.push((need, name, files));
            }
        }
    }
    if open.is_empty() {
        return Vec::new();
    }
    let project = &ctx.settings.project;
    let mut asked: Vec<String> = open.iter().flat_map(|(_, _, files)| files.iter().cloned()).collect();
    asked.sort();
    asked.dedup();
    let main = match ctx.repos.rev(project, crate::git::MAIN).await {
        Ok(Some(main)) => main,
        Ok(None) => return Vec::new(),
        Err(e) => {
            tracing::warn!(error = %e, "could not look up the files of planned done-tests");
            return Vec::new();
        }
    };
    let present: HashSet<String> = match ctx.repos.present(project, &main, &asked).await {
        Ok(found) => found.into_iter().collect(),
        Err(e) => {
            tracing::warn!(error = %e, "could not look up the files of planned done-tests");
            return Vec::new();
        }
    };
    open.iter()
        .filter(|(_, _, files)| !files.iter().any(|f| present.contains(f)))
        .map(|(need, name, _)| {
            format!(
                "{}`done_test` runs `{name}`, which main does not have, this task may not write and no task it \
                 depends on makes, so it can never pass: add the test's file to `files`, or depend on the task that \
                 makes it",
                need.label
            )
        })
        .collect()
}

/// The configured project command a task done-test duplicates (the project done-test or a
/// configured check), if any. Such a whole-project command is already run by the gate.
fn configured_command_match(ctx: &RunCtx, cmd: &str) -> Option<String> {
    let key = command_key(cmd);
    if key.is_empty() {
        return None;
    }
    if let Some(project) = ctx.settings.done_test.as_deref()
        && command_key(project) == key
    {
        return Some("the project's done-test".to_owned());
    }
    ctx.settings
        .checks
        .iter()
        .find(|c| command_key(&c.command) == key)
        .map(|c| format!("configured check `{}`", c.name))
}

/// A sorted, lowercase alphanumeric token signature for title dedup beyond punctuation.
fn title_tokens(title: &str) -> String {
    let mut toks: Vec<String> =
        title.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_ascii_lowercase).collect();
    toks.sort();
    toks.dedup();
    toks.join(" ")
}

fn title_duplicate(a: &str, b: &str) -> bool {
    let ca = canonical_title(a);
    let ca = if ca.is_empty() { normalize_title(a) } else { ca };
    let cb = canonical_title(b);
    let cb = if cb.is_empty() { normalize_title(b) } else { cb };
    if !ca.is_empty() && ca == cb {
        return true;
    }
    let ta = title_tokens(a);
    !ta.is_empty() && ta == title_tokens(b)
}

fn lease_entries(data: &TaskData) -> Vec<String> {
    data.files.iter().chain(data.exclusive.iter()).cloned().collect()
}

impl AddTasks {
    /// Checks a batch: its size, its keys, each task as [`TaskArg::check`] does, its
    /// descriptions, duplicate canonical/token titles against open/merged tasks and within the
    /// batch, duplicate `done_test` targets + overlapping `files`, done-test validation and safe
    /// normalization (bare `python` -> `python3`, placeholder/no-test rejection,
    /// configured-check duplication and referenced-path lease coverage), and the active
    /// request's kind/quota rules. Every problem is listed at once; nothing is added if any
    /// fails. Returns the tasks and any normalization notes.
    fn validate(
        ctx: &RunCtx,
        tasks: Vec<TaskArg>,
        replaces: &[String],
        existing: &[TaskRow],
        created_by: &str,
        request: Option<&PlanRequest>,
        added: &PlanAdded,
    ) -> Result<(Vec<NewTask>, Vec<String>), Vec<String>> {
        let mut problems = Vec::new();
        let mut notes = Vec::new();
        if let Some(req) = request {
            if req.is_unblock() {
                return Err(vec![format!(
                    "this is an Unblock request for cluster `{}`: `add_tasks` is not allowed; use `narrow_lease`, \
                     `release_lease` or `finish`",
                    req.cluster_name().unwrap_or("?")
                )]);
            }
            match &req.kind {
                PlanKind::Split { target } => {
                    if replaces.is_empty() {
                        problems
                            .push(format!("this Split request replaces `{target}`: pass `replaces` = \"{target}\""));
                    } else if replaces.len() != 1 || replaces.first().is_none_or(|id| id != target) {
                        problems.push(format!(
                            "this Split request replaces `{target}`; `replaces` must be `{target}`, not {}",
                            replaces.join(", ")
                        ));
                    }
                }
                PlanKind::Reissue { targets } => {
                    for old in replaces {
                        if !targets.iter().any(|t| t == old) {
                            problems.push(format!(
                                "this Reissue request targets {}; `replaces` cannot include `{old}`",
                                targets.join(", ")
                            ));
                        }
                    }
                }
                _ if !replaces.is_empty() => problems.push(format!(
                    "`replaces` ({}) is only allowed for a Split or Reissue request; this is a {} request: call \
                     `add_tasks` without `replaces`",
                    replaces.join(", "),
                    req.kind.name()
                )),
                _ => {}
            }
            if req.max_tasks > 0 {
                let remaining = req.max_tasks.saturating_sub(added.tasks);
                if tasks.len() > remaining {
                    problems.push(format!(
                        "this {} request allows at most {} task(s) in this session and {} were already added: add \
                         at most {remaining} task(s) in this call (or finish without adding tasks)",
                        req.kind.name(),
                        req.max_tasks,
                        added.tasks
                    ));
                }
            }
        }
        if tasks.is_empty() {
            problems.push("`tasks` is empty: add at least one task".to_owned());
        }
        if tasks.len() > MAX_BATCH {
            problems.push(format!("{} tasks in one call; add at most {MAX_BATCH} per call", tasks.len()));
        }
        let default_priority = request.and_then(|r| r.default_priority.as_deref());
        let mut keys = HashSet::new();
        let mut names = Vec::with_capacity(tasks.len());
        let mut out = Vec::with_capacity(tasks.len());
        for (i, t) in tasks.into_iter().enumerate() {
            let key = t.key.trim();
            let name = if key.is_empty() {
                format!("task {}", i + 1)
            } else {
                format!("task `{}`", key.chars().take(40).collect::<String>())
            };
            if key.is_empty() {
                problems.push(format!("{name}: `key` is empty; give every task a short unique key"));
            } else if key.chars().count() > MAX_NAME_CHARS {
                problems.push(format!("{name}: `key` is longer than {MAX_NAME_CHARS} characters"));
            } else if !keys.insert(t.key.clone()) {
                problems.push(format!("{name}: the key is used twice in this call"));
            }
            let empty_description = t.description.trim().is_empty();
            let task = t.check_with_priority(ctx, &name, created_by, default_priority, &mut problems);
            if empty_description {
                problems.push(format!("{name}: `description` is empty; say concretely what to do and why"));
            }
            if let Some(kind) = bookkeeping_marker(&task.title, &task.data.description) {
                problems.push(format!(
                    "{name}: this is bookkeeping about other tasks ({kind}), not work on the project. Tasks must \
                     deliver product behavior, real verification or a concrete goal requirement; replace, retire or \
                     amend duplicate/superseded tasks directly instead of adding records, fragments or meta-audits"
                ));
            }
            if only_rechecks(&task.title, &task.data.files) {
                problems.push(format!(
                    "{name}: it only looks whether the checks are clean, and the gate says that on every merge. Leave \
                     it out, or plan the fix for what is not clean"
                ));
            }
            names.push(name);
            out.push(task);
        }
        // Done-test validation and safe normalization for every task that carries a command.
        for (task, name) in out.iter_mut().zip(&names) {
            if task.data.done_test.trim().is_empty() {
                continue;
            }
            let check = check_done_test(&task.kind, &task.data.done_test);
            if let Some(from) = &check.normalized_from {
                notes.push(format!("{name}: normalized `done_test` from `{from}` to `{}`", check.command));
                task.data.done_test.clone_from(&check.command);
            }
            for p in &check.problems {
                problems.push(format!("{name}: {p}"));
            }
            if check.problems.is_empty() && task.kind == "build" {
                if let Some(what) = configured_command_match(ctx, &task.data.done_test) {
                    problems.push(format!(
                        "{name}: its `done_test` repeats {what}; the gate already runs it, so give a task-scoped test \
                         command"
                    ));
                }
                let entries: Vec<String> = task
                    .data
                    .files
                    .iter()
                    .chain(&task.data.reads)
                    .chain(&task.data.exclusive)
                    .filter(|e| !e.starts_with("resource:"))
                    .cloned()
                    .collect();
                for path in referenced_paths(&task.data.done_test) {
                    if entries.is_empty() || !leases_overlap(std::slice::from_ref(&path), &entries) {
                        problems.push(format!(
                            "{name}: `done_test` references `{path}`, which is outside `files` and `reads`; add it to \
                             the task's lease or reads"
                        ));
                    }
                }
            }
        }
        if let Some(req) = request.filter(|r| r.is_fill())
            && req.max_non_improve != usize::MAX
        {
            let call_non = out.iter().filter(|t| t.priority != "improve").count();
            if added.non_improve.saturating_add(call_non) > req.max_non_improve {
                problems.push(format!(
                    "this Fill request allows at most {} non-improve (`path`/`normal`) task(s) and {} were already \
                     added; this call has {call_non} non-improve task(s), while every task defaults to `improve`: use \
                     `improve` priority or fewer non-improve tasks",
                    req.max_non_improve, added.non_improve
                ));
            }
        }
        // The tasks a split/reissue replaces are retired in the same write, so they do not block
        // their replacement; replaced tasks are gone for good. If any named task cannot be
        // replaced, leave that refusal to the store instead of masking it with duplicate
        // problems about the pieces a previous split already added.
        let unresolved_replaces = replaces.iter().any(|id| {
            existing.iter().find(|t| t.id == *id).is_none_or(|t| {
                matches!(t.state, TaskState::Running | TaskState::Gate | TaskState::Merged | TaskState::Replaced)
            })
        });
        let target_set: HashSet<&str> = replaces.iter().map(String::as_str).collect();
        let open: Vec<&TaskRow> = if unresolved_replaces {
            Vec::new()
        } else {
            existing.iter().filter(|t| t.state != TaskState::Replaced && !target_set.contains(t.id.as_str())).collect()
        };
        let mut seen_titles: Vec<(String, String, String)> = Vec::new();
        for (task, name) in out.iter().zip(&names) {
            if let Some((_, first, _)) = seen_titles
                .iter()
                .find(|(cluster, _, title)| cluster == &task.cluster && title_duplicate(title, &task.title))
            {
                problems.push(format!(
                    "{name}: its title duplicates {first} in this call for cluster `{}`; skip it or give it a \
                     distinct title",
                    task.cluster
                ));
            } else {
                seen_titles.push((task.cluster.clone(), name.clone(), task.title.clone()));
            }
            let dups: Vec<&str> = open
                .iter()
                .filter(|t| t.cluster == task.cluster && title_duplicate(&t.title, &task.title))
                .map(|t| t.id.as_str())
                .collect();
            if !dups.is_empty() {
                problems.push(format!(
                    "{name}: title duplicates existing {} in cluster `{}`; skip it or use a distinct title",
                    dups.join(", "),
                    task.cluster
                ));
            }
        }
        // Same `done_test` (or overlapping test targets) and overlapping files in the same
        // cluster catch re-worded lint/test cleanup duplicates; a dependency between the two
        // makes sequential work legitimate.
        for (i, (task, name)) in out.iter().zip(&names).enumerate() {
            if task.kind != "build" {
                continue;
            }
            let cmd = command_key(&task.data.done_test);
            if cmd.is_empty() {
                continue;
            }
            let targets = test_targets(&task.data.done_test);
            let same_test = |other: &TaskData| -> bool {
                if command_key(&other.done_test) == cmd {
                    return true;
                }
                let other_targets = test_targets(&other.done_test);
                !targets.is_empty() && targets.iter().any(|t| other_targets.contains(t))
            };
            let entries = lease_entries(&task.data);
            for t in &open {
                if !t.state.is_open() || t.cluster != task.cluster || !same_test(&t.data) {
                    continue;
                }
                if !leases_overlap(&entries, &lease_entries(&t.data)) {
                    continue;
                }
                if task.deps.iter().any(|d| d.trim() == t.id) {
                    continue;
                }
                problems.push(format!(
                    "{name}: its `done_test` and `files` duplicate existing {} (state {}, cluster `{}`, files {:?}); \
                     skip it, change the files or done_test, or add a dependency on {} so it waits",
                    t.id, t.state, t.cluster, t.data.files, t.id
                ));
                break;
            }
            for (prev, prev_name) in out.iter().zip(&names).take(i) {
                if prev.kind != "build" || prev.cluster != task.cluster {
                    continue;
                }
                if !same_test(&prev.data) || !leases_overlap(&entries, &lease_entries(&prev.data)) {
                    continue;
                }
                if prev.key.trim().is_empty()
                    || prev.key.trim() == task.key.trim()
                    || task.deps.iter().any(|d| d.trim() == prev.key.trim())
                    || prev.deps.iter().any(|d| d.trim() == task.key.trim())
                {
                    continue;
                }
                problems.push(format!(
                    "{name}: its `done_test` and `files` duplicate {prev_name} in this call; skip it, change the \
                     files or done_test, or add a dependency"
                ));
                break;
            }
        }
        if problems.is_empty() { Ok((out, notes)) } else { Err(problems) }
    }
}

/// What `add_tasks` answers: the ids by key, and the tasks they replace.
fn added(keys: &[String], ids: &[String], replaces: &[String], notes: &[String]) -> String {
    let pairs: Vec<String> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| match keys.get(i).filter(|k| !k.is_empty()) {
            Some(k) => format!("{k} = {id}"),
            None => id.clone(),
        })
        .collect();
    let mut content = format!("Added {} tasks: {}.", ids.len(), pairs.join(", "));
    if !replaces.is_empty() {
        let _ = write!(
            content,
            " They replace {}: it is retired, and the tasks that waited on it wait on them.",
            replaces.join(", ")
        );
    }
    for note in notes {
        let _ = write!(content, " Note: {note}.");
    }
    content
}

/// The answer to a call repeated after a restart: the first call's, from its marker (the ids
/// it added) and the call's own keys.
fn replayed(args: Option<&AddTasksArgs>, marker: &str) -> String {
    match serde_json::from_str::<Vec<String>>(marker) {
        Ok(ids) => {
            let keys: Vec<String> = args.map(|a| a.tasks.iter().map(|t| t.key.clone()).collect()).unwrap_or_default();
            let targets = parse_targets(args.and_then(|a| a.replaces.as_ref()));
            added(&keys, &ids, &targets, &[])
        }
        // A marker written before the ids were kept holds the answer itself.
        Err(_) => marker.to_owned(),
    }
}

#[async_trait]
impl ControllerTool for AddTasks {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "add_tasks".into(),
            description: "Add tasks to the task graph, all or none. Tasks in one call can depend on each other by \
                          `key`; tasks can also depend on existing tasks by id (such as T-004). Dependencies must \
                          not form a cycle. To split or reissue a task, add all of its pieces in one call with \
                          `replaces` (one id or a list), and give each piece every requirement of its part: whoever \
                          works on it also gets the replaced task's first description. `amend_task` repairs a task's \
                          packet in place. A build \
                          task's done_test must be a real test command that fails until the task is done (not bare \
                          `python`, `true`, `echo` or another placeholder) and its test files should \
                          be in `files` or `reads`."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "key": {"type": "string", "description": "A short name, unique in this call, that other tasks in it depend on"},
                                "title": {"type": "string", "description": "One line, at most 120 characters"},
                                "description": {"type": "string", "description": "What to do and why, for the agent that takes it"},
                                "kind": {"type": "string", "enum": ["build", "research"]},
                                "cluster": {"type": "string", "description": "The cluster that does it"},
                                "priority": {"type": "string", "enum": TASK_PRIORITIES, "description": "path: others wait on it; improve: when nothing else waits. Default normal"},
                                "deps": {"type": "array", "items": {"type": "string"}, "description": "Keys in this call or existing task ids"},
                                "contract": {"type": "string", "description": "The functions, endpoints or files other tasks rely on"},
                                "done_test": {"type": "string", "description": "A real shell test command that fails now and passes when the task is done, scoped to the task (for example `python3 -m unittest tests.test_x`, `cargo test -p pkg test_name`, or a project test script). No bare `python`, `true`, `echo`, or placeholder commands"},
                                "files": {"type": "array", "items": {"type": "string"}, "description": "Write intent (alias `writes`): the globs of the files the task may change"},
                                "reads": {"type": "array", "items": {"type": "string"}, "description": "Files the task expects to read; advisory, never blocks other tasks"},
                                "exclusive": {"type": "array", "items": {"type": "string"}, "description": "Path globs or `resource:<name>` that must not run with any overlapping write, even in optimistic mode: migrations, lockfiles, generated files; exact resource names serialize"},
                                "lease_mode": {"type": "string", "enum": ["serial", "optimistic"], "description": "Leave unset to follow the run's lease model; `serial` keeps legacy exclusive file claims"}
                            },
                            "required": ["key", "title", "description", "kind", "cluster", "done_test", "files"]
                        }
                    },
                    "replaces": {
                        "oneOf": [
                            {"type": "string"},
                            {"type": "array", "items": {"type": "string"}}
                        ],
                        "description": "Only for a Split or Reissue request: the task id(s) this batch replaces (for example \"T-012\" or [\"T-012\", \"T-013\"]). Each is retired only when the batch is accepted; tasks that waited on them wait on all new tasks"
                    }
                },
                "required": ["tasks"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> HostResult {
        // A call repeated after a restart answers what the first one did, and adds nothing: the
        // marker is written with the tasks, in one transaction.
        let marker = format!("exec:{exec_id}");
        let parsed: Result<AddTasksArgs, _> = serde_json::from_value(args.clone());
        match ctx.store.meta(&marker).await {
            Ok(Some(done)) => return HostResult::ok(replayed(parsed.as_ref().ok(), &done)),
            Ok(None) => {}
            Err(e) => return store_failed(&e),
        }
        let parsed = match parsed {
            Ok(a) => a,
            Err(e) => return HostResult::error(format!("Error: the arguments do not fit add_tasks: {e}")),
        };
        let AddTasksArgs { tasks: task_args, replaces: replace_arg } = parsed;
        let replaces = parse_targets(replace_arg.as_ref());
        let request = match ctx.store.meta(&request_key(&caller.agent, caller.session)).await {
            Ok(raw) => raw.map(|v| PlanRequest::parse(&v)),
            Err(e) => return store_failed(&e),
        };
        let added_so_far = match ctx.store.meta(&added_key(&caller.agent, caller.session)).await {
            Ok(Some(raw)) => serde_json::from_str::<PlanAdded>(&raw).unwrap_or_default(),
            Ok(None) => PlanAdded::default(),
            Err(e) => return store_failed(&e),
        };
        let existing = match ctx.store.tasks(ctx.run_id).await {
            Ok(t) => t,
            Err(e) => return store_failed(&e),
        };
        let (tasks, notes) = match Self::validate(
            ctx,
            task_args,
            &replaces,
            &existing,
            &caller.agent,
            request.as_ref(),
            &added_so_far,
        ) {
            Ok(t) => t,
            Err(problems) => {
                return HostResult::error(format!(
                    "Error: nothing was added. Fix these and call `add_tasks` again:\n- {}",
                    problems.join("\n- ")
                ));
            }
        };
        let needs: Vec<TestNeed<'_>> = tasks
            .iter()
            .filter(|t| t.kind == "build")
            .map(|t| {
                let in_batch = tasks.iter().filter(|d| t.deps.contains(&d.key)).map(|d| &d.data);
                let before = existing.iter().filter(|d| t.deps.contains(&d.id)).map(|d| &d.data);
                TestNeed {
                    label: format!("\"{}\": ", t.title),
                    done_test: &t.data.done_test,
                    files: written(&t.data.files, &t.data.exclusive),
                    deps_files: in_batch.chain(before).flat_map(|d| written(&d.files, &d.exclusive)).collect(),
                }
            })
            .collect();
        let problems = missing_tests(ctx, &needs).await;
        if !problems.is_empty() {
            return HostResult::error(format!(
                "Error: nothing was added. Fix these and call `add_tasks` again:\n- {}",
                problems.join("\n- ")
            ));
        }
        let keys: Vec<String> = tasks.iter().map(|t| t.key.clone()).collect();
        let task_count = tasks.len();
        let non_improve = tasks.iter().filter(|t| t.priority != "improve").count();
        let options = BatchOptions { replaces: None, marker: Some(marker) };
        // The store checks and retires the replace target(s) and the delta/lane-aware admission
        // caps in the same write transaction, so two planners racing to split the same task or
        // racing past a cap cannot both commit: the loser gets the refusal here.
        let limits = FlowLimits::for_settings(&ctx.settings);
        let cluster_agents: Vec<(String, u32)> =
            ctx.settings.clusters.iter().map(|c| (c.id.clone(), c.agents)).collect();
        let admission = AdmissionPolicy {
            gate_wip_limit: limits.wip_limit(),
            ready_headroom: limits.gate_parallelism,
            repair_headroom: limits.repair_headroom(),
            cluster_wip_per_agent: limits.cluster_wip_per_agent,
            cluster_agents,
            lease_policy: ctx.settings.lease_policy,
            reject_born_blocked: true,
        };
        let ids =
            match ctx.store.add_tasks_with_admission(ctx.run_id, tasks, options, replaces.clone(), admission).await {
                Ok(Ok(ids)) => ids,
                Ok(Err(problem)) => {
                    return HostResult::error(format!("Error: nothing was added: {problem}. Fix it and call again."));
                }
                Err(e) => return store_failed(&e),
            };
        if let Some(req) = request.as_ref() {
            let now_added = PlanAdded {
                tasks: added_so_far.tasks.saturating_add(task_count),
                non_improve: added_so_far.non_improve.saturating_add(non_improve),
            };
            if let Ok(value) = serde_json::to_string(&now_added)
                && let Err(e) = ctx.store.set_meta(&added_key(&caller.agent, caller.session), &value).await
            {
                tracing::warn!(error = %e, kind = req.kind.name(), "could not record the plan session's added count");
            }
        }
        tracing::info!(agent = %caller.agent, tasks = ids.len(), replaces = ?replaces, "tasks added");
        for old in &replaces {
            let event = NewEvent {
                level: Level::Info,
                kind: "task",
                subject: old.clone(),
                title: if replaces.len() == 1 { format!("{old} was split") } else { format!("{old} was replaced") },
                detail: format!("Replaced by {}.", ids.join(", ")),
                link: "tasks",
            };
            if let Err(e) = ctx.store.add_event(event).await {
                tracing::warn!(error = %e, "recording a split failed");
            }
            ctx.emit(RunEvent::Task { id: old.clone() });
        }
        ctx.emit(RunEvent::Plan);
        HostResult::ok(added(&keys, &ids, &replaces, &notes))
    }
}

pub(crate) fn store_failed(e: &StoreError) -> HostResult {
    tracing::error!(error = %e, "a controller tool's store call failed");
    HostResult::error("Error: the controller could not store this; try the call again.")
}

/// `amend_task`: repair a task's packet in place (without replacing it or adding rows).
pub struct AmendTask;

#[derive(Debug, Default, Deserialize)]
struct AmendArgs {
    task: String,
    /// Compare-and-set on the task's `lease_rev`; defaults to the revision read now.
    #[serde(default)]
    lease_rev: Option<u64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    contract: Option<String>,
    #[serde(default)]
    done_test: Option<String>,
    #[serde(default)]
    files: Option<Vec<String>>,
    #[serde(default)]
    reads: Option<Vec<String>>,
    #[serde(default)]
    exclusive: Option<Vec<String>>,
    #[serde(default)]
    deps: Option<Vec<String>>,
    #[serde(default)]
    priority: Option<String>,
    #[serde(default)]
    requeue: bool,
    #[serde(default)]
    reset_send_backs: bool,
    #[serde(default)]
    clear_failure: bool,
}

fn amend_error(problem: &AmendProblem) -> HostResult {
    HostResult::error(format!("Error: the task was not amended: {problem}. Nothing was written."))
}

#[async_trait]
impl ControllerTool for AmendTask {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "amend_task".into(),
            description: "Repair a non-running task's packet in place: fix done_test/files/reads/exclusive/deps/\
                          description/contract/priority, reset its failure counters, and optionally requeue a paused or \
                          sent-back task. Allowed for ready, waiting, sent-back and paused tasks; never for running, \
                          gated, merged or replaced tasks. Done-test validation applies (no bare `python`, \
                          placeholders)."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task": {"type": "string", "description": "The task id, such as T-012"},
                    "lease_rev": {"type": "integer", "description": "Optional compare-and-set revision from the task line; defaults to the current one"},
                    "title": {"type": "string"},
                    "description": {"type": "string"},
                    "contract": {"type": "string"},
                    "done_test": {"type": "string", "description": "A real test command, scoped to the task; no bare `python`, `true`, `echo` or placeholders"},
                    "files": {"type": "array", "items": {"type": "string"}, "description": "Replacement write globs (a build task must keep at least one)"},
                    "reads": {"type": "array", "items": {"type": "string"}},
                    "exclusive": {"type": "array", "items": {"type": "string"}},
                    "deps": {"type": "array", "items": {"type": "string"}, "description": "Replacement dependency ids"},
                    "priority": {"type": "string", "enum": TASK_PRIORITIES},
                    "requeue": {"type": "boolean", "description": "Move a paused/sent-back task back to ready (or waiting if dependencies are open), resetting its failure state and send-back counters"},
                    "reset_send_backs": {"type": "boolean"},
                    "clear_failure": {"type": "boolean"}
                },
                "required": ["task"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let args: AmendArgs = match serde_json::from_value(args.clone()) {
            Ok(a) => a,
            Err(e) => return HostResult::error(format!("Error: the arguments do not fit amend_task: {e}")),
        };
        let id = args.task.trim().to_owned();
        if id.is_empty() {
            return HostResult::error("Error: `task` is missing; it must be a non-empty task id.");
        }
        let request = match ctx.store.meta(&request_key(&caller.agent, caller.session)).await {
            Ok(raw) => raw.map(|v| PlanRequest::parse(&v)),
            Err(e) => return store_failed(&e),
        };
        if let Some(req) = request.as_ref() {
            match &req.kind {
                PlanKind::Fill { .. } | PlanKind::Unblock { .. } => {
                    return HostResult::error(format!(
                        "Error: this is a {} request: `amend_task` is only allowed for repair (Split/Reissue) or \
                         general planning requests.",
                        req.kind.name()
                    ));
                }
                PlanKind::Split { target } if target != &id => {
                    return HostResult::error(format!(
                        "Error: this Split request targets `{target}`; `amend_task` can only amend that task, not `{id}`."
                    ));
                }
                PlanKind::Reissue { targets } if !targets.iter().any(|t| t == &id) => {
                    return HostResult::error(format!(
                        "Error: this Reissue request targets {}; `amend_task` cannot amend `{id}`.",
                        targets.join(", ")
                    ));
                }
                _ => {}
            }
        }
        let task = match ctx.store.task(&id).await {
            Ok(Some(t)) if t.run_id == ctx.run_id => t,
            Ok(_) => return HostResult::error(format!("Error: there is no task `{id}` in this run.")),
            Err(e) => return store_failed(&e),
        };
        let validate_list = |field: &str, list: &[String], problems: &mut Vec<String>| {
            if list.len() > MAX_LIST {
                problems.push(format!("`{field}` has {} entries; give at most {MAX_LIST}", list.len()));
            }
            if list.iter().any(|x| x.chars().count() > MAX_NAME_CHARS) {
                problems.push(format!("an entry of `{field}` is longer than {MAX_NAME_CHARS} characters"));
            }
            if field != "deps" {
                for entry in list {
                    if field == "files" && entry.trim().starts_with("resource:") {
                        problems.push(format!("`files` names paths; put shared resources in `exclusive` ({entry:?})"));
                    } else if let Err(e) = valid_entry(field, entry) {
                        problems.push(e);
                    }
                }
            }
        };
        let mut problems = Vec::new();
        if let Some(t) = &args.title {
            let t = t.trim();
            if t.is_empty() {
                problems.push("`title` is empty".to_owned());
            }
            if t.chars().any(char::is_control) {
                problems.push("`title` must be one line, without line breaks or control characters".to_owned());
            }
            if t.chars().count() > MAX_TITLE_CHARS {
                problems.push(format!("`title` has {} characters; keep it to {MAX_TITLE_CHARS}", t.chars().count()));
            }
        }
        for (field, text) in [("description", &args.description), ("contract", &args.contract)] {
            if let Some(text) = text
                && text.chars().count() > MAX_TEXT_CHARS
            {
                problems
                    .push(format!("`{field}` has {} characters; keep it to {MAX_TEXT_CHARS}", text.chars().count()));
            }
        }
        if let Some(dt) = &args.done_test {
            if dt.chars().count() > MAX_COMMAND_CHARS {
                problems
                    .push(format!("`done_test` has {} characters; keep it to {MAX_COMMAND_CHARS}", dt.chars().count()));
            }
            if task.kind == "build" && dt.trim().is_empty() {
                problems.push("a build task needs a non-empty `done_test`".to_owned());
            }
        }
        for (field, list) in [("files", &args.files), ("reads", &args.reads), ("exclusive", &args.exclusive)] {
            if let Some(list) = list {
                validate_list(field, list, &mut problems);
            }
        }
        if let Some(deps) = &args.deps {
            validate_list("deps", deps, &mut problems);
        }
        if let Some(priority) = &args.priority
            && !TASK_PRIORITIES.contains(&priority.as_str())
        {
            problems.push(format!("`priority` must be one of {}", TASK_PRIORITIES.join(", ")));
        }
        let mut done_test = args.done_test.clone().filter(|_| !ctx.settings.only_reads());
        let mut normalized_note = None;
        if let Some(dt) = done_test.as_mut()
            && !dt.trim().is_empty()
        {
            let check = check_done_test(&task.kind, dt);
            for p in &check.problems {
                problems.push(p.clone());
            }
            if let Some(from) = &check.normalized_from {
                normalized_note = Some(format!("normalized `done_test` from `{from}` to `{}`", check.command));
            }
            *dt = check.command;
        }
        let effective_done_test = done_test.as_deref().unwrap_or(&task.data.done_test);
        if problems.is_empty() && task.kind == "build" && !effective_done_test.trim().is_empty() {
            if let Some(what) = configured_command_match(ctx, effective_done_test) {
                problems.push(format!(
                    "`done_test` repeats {what}; the gate already runs it, so give a task-scoped test command"
                ));
            }
            let files = args.files.as_ref().unwrap_or(&task.data.files);
            let reads = args.reads.as_ref().unwrap_or(&task.data.reads);
            let exclusive = args.exclusive.as_ref().unwrap_or(&task.data.exclusive);
            let entries: Vec<String> =
                files.iter().chain(reads).chain(exclusive).filter(|e| !e.starts_with("resource:")).cloned().collect();
            for path in referenced_paths(effective_done_test) {
                if entries.is_empty() || !leases_overlap(std::slice::from_ref(&path), &entries) {
                    problems.push(format!(
                        "`done_test` references `{path}`, which is outside `files` and `reads`; add it to the task's \
                         lease or reads"
                    ));
                }
            }
        }
        if problems.is_empty() && task.kind == "build" {
            let mut deps_files = Vec::new();
            for dep in args.deps.as_ref().unwrap_or(&task.deps) {
                match ctx.store.task(dep).await {
                    Ok(found) => {
                        deps_files.extend(found.iter().flat_map(|t| written(&t.data.files, &t.data.exclusive)));
                    }
                    Err(e) => return store_failed(&e),
                }
            }
            let files = written(
                args.files.as_ref().unwrap_or(&task.data.files),
                args.exclusive.as_ref().unwrap_or(&task.data.exclusive),
            );
            let need = TestNeed { label: String::new(), done_test: effective_done_test, files, deps_files };
            problems.extend(missing_tests(ctx, &[need]).await);
        }
        if !problems.is_empty() {
            return HostResult::error(format!(
                "Error: the task was not amended. Fix these and call `amend_task` again:\n- {}",
                problems.join("\n- ")
            ));
        }
        let amend = TaskAmend {
            title: args.title.as_ref().map(|t| t.trim().to_owned()),
            description: args.description,
            contract: args.contract,
            done_test,
            files: args.files,
            reads: args.reads,
            exclusive: args.exclusive,
            deps: args.deps,
            priority: args.priority,
            reset_send_backs: args.reset_send_backs,
            clear_failure: args.clear_failure,
            requeue: args.requeue,
        };
        let expected_rev = args.lease_rev.unwrap_or(task.data.lease_rev);
        let amended =
            match ctx.store.amend_task(ctx.run_id, &id, Some(expected_rev), &amend, ctx.settings.lease_policy).await {
                Ok(Ok(row)) => row,
                Ok(Err(problem)) => return amend_error(&problem),
                Err(e) => return store_failed(&e),
            };
        let mut changed: Vec<&str> = Vec::new();
        if amend.title.is_some() {
            changed.push("title");
        }
        if amend.description.is_some() {
            changed.push("description");
        }
        if amend.contract.is_some() {
            changed.push("contract");
        }
        if amend.done_test.is_some() {
            changed.push("done_test");
        }
        if amend.files.is_some() {
            changed.push("files");
        }
        if amend.reads.is_some() {
            changed.push("reads");
        }
        if amend.exclusive.is_some() {
            changed.push("exclusive");
        }
        if amend.deps.is_some() {
            changed.push("deps");
        }
        if amend.priority.is_some() {
            changed.push("priority");
        }
        let mut detail = if changed.is_empty() {
            "Packet counters/state repaired.".to_owned()
        } else {
            format!("Changed {}.", changed.join(", "))
        };
        if let Some(note) = &normalized_note {
            let _ = write!(detail, " {note}.");
        }
        if amended.state == TaskState::Ready {
            let _ = write!(detail, " It is ready to dispatch.");
        } else if amended.state == TaskState::Waiting {
            let _ = write!(detail, " It waits on open dependencies.");
        }
        let event = NewEvent {
            level: Level::Info,
            kind: "task",
            subject: id.clone(),
            title: format!("{id} was amended"),
            detail: detail.clone(),
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "recording a task amendment failed");
        }
        ctx.emit(RunEvent::Task { id: id.clone() });
        HostResult::ok(format!("Amended {id}: {detail}",))
    }
}

/// `finish` for the plan master: ends the plan with its summary.
struct FinishPlan;

#[async_trait]
impl ControllerTool for FinishPlan {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "finish".into(),
            description: "End the plan, with a short summary of it.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"summary": {"type": "string"}},
                "required": ["summary"]
            }),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, _exec_id: &str, args: &Value) -> HostResult {
        let summary = args.get("summary").and_then(Value::as_str).unwrap_or_default().trim().to_owned();
        let event = NewEvent {
            level: Level::Info,
            kind: "plan",
            subject: caller.agent.clone(),
            title: "The plan master finished a plan".into(),
            detail: summary,
            link: "overview",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "recording the plan's end failed");
        }
        HostResult::ending("Finished.")
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::{Kit, call_answer, text};
    use super::*;
    use crate::run::SpendState;
    use andaime_agent::{HostCall, Priority};
    use andaime_core::UsageRole;
    use std::time::Duration;

    const PATIENCE: Duration = Duration::from_secs(30);

    fn caller() -> Caller {
        Caller { agent: PLANNER.into(), session: 1, role: Role::Planner, task: None }
    }

    fn task(key: &str, deps: &[&str]) -> Value {
        json!({
            "key": key, "title": format!("Task {key}"), "description": "Do it.", "kind": "build", "cluster": "core",
            "deps": deps, "done_test": "python3 -m unittest tests.test_a", "files": ["src/a.py"]
        })
    }

    #[tokio::test]
    async fn add_tasks_adds_a_batch_with_dependencies_by_key_and_by_id() {
        let kit = Kit::new().await;
        let first = kit.add_task("Foundation").await;
        let mut events = kit.ctx.events.subscribe();
        let args = json!({"tasks": [task("model", &[first.as_str()]), task("api", &["model"])]});
        let r = AddTasks.call(&kit.ctx, &caller(), "master-plan.1.1.0", &args).await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(r.content, "Added 2 tasks: model = T-002, api = T-003.");
        assert_eq!(events.try_recv().unwrap(), RunEvent::Plan);
        let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        assert_eq!(tasks.len(), 3);
        assert_eq!(tasks[1].deps, std::slice::from_ref(&first));
        assert_eq!(tasks[2].deps, ["T-002"]);
        assert_eq!(tasks[2].state, TaskState::Waiting);
        assert_eq!(tasks[2].data.created_by, PLANNER);
        assert_eq!(tasks[2].data.files, ["src/a.py"]);

        // The same call again, after a restart, adds nothing and answers the same.
        let again = AddTasks.call(&kit.ctx, &caller(), "master-plan.1.1.0", &args).await;
        assert_eq!(again, r);
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn add_tasks_refuses_unknown_dependencies_and_cycles_and_adds_nothing() {
        let kit = Kit::new().await;
        let unknown = json!({"tasks": [task("a", &["T-404"])]});
        let r = AddTasks.call(&kit.ctx, &caller(), "e1", &unknown).await;
        assert!(r.is_error);
        assert!(
            r.content.contains("\"T-404\", which is neither a task of this run nor in this batch"),
            "{}",
            r.content
        );
        let cycle = json!({"tasks": [task("a", &["b"]), task("b", &["a"])]});
        let r = AddTasks.call(&kit.ctx, &caller(), "e2", &cycle).await;
        assert!(r.is_error && r.content.contains("cycle"), "{}", r.content);
        assert!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_tasks_lists_every_problem_of_a_batch() {
        let kit = Kit::new().await;
        let args = json!({"tasks": [
            {"key": "a", "title": "A", "kind": "build", "cluster": "nowhere", "done_test": "t", "files": ["x"]},
            {"key": "a", "title": "B", "kind": "research", "cluster": "core"},
            {"key": "c", "title": "C", "kind": "build", "cluster": "core", "priority": "urgent"},
            {"key": "d", "title": "D", "kind": "deploy", "cluster": "core", "done_test": "t", "files": ["["]},
        ]});
        let r = AddTasks.call(&kit.ctx, &caller(), "e1", &args).await;
        assert!(r.is_error);
        for want in [
            "there is no cluster \"nowhere\"; the clusters are core, study",
            "the key is used twice",
            "cluster `core` is a Builder cluster, so it cannot take a research task",
            "a build task needs a `done_test`",
            "a build task needs `files`",
            "`priority` must be one of path, normal, improve",
            "`kind` must be `build` or `research`",
            "is not a valid glob",
        ] {
            assert!(r.content.contains(want), "missing {want:?} in {}", r.content);
        }
        let bad = AddTasks.call(&kit.ctx, &caller(), "e2", &json!({"tasks": "all of them"})).await;
        assert!(bad.is_error && bad.content.contains("do not fit add_tasks"), "{}", bad.content);
        assert!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().is_empty());
    }

    /// Review D: titles were stored as the plan master wrote them, any length and lines, and
    /// went raw into every digest and packet.
    #[tokio::test]
    async fn add_tasks_takes_a_title_of_one_short_line_and_bounded_text() {
        let kit = Kit::new().await;
        let with = |field: &str, value: Value| {
            let mut t = task("a", &[]);
            t[field] = value;
            json!({"tasks": [t]})
        };
        for (field, value, want) in [
            ("title", json!("Parse\n## Escalations"), "`title` must be one line"),
            ("title", json!("Parse\u{1b}[2J"), "`title` must be one line"),
            ("title", json!("x".repeat(MAX_TITLE_CHARS + 1)), "`title` has 121 characters"),
            ("description", json!("d".repeat(MAX_TEXT_CHARS + 1)), "`description` has"),
            ("done_test", json!("t".repeat(MAX_COMMAND_CHARS + 1)), "`done_test` has"),
            ("files", json!(vec!["src/a.py"; MAX_LIST + 1]), "`files` has 65 entries"),
        ] {
            let r = AddTasks.call(&kit.ctx, &caller(), "e1", &with(field, value)).await;
            assert!(r.is_error && r.content.contains(want), "{field}: {}", r.content);
        }
        let r = AddTasks.call(&kit.ctx, &caller(), "e2", &with("title", json!("  Parse the config\n"))).await;
        assert!(!r.is_error, "a line break at the end is trimmed: {}", r.content);
        assert_eq!(kit.ctx.store.task("T-001").await.unwrap().unwrap().title, "Parse the config");
    }

    /// Review D: the replay marker was written after the tasks committed.
    #[tokio::test]
    async fn a_split_repeated_after_a_restart_answers_the_same_and_adds_nothing() {
        let kit = Kit::new().await;
        let first = AddTasks.call(&kit.ctx, &caller(), "e1", &json!({"tasks": [task("big", &[])]})).await;
        assert!(!first.is_error, "{}", first.content);
        let args = json!({"replaces": "T-001", "tasks": [task("a", &[]), task("b", &["a"])]});
        let r = AddTasks.call(&kit.ctx, &caller(), "master-plan.2.1.0", &args).await;
        assert_eq!(
            r.content,
            "Added 2 tasks: a = T-002, b = T-003. They replace T-001: it is retired, and the tasks that waited on it \
             wait on them."
        );
        assert_eq!(
            kit.ctx.store.meta("exec:master-plan.2.1.0").await.unwrap().as_deref(),
            Some(r#"["T-002","T-003"]"#)
        );
        let again = AddTasks.call(&kit.ctx, &caller(), "master-plan.2.1.0", &args).await;
        assert_eq!(again, r);
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 3);
        // A marker written before the ids were kept holds the answer itself.
        kit.ctx.store.set_meta("exec:old", "Added 1 tasks: x = T-009.").await.unwrap();
        let old = AddTasks.call(&kit.ctx, &caller(), "old", &args).await;
        assert_eq!(old.content, "Added 1 tasks: x = T-009.");
        // Replacing it again, or replacing a task that is worked on, is refused.
        let r = AddTasks.call(&kit.ctx, &caller(), "e3", &args).await;
        assert!(r.is_error && r.content.contains("T-001 cannot be replaced: it is replaced"), "{}", r.content);
    }

    #[test]
    fn quoted_text_cannot_end_its_quote_or_start_a_line() {
        assert_eq!(quote("Parse the config", 120), "\"Parse the config\"");
        assert_eq!(quote(" a \"b\" \\ c\nd\r\te ", 120), r#""a \"b\" \\ c\nd\r\te""#);
        assert_eq!(quote("x\u{1b}[2J\u{2028}y\u{202e}z", 120), r#""x\u{001b}[2J\u{2028}y\u{202e}z""#);
        assert_eq!(quote("abcdef", 3), "\"abc…\"");
        assert_eq!(quote("Ação", 120), "\"Ação\"", "letters stay as they are");
    }

    /// Answers the read-only worker tools.
    #[derive(Default)]
    struct Reader {
        calls: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ToolHost for Reader {
        async fn call(&self, call: HostCall<'_>) -> HostResult {
            self.calls.lock().unwrap().push(format!("{} {}", call.name, call.args));
            HostResult::ok("# Demo\nA link shortener.")
        }
    }

    fn read_tools(reader: Arc<Reader>) -> ReadTools {
        let spec =
            ToolSpec { name: "read".into(), description: "Read a file.".into(), parameters: json!({"type": "object"}) };
        ReadTools { specs: vec![spec], host: reader, workspace: Some("/work/demo/master-plan".into()) }
    }

    #[tokio::test]
    async fn a_plan_reads_adds_tasks_fixes_a_refusal_and_finishes() {
        let kit = Kit::new().await;
        let reader = Arc::new(Reader::default());
        kit.script.push(call_answer(&[("c1", "read", json!({"path": "README.md"}))]));
        kit.script.push(call_answer(&[("c2", "add_tasks", json!({"tasks": [task("a", &["ghost"])]}))]));
        kit.script.push(call_answer(&[("c3", "add_tasks", json!({"tasks": [task("a", &[]), task("b", &["a"])]}))]));
        kit.script.push(call_answer(&[("c4", "finish", json!({"summary": "two tasks"}))]));
        let mut events = kit.ctx.events.subscribe();

        let ended = plan(&kit.ctx, &read_tools(Arc::clone(&reader)), "The run starts.").await.unwrap();
        assert_eq!(ended, Ended::Finished);
        assert_eq!(*reader.calls.lock().unwrap(), [r#"read {"path":"README.md"}"#]);
        let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        assert_eq!(tasks.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["Task a", "Task b"]);

        let seen = kit.script.seen();
        assert_eq!(seen.len(), 4);
        let packet = text(&seen[0].messages[0]);
        assert!(packet.contains("The run starts.") && packet.contains("A link shortener with tests."), "{packet}");
        assert!(packet.contains("- `core`: 2 agents, role Builder"), "{packet}");
        assert_eq!(seen[0].system, system_prompt(Role::Planner, None));
        let names: Vec<&str> = seen[0].tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            ["read", "add_tasks", "amend_task", "retire_task", "narrow_lease", "release_lease", "finish"]
        );
        let refusal = text(seen[2].messages.last().unwrap());
        assert!(refusal.contains("Error: nothing was added") && refusal.contains("ghost"), "{refusal}");

        let mut got = Vec::new();
        while let Ok(e) = events.try_recv() {
            got.push(e);
        }
        assert!(got.contains(&RunEvent::Plan));
        let agent = kit.ctx.store.agent(PLANNER).await.unwrap().unwrap();
        assert_eq!(agent.state, AgentState::Idle);
        let rows = kit.ctx.store.agent_session(PLANNER, agent.session).await.unwrap().unwrap();
        assert_eq!(rows.ended, "finished");
        let roles: Vec<UsageRole> = kit.models.used.lock().unwrap().iter().map(|(role, ..)| *role).collect();
        assert_eq!(roles, [UsageRole::Plan; 4], "every request counts, as the plan master's");
    }

    #[tokio::test]
    async fn masters_go_behind_the_workers_when_the_paid_provider_is_capped() {
        let kit = Kit::new().await;
        assert_eq!(control_priority(kit.ctx.models.as_ref()), Priority::Control);
        kit.models.set_spend(SpendState::Warn);
        assert_eq!(control_priority(kit.ctx.models.as_ref()), Priority::Control);
        kit.models.set_spend(SpendState::Capped);
        assert_eq!(control_priority(kit.ctx.models.as_ref()), Priority::Improve);
    }

    #[tokio::test]
    async fn the_plan_master_plans_an_empty_run_then_on_request() {
        let kit = Kit::new().await;
        kit.script.push(call_answer(&[("c1", "add_tasks", json!({"tasks": [task("a", &[])]}))]));
        kit.script.push(call_answer(&[("c2", "finish", json!({"summary": "one"}))]));
        kit.script.push(call_answer(&[("c3", "finish", json!({"summary": "nothing to add"}))]));
        let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
        let master =
            tokio::spawn(run_plan_master(kit.ctx.clone(), read_tools(Arc::default()), LiveSessions::none(), rx));
        assert!(kit.script.next_request().await.contains("The run starts"));
        kit.script.next_request().await;
        tx.send(PlanRequest::overseer("Split T-001 into two.").into()).await.unwrap();
        assert!(kit.script.next_request().await.contains("Split T-001 into two."));
        drop(tx);
        master.await.unwrap();
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1);
    }

    /// A read tool that holds every call until the test opens permits.
    struct GatedReader {
        entered: mpsc::UnboundedSender<()>,
        entered_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<()>>,
        open: tokio::sync::Semaphore,
    }

    impl GatedReader {
        fn new() -> Arc<Self> {
            let (tx, rx) = mpsc::unbounded_channel();
            Arc::new(Self {
                entered: tx,
                entered_rx: tokio::sync::Mutex::new(rx),
                open: tokio::sync::Semaphore::new(0),
            })
        }

        async fn entered(&self) {
            tokio::time::timeout(PATIENCE, async { self.entered_rx.lock().await.recv().await })
                .await
                .expect("a planner never called read")
                .expect("the read channel closed");
        }
    }

    #[async_trait]
    impl ToolHost for GatedReader {
        async fn call(&self, call: HostCall<'_>) -> HostResult {
            let _ = self.entered.send(());
            let permit = tokio::select! {
                p = self.open.acquire() => p.ok(),
                () = call.cancel.cancelled() => None,
            };
            match permit {
                Some(permit) => {
                    permit.forget();
                    HostResult::ok("# Demo\nA link shortener.")
                }
                None => HostResult::error("cancelled"),
            }
        }
    }

    fn gated_tools(reader: Arc<GatedReader>) -> ReadTools {
        let spec =
            ToolSpec { name: "read".into(), description: "Read a file.".into(), parameters: json!({"type": "object"}) };
        ReadTools { specs: vec![spec], host: reader, workspace: Some("/work/demo/master-plan".into()) }
    }

    #[tokio::test]
    async fn two_replan_requests_run_concurrently_on_two_different_planners() {
        let kit = Kit::new().await;
        let reader = GatedReader::new();
        // The initial plan, the first re-plan and the queued re-plan each start with a read that
        // waits at the gate.
        for id in ["i1", "r1", "r2"] {
            kit.script.push(call_answer(&[(id, "read", json!({"path": "README.md"}))]));
        }
        let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
        let master =
            tokio::spawn(run_plan_master(kit.ctx.clone(), gated_tools(Arc::clone(&reader)), LiveSessions::none(), rx));
        reader.entered().await;
        for (cluster, reason) in [("core", "Add tasks for the first request."), ("study", "And for the second.")] {
            let req = PlanRequest { cluster: Some(cluster.into()), ..PlanRequest::overseer(reason) };
            tx.send(req.into()).await.unwrap();
        }
        reader.entered().await;
        // The default planner pool is bounded to 2 concurrent sessions: the initial plan and one
        // re-plan run, the second request waits and no third planner row is created.
        for id in ["master-plan", "master-plan-2"] {
            let agent = kit.ctx.store.agent(id).await.unwrap().unwrap_or_else(|| panic!("{id} was not created"));
            assert!(agent.session >= 1, "{id} ran no session");
            let rows = kit.ctx.store.agent_session(id, agent.session).await.unwrap().unwrap();
            assert_eq!(rows.ended, "", "{id} should still be running");
        }
        assert!(kit.ctx.store.agent("master-plan-3").await.unwrap().is_none(), "the pool is bounded to two planners");
        for id in ["f1", "f2", "f3"] {
            kit.script.push(call_answer(&[(id, "finish", json!({"summary": "done"}))]));
        }
        // Let the initial plan's read finish; it ends and the queued re-plan starts on the freed
        // planner slot (master-plan), while master-plan-2 still holds the first re-plan.
        reader.open.add_permits(1);
        reader.entered().await;
        assert_eq!(kit.ctx.store.agent("master-plan-2").await.unwrap().unwrap().session, 1);
        reader.open.add_permits(2);
        tokio::time::timeout(PATIENCE, async {
            loop {
                let mut done = true;
                for id in ["master-plan", "master-plan-2"] {
                    let agent = kit.ctx.store.agent(id).await.unwrap().unwrap();
                    let rows = kit.ctx.store.agent_session(id, agent.session).await.unwrap().unwrap();
                    if rows.ended != "finished" {
                        done = false;
                    }
                }
                if done {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all plans finish");
        drop(tx);
        tokio::time::timeout(PATIENCE, master).await.expect("the pool stops").unwrap();
    }

    /// A planner whose session panicked stayed busy until the controller was restarted.
    #[tokio::test]
    async fn a_session_that_panics_gives_back_its_planner_and_its_task() {
        let kit = Kit::new().await;
        let id = kit.add_task("Parse the config").await;
        let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
        let master =
            tokio::spawn(run_plan_master(kit.ctx.clone(), read_tools(Arc::default()), LiveSessions::none(), rx));
        // The script has no answer: the session panics.
        tx.send(PlanRequest::reissue(&[&id], "mend it").into()).await.unwrap();
        kit.script.next_request().await;
        let store = &kit.ctx.store;
        tokio::time::timeout(PATIENCE, async {
            while !store.recent_events(20).await.unwrap().iter().any(|e| e.title == "The plan master could not run") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the broken session is recorded");
        let agent = store.agent(PLANNER).await.unwrap().unwrap();
        assert_eq!((agent.state, agent.session), (AgentState::Idle, 1));
        assert_eq!(store.agent_session(PLANNER, 1).await.unwrap().unwrap().ended, "failed");
        assert!(!store.task(&id).await.unwrap().unwrap().data.repair_pending, "the task goes on");

        kit.script.push(call_answer(&[("f", "finish", json!({"summary": "done"}))]));
        tx.send(PlanRequest::overseer("Add what is missing.").into()).await.unwrap();
        assert!(kit.script.next_request().await.contains("Add what is missing."));
        drop(tx);
        tokio::time::timeout(PATIENCE, master).await.expect("the pool stops").unwrap();
        assert_eq!(store.agent(PLANNER).await.unwrap().unwrap().session, 2, "the same planner took the next plan");
    }

    #[tokio::test]
    async fn a_task_is_held_only_while_a_planner_repairs_it() {
        let kit = Kit::new().await;
        let store = &kit.ctx.store;
        let (ready, taken, gone) =
            (kit.add_task("Ready").await, kit.add_task("Taken").await, kit.add_task("Gone").await);
        kit.add_agent("builder-01").await;
        let reader = GatedReader::new();
        kit.script.push(call_answer(&[("r", "read", json!({"path": "README.md"}))]));
        let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
        let master =
            tokio::spawn(run_plan_master(kit.ctx.clone(), gated_tools(Arc::clone(&reader)), LiveSessions::none(), rx));
        let held = async |id: &str| store.task(id).await.unwrap().unwrap().data.repair_pending;
        // An agent took the second task up while the request waited: it is let be.
        assert!(store.claim_task(&taken, "builder-01", TaskData::default()).await.unwrap());
        tx.send(PlanRequest::reissue(&[&ready, &taken], "mend them").into()).await.unwrap();
        reader.entered().await;
        assert!(held(&ready).await && !held(&taken).await);
        let packet = text(&kit.script.seen()[0].messages[0]);
        assert!(packet.contains(&format!("Reissue/repair {ready}.")), "{packet}");
        assert!(
            packet.contains(&format!("Leave these as they are, whatever is said of them above: {taken} is running"))
        );
        kit.script.push(call_answer(&[("f", "finish", json!({"summary": "done"}))]));
        reader.open.add_permits(1);
        // Nothing is left to repair in this one: no session starts.
        store.set_task_state(&gone, TaskState::Merged, None).await.unwrap();
        tx.send(PlanRequest::split(&gone, "halve it").into()).await.unwrap();
        drop(tx);
        tokio::time::timeout(PATIENCE, master).await.expect("the pool stops").unwrap();
        assert!(!held(&ready).await, "released with the end of the plan");
        assert_eq!(kit.script.requests(), 2);
        let t = store.task(&taken).await.unwrap().unwrap();
        assert_eq!((t.state, t.owner.as_deref()), (TaskState::Running, Some("builder-01")));
        let events = store.recent_events(20).await.unwrap();
        assert_eq!(events.iter().filter(|e| e.title == "A repair was not needed any more").count(), 2);
    }

    #[tokio::test]
    async fn an_owner_hold_on_the_base_planner_holds_the_whole_pool() {
        let kit = Kit::new().await;
        let agent = NewAgent {
            id: PLANNER.into(),
            run_id: kit.ctx.run_id,
            cluster: CONTROL_CLUSTER.into(),
            role: "planner".into(),
        };
        kit.ctx.store.upsert_agent(agent).await.unwrap();
        kit.ctx.store.set_agent_hold(PLANNER, AgentState::Paused, "The owner paused the cluster.").await.unwrap();
        let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
        let master =
            tokio::spawn(run_plan_master(kit.ctx.clone(), read_tools(Arc::default()), LiveSessions::none(), rx));
        // An empty run would plan at once and a request would bring up an extra planner; neither
        // may bypass the hold on `master-plan`.
        tx.send(PlanRequest::overseer("Add tasks for a held pool.").into()).await.unwrap();
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(kit.script.requests(), 0, "no model call while the base planner is held");
        assert!(kit.ctx.store.agent("master-plan-2").await.unwrap().is_none(), "no extra planner bypasses the hold");
        assert_eq!(kit.ctx.store.agent(PLANNER).await.unwrap().unwrap().session, 0, "no plan session started");
        kit.ctx.shutdown.cancel();
        tokio::time::timeout(PATIENCE, master).await.expect("the pool stops").unwrap();
    }

    #[tokio::test]
    async fn a_stopped_plan_resumes_once_the_owner_lets_it_go_on() {
        let kit = Kit::new().await;
        let agent = NewAgent {
            id: PLANNER.into(),
            run_id: kit.ctx.run_id,
            cluster: CONTROL_CLUSTER.into(),
            role: "planner".into(),
        };
        kit.ctx.store.upsert_agent(agent).await.unwrap();
        let packet = encode_packet("The run starts: plan the whole goal.").unwrap();
        let session = kit.ctx.store.start_agent_session(PLANNER, PLAN_KIND, None, &packet).await.unwrap();
        // A shutdown cut the previous controller's plan short: the session ended `stopped`.
        kit.ctx.store.end_agent_session(PLANNER, session, "stopped").await.unwrap();
        kit.ctx.store.set_agent_hold(PLANNER, AgentState::Paused, "The owner paused the cluster.").await.unwrap();
        kit.script.push(call_answer(&[("c1", "finish", json!({"summary": "resumed"}))]));
        let (tx, rx) = mpsc::channel(REPLAN_QUEUE);
        let master =
            tokio::spawn(run_plan_master(kit.ctx.clone(), read_tools(Arc::default()), LiveSessions::none(), rx));
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(kit.script.requests(), 0, "no turn while the planner is held");
        // The owner releases the hold: the stopped plan session resumes from its journal.
        kit.ctx.store.set_agent_hold(PLANNER, AgentState::Idle, "").await.unwrap();
        kit.ctx.emit(RunEvent::Agent { id: PLANNER.into() });
        let request = tokio::time::timeout(PATIENCE, kit.script.next_request()).await.expect("the resumed plan runs");
        assert!(request.contains("The run starts"), "{request}");
        tokio::time::timeout(PATIENCE, async {
            loop {
                let agent = kit.ctx.store.agent(PLANNER).await.unwrap().unwrap();
                let rows = kit.ctx.store.agent_session(PLANNER, agent.session).await.unwrap().unwrap();
                if rows.ended == "finished" {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the resumed plan finishes");
        assert_eq!(
            kit.ctx.store.agent(PLANNER).await.unwrap().unwrap().session,
            session,
            "the stopped session itself resumed, not a new one"
        );
        drop(tx);
        tokio::time::timeout(PATIENCE, master).await.expect("the pool stops").unwrap();
    }

    #[tokio::test]
    async fn two_planners_racing_to_replace_a_task_let_only_one_win() {
        let kit = Kit::new().await;
        let id = kit.add_task("Big task").await;
        let args = json!({"replaces": id, "tasks": [task("piece", &[])]});
        let (a, b) = (caller(), caller());
        let (first, second) = tokio::join!(
            AddTasks.call(&kit.ctx, &a, "master-plan.2.1.0", &args),
            AddTasks.call(&kit.ctx, &b, "master-plan-2.1.0", &args),
        );
        let failures = [&first, &second].into_iter().filter(|r| r.is_error).count();
        assert_eq!(failures, 1, "one split wins and the other is refused: {first:?} {second:?}");
        let refused = if first.is_error { &first } else { &second };
        assert!(refused.content.contains("cannot be replaced"), "{}", refused.content);
        let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        assert_eq!(tasks.len(), 2, "the losing split added nothing");
        assert_eq!(kit.ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Replaced);
    }

    fn research(key: &str, title: &str, description: &str) -> Value {
        json!({
            "key": key, "title": title, "description": description, "kind": "research", "cluster": "study"
        })
    }

    #[tokio::test]
    async fn add_tasks_refuses_empty_descriptions_for_every_kind() {
        let kit = Kit::new().await;
        let mut build = task("b", &[]);
        build["description"] = json!("  \t ");
        let r = AddTasks.call(&kit.ctx, &caller(), "e1", &json!({"tasks": [build]})).await;
        assert!(r.is_error && r.content.contains("`description` is empty"), "{}", r.content);
        let r =
            AddTasks.call(&kit.ctx, &caller(), "e2", &json!({"tasks": [research("r", "Survey the API", "   ")]})).await;
        assert!(r.is_error && r.content.contains("`description` is empty"), "{}", r.content);
        assert!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().is_empty(), "nothing was added");
    }

    #[tokio::test]
    async fn add_tasks_refuses_duplicate_titles_in_existing_work_and_within_a_batch() {
        let kit = Kit::new().await;
        let first = AddTasks.call(&kit.ctx, &caller(), "e1", &json!({"tasks": [task("first", &[])]})).await;
        assert!(!first.is_error, "{}", first.content);
        let id = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap()[0].id.clone();

        let mut dup = task("dup", &[]);
        dup["title"] = json!("  task   FIRST ");
        let r = AddTasks.call(&kit.ctx, &caller(), "e2", &json!({"tasks": [dup]})).await;
        assert!(r.is_error && r.content.contains(&format!("duplicates existing {id}")), "{}", r.content);

        let mut a = task("a", &[]);
        a["title"] = json!("Parse the config");
        let mut b = task("b", &[]);
        b["title"] = json!(" parse   THE  CONFIG ");
        let r = AddTasks.call(&kit.ctx, &caller(), "e3", &json!({"tasks": [a, b]})).await;
        assert!(r.is_error && r.content.contains("duplicates task `a` in this call"), "{}", r.content);
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1, "no partial batch was added");
    }

    #[tokio::test]
    async fn a_split_may_reuse_the_title_of_the_task_it_replaces() {
        let kit = Kit::new().await;
        let first = AddTasks.call(&kit.ctx, &caller(), "e1", &json!({"tasks": [task("big", &[])]})).await;
        assert!(!first.is_error, "{}", first.content);
        let mut piece = task("piece", &[]);
        piece["title"] = json!("Task big");
        let args = json!({"replaces": "T-001", "tasks": [piece]});
        let r = AddTasks.call(&kit.ctx, &caller(), "e2", &args).await;
        assert!(!r.is_error, "{}", r.content);
    }

    #[tokio::test]
    async fn add_tasks_allows_research_with_a_new_subject() {
        let kit = Kit::new().await;
        let base = AddTasks
            .call(
                &kit.ctx,
                &caller(),
                "e1",
                &json!({"tasks": [research("base", "Sources and gaps", "Find what the goal lacks.")]}),
            )
            .await;
        assert!(!base.is_error, "{}", base.content);
        let r = AddTasks
            .call(
                &kit.ctx,
                &caller(),
                "e2",
                &json!({"tasks": [research("audit", "Audit the webhook retry path", "Find retry gaps.")]}),
            )
            .await;
        assert!(!r.is_error, "ordinary research with a new subject is allowed: {}", r.content);
    }

    fn with_policy(ctx: &RunCtx, policy: LeasePolicy) -> RunCtx {
        let mut settings = (*ctx.settings).clone();
        settings.lease_policy = policy;
        RunCtx { settings: Arc::new(settings), ..ctx.clone() }
    }

    #[tokio::test]
    async fn add_tasks_accepts_reads_exclusive_and_lease_mode_and_defaults_by_policy() {
        let kit = Kit::new().await;
        let with_lease = |key: &str, extra: Value| {
            let mut t = task(key, &[]);
            // Distinct done_test/files per task so the duplicate done_test+files rule does not
            // mask the lease-mode defaults under test.
            t["done_test"] = json!(format!("python3 -m unittest tests.test_{key}"));
            t["files"] = json!([format!("src/{key}.py")]);
            if extra.get("writes").is_some() {
                t.as_object_mut().unwrap().remove("files");
            }
            for (k, v) in extra.as_object().unwrap() {
                t[k] = v.clone();
            }
            json!({"tasks": [t]})
        };
        let r = AddTasks
            .call(
                &kit.ctx,
                &caller(),
                "e1",
                &with_lease(
                    "a",
                    json!({"reads": ["docs/**"], "exclusive": ["resource:db", "migrations/**"], "writes": ["src/a.rs"]}),
                ),
            )
            .await;
        assert!(!r.is_error, "{}", r.content);
        let a = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().remove(0);
        assert_eq!(a.data.files, ["src/a.rs"], "`writes` is an alias of `files`");
        assert_eq!(a.data.reads, ["docs/**"]);
        assert_eq!(a.data.exclusive, ["resource:db", "migrations/**"]);
        assert_eq!(a.data.lease_mode, LeaseMode::Serial, "omitted follows the legacy run policy");

        let optimistic = with_policy(&kit.ctx, LeasePolicy::Optimistic);
        let r = AddTasks.call(&optimistic, &caller(), "e2", &with_lease("b", json!({"lease_mode": "serial"}))).await;
        assert!(!r.is_error, "{}", r.content);
        let r = AddTasks.call(&optimistic, &caller(), "e3", &with_lease("c", json!({}))).await;
        assert!(!r.is_error, "{}", r.content);
        let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        let by_key = |title: &str| tasks.iter().find(|t| t.title == title).unwrap();
        assert_eq!(by_key("Task b").data.lease_mode, LeaseMode::Serial, "an explicit mode is kept");
        assert_eq!(by_key("Task c").data.lease_mode, LeaseMode::Optimistic, "omitted follows optimistic");

        // Every invalid field is named in the refusal.
        let bad = AddTasks
            .call(
                &kit.ctx,
                &caller(),
                "e4",
                &json!({"tasks": [
                    {"key": "r", "title": "R", "description": "d", "kind": "build", "cluster": "core", "done_test": "t",
                     "files": ["src/a.rs"], "reads": ["resource:db"], "exclusive": ["src/["]},
                    {"key": "f", "title": "F", "description": "d", "kind": "build", "cluster": "core", "done_test": "t",
                     "files": ["resource:db"]},
                    {"key": "p", "title": "P", "description": "d", "kind": "build", "cluster": "core", "done_test": "t",
                     "files": ["src/../etc/**"]},
                ]}),
            )
            .await;
        assert!(bad.is_error, "{}", bad.content);
        for want in [
            "reads name paths, not resources",
            "`exclusive` entry \"src/[\" is not a valid glob",
            "put shared resources in `exclusive`",
            "`files` entry \"src/../etc/**\" must be a relative path",
        ] {
            assert!(bad.content.contains(want), "missing {want:?} in {}", bad.content);
        }
        let many = vec!["docs/a.md"; MAX_LIST + 1];
        let too_many =
            AddTasks.call(&kit.ctx, &caller(), "e5", &with_lease("m", json!({"reads": many, "exclusive": many}))).await;
        assert!(too_many.is_error && too_many.content.contains("`reads` has 65 entries"), "{}", too_many.content);
        assert!(too_many.content.contains("`exclusive` has 65 entries"), "{}", too_many.content);
    }

    #[tokio::test]
    async fn planner_packet_shows_leases_actual_files_blockers_and_updates_after_narrow() {
        let kit = Kit::new().await;
        kit.add_agent("builder-01").await;
        let holder = NewTask {
            key: "holder".into(),
            cluster: "core".into(),
            title: "Holder".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData {
                done_test: "pytest".into(),
                files: vec!["docs/research/**".into()],
                ..TaskData::default()
            },
        };
        let ready = NewTask {
            key: "narrow".into(),
            cluster: "core".into(),
            title: "Narrow".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData {
                done_test: "pytest".into(),
                files: vec!["docs/research/topic-a.md".into()],
                reads: vec!["docs/spec.md".into()],
                exclusive: vec!["resource:db".into()],
                actual_files: vec!["docs/research/topic-a.md".into(), "docs/extra.md".into()],
                base_sha: "1a2b3c4d5e6f".into(),
                lease_rev: 2,
                ..TaskData::default()
            },
        };
        let ids = kit.ctx.store.add_tasks(kit.ctx.run_id, vec![holder, ready]).await.unwrap().unwrap();
        let holder_row = kit.ctx.store.task(&ids[0]).await.unwrap().unwrap();
        assert!(kit.ctx.store.claim_task(&ids[0], "builder-01", holder_row.data).await.unwrap());

        let tools = read_tools(Arc::new(Reader::default()));
        let shown = packet(&kit.ctx, &tools, "why", &HashSet::new()).await.unwrap();
        assert!(shown.contains("## Lease model"), "{shown}");
        assert!(shown.contains("The run policy is `legacy`"), "{shown}");
        assert!(shown.contains("; lease serial"), "{shown}");
        assert!(shown.contains("writes \"docs/research/**\""), "{shown}");
        assert!(shown.contains("writes \"docs/research/topic-a.md\""), "{shown}");
        assert!(shown.contains("exclusive \"resource:db\""), "{shown}");
        assert!(shown.contains("reads \"docs/spec.md\""), "{shown}");
        assert!(shown.contains("changed \"docs/research/topic-a.md\", \"docs/extra.md\""), "{shown}");
        assert!(shown.contains("undeclared \"docs/extra.md\""), "{shown}");
        assert!(shown.contains("base 1a2b3c4"), "{shown}");
        assert!(shown.contains("lease_rev 2"), "{shown}");
        assert!(shown.contains("; blocked by T-001 on \"docs/research/**\""), "{shown}");

        let before = crate::run::dispatch::analyze_blockers(
            &kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap(),
            &kit.ctx.store.agents(kit.ctx.run_id).await.unwrap(),
            &["w-1".to_owned()].into(),
            &HashSet::new(),
            &HashSet::new(),
            LeasePolicy::Legacy,
        );
        assert_eq!(before.lease_blocked, 1, "{}", before.compact());

        // Narrowing the holder unblocks the ready task and updates the next packet.
        let r = NarrowLease
            .call(
                &kit.ctx,
                &caller(),
                "n1",
                &json!({"task": "T-001", "lease_rev": 0, "files": ["docs/research/topic-b.md"]}),
            )
            .await;
        assert!(!r.is_error, "{}", r.content);
        let after = crate::run::dispatch::analyze_blockers(
            &kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap(),
            &kit.ctx.store.agents(kit.ctx.run_id).await.unwrap(),
            &["w-1".to_owned()].into(),
            &HashSet::new(),
            &HashSet::new(),
            LeasePolicy::Legacy,
        );
        assert_eq!(after.lease_blocked, 0, "{}", after.compact());
        let shown = packet(&kit.ctx, &tools, "why", &HashSet::new()).await.unwrap();
        assert!(!shown.contains("blocked by T-001"), "{shown}");
        assert!(shown.contains("writes \"docs/research/topic-b.md\""), "{shown}");

        // Under the optimistic policy an overlapping writer is reported as merge risk, not blocked.
        let optimistic = with_policy(&kit.ctx, LeasePolicy::Optimistic);
        let mut rows = kit.ctx.store.tasks(optimistic.run_id).await.unwrap();
        for t in &mut rows {
            t.data.lease_mode = LeaseMode::Optimistic;
            if t.id == "T-001" {
                t.data.files = vec!["docs/**".into()];
            } else {
                t.data.files = vec!["docs/a.md".into()];
            }
            kit.ctx.store.set_task_data(&t.id, &t.data).await.unwrap();
        }
        let shown = packet(&optimistic, &tools, "why", &HashSet::new()).await.unwrap();
        assert!(shown.contains("optimistic"), "{shown}");
        assert!(shown.contains("; merge risk with T-001 on \"docs/**\""), "{shown}");
        assert!(shown.contains("write intent"), "{shown}");
    }

    fn caller_of(agent: &str, session: u32) -> Caller {
        Caller { agent: agent.into(), session, role: Role::Planner, task: None }
    }

    async fn with_request(kit: &Kit, agent: &str, session: u32, req: &PlanRequest) {
        kit.ctx.store.set_meta(&request_key(agent, session), &req.encode()).await.unwrap();
    }

    /// A task with a distinct done_test/files pair so batches do not trip the duplicate rule.
    fn distinct_task(key: &str, deps: &[&str]) -> Value {
        let mut t = task(key, deps);
        t["done_test"] = json!(format!("python3 -m unittest tests.test_{key}"));
        t["files"] = json!([format!("src/{key}.py")]);
        t
    }

    #[tokio::test]
    async fn fill_request_defaults_to_improve_enforces_budget_and_refuses_replaces_and_unblock() {
        let limits = FlowLimits::default();
        let now = 1_000_000;
        // Fill with max 2 tasks, max 1 non-improve: omitted priorities default to improve.
        let kit = Kit::new().await;
        let req = PlanRequest::fill("core", "the core cluster is idle", 2, 1, &limits, now);
        with_request(&kit, PLANNER, 1, &req).await;
        let c = caller_of(PLANNER, 1);
        let r = AddTasks
            .call(&kit.ctx, &c, "f.1", &json!({"tasks": [distinct_task("a", &[]), distinct_task("b", &[])]}))
            .await;
        assert!(!r.is_error, "{}", r.content);
        let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        assert_eq!(tasks.iter().map(|t| t.priority.as_str()).collect::<Vec<_>>(), ["improve", "improve"]);
        let r = AddTasks.call(&kit.ctx, &c, "f.2", &json!({"tasks": [distinct_task("c", &[])]})).await;
        assert!(r.is_error && r.content.contains("at most 2 task(s) in this session"), "{}", r.content);
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 2, "nothing past the quota was added");
        let r =
            AddTasks.call(&kit.ctx, &c, "f.3", &json!({"replaces": "T-001", "tasks": [distinct_task("d", &[])]})).await;
        assert!(r.is_error && r.content.contains("only allowed for a Split or Reissue request"), "{}", r.content);

        // Non-improve quota: 1 path/normal per Fill, defaulting to improve.
        let kit = Kit::new().await;
        let req = PlanRequest::fill("core", "fill", 4, 1, &limits, now);
        with_request(&kit, PLANNER, 1, &req).await;
        let c = caller_of(PLANNER, 1);
        let mut p = distinct_task("p", &[]);
        p["priority"] = json!("path");
        let mut n = distinct_task("n", &[]);
        n["priority"] = json!("normal");
        let r = AddTasks.call(&kit.ctx, &c, "q.1", &json!({"tasks": [p, n]})).await;
        assert!(r.is_error && r.content.contains("at most 1 non-improve"), "{}", r.content);
        assert!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().is_empty(), "the whole batch was refused");
        let mut p = distinct_task("p", &[]);
        p["priority"] = json!("path");
        let imp = distinct_task("imp", &[]);
        let r = AddTasks.call(&kit.ctx, &c, "q.2", &json!({"tasks": [p, imp]})).await;
        assert!(!r.is_error, "{}", r.content);
        let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        assert_eq!(tasks.iter().map(|t| t.priority.as_str()).collect::<Vec<_>>(), ["path", "improve"]);

        // Unblock refuses every add_tasks call.
        let kit = Kit::new().await;
        let req = PlanRequest::unblock("core", "narrow T-001", &limits, now);
        with_request(&kit, PLANNER, 1, &req).await;
        let r =
            AddTasks.call(&kit.ctx, &caller_of(PLANNER, 1), "u.1", &json!({"tasks": [distinct_task("a", &[])]})).await;
        assert!(
            r.is_error && r.content.contains("Unblock request") && r.content.contains("`add_tasks` is not allowed"),
            "{}",
            r.content
        );
        assert!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn split_request_allows_only_its_target() {
        let kit = Kit::new().await;
        let big = kit.add_task("Big task").await;
        let req = PlanRequest::split(&big, "split it");
        with_request(&kit, PLANNER, 1, &req).await;
        let c = caller_of(PLANNER, 1);
        let other = kit.add_task("Other task").await;
        let pieces = json!({"replaces": other, "tasks": [distinct_task("a", &[])]});
        let r = AddTasks.call(&kit.ctx, &c, "s.1", &pieces).await;
        assert!(r.is_error && r.content.contains(&format!("`replaces` must be `{big}`")), "{}", r.content);
        let missing = json!({"tasks": [distinct_task("a", &[])]});
        let r = AddTasks.call(&kit.ctx, &c, "s.2", &missing).await;
        assert!(r.is_error && r.content.contains(&format!("pass `replaces` = \"{big}\"")), "{}", r.content);
        let ok = json!({"replaces": big, "tasks": [task("a", &[]), task("b", &["a"])]});
        let r = AddTasks.call(&kit.ctx, &c, "s.3", &ok).await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(kit.ctx.store.task(&big).await.unwrap().unwrap().state, TaskState::Replaced);
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 4, "big, other and two pieces");
    }

    #[tokio::test]
    async fn canonical_title_and_done_test_files_dedup() {
        assert_eq!(canonical_title("  Pytest-Cleanup!  "), "pytest cleanup");
        assert_eq!(canonical_title("pytest_cleanup"), "pytest cleanup");
        let kit = Kit::new().await;
        let c = caller();
        let mut first = task("first", &[]);
        first["title"] = json!("Pytest cleanup");
        first["done_test"] = json!("python3 -m unittest tests.test_a");
        first["files"] = json!(["src/a.py"]);
        let r = AddTasks.call(&kit.ctx, &c, "d.1", &json!({"tasks": [first]})).await;
        assert!(!r.is_error, "{}", r.content);
        let id = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap()[0].id.clone();

        // Punctuation/case variant title is a duplicate.
        let mut punct = task("punct", &[]);
        punct["title"] = json!("pytest-cleanup!");
        punct["done_test"] = json!("python3 -m unittest tests.test_b");
        punct["files"] = json!(["src/b.py"]);
        let r = AddTasks.call(&kit.ctx, &c, "d.2", &json!({"tasks": [punct]})).await;
        assert!(r.is_error && r.content.contains(&format!("title duplicates existing {id}")), "{}", r.content);

        // A different title with the same done_test (whitespace-normalized) and overlapping files
        // is refused and names the conflicting task.
        let mut same = task("same", &[]);
        same["title"] = json!("Clean up the test suite");
        same["done_test"] = json!("python3   -m unittest tests.test_a ");
        same["files"] = json!(["src/a.py"]);
        let r = AddTasks.call(&kit.ctx, &c, "d.3", &json!({"tasks": [same]})).await;
        assert!(
            r.is_error
                && r.content.contains(&format!("`done_test` and `files` duplicate existing {id}"))
                && r.content.contains("state ready")
                && r.content.contains("cluster `core`")
                && r.content.contains("src/a.py"),
            "{}",
            r.content
        );

        // Declaring a dependency on the holder makes sequential work on the same files legitimate.
        let mut after = task("after", &[id.as_str()]);
        after["title"] = json!("Extend the cleaned tests");
        after["done_test"] = json!("python3 -m unittest tests.test_a");
        after["files"] = json!(["src/a.py"]);
        let r = AddTasks.call(&kit.ctx, &c, "d.4", &json!({"tasks": [after]})).await;
        assert!(!r.is_error, "{}", r.content);

        // Disjoint files with the same done_test are allowed.
        let mut disjoint = task("disjoint", &[]);
        disjoint["title"] = json!("Run the suite from another file");
        disjoint["done_test"] = json!("python3 -m unittest tests.test_a");
        disjoint["files"] = json!(["src/c.py"]);
        let r = AddTasks.call(&kit.ctx, &c, "d.5", &json!({"tasks": [disjoint]})).await;
        assert!(!r.is_error, "{}", r.content);

        // A different command spelling for the same test target and overlapping files is a
        // duplicate too (dotted module vs file path).
        let mut spelled = task("spelled", &[]);
        spelled["title"] = json!("Same test, other spelling");
        spelled["done_test"] = json!("python3 tests/test_a.py");
        spelled["files"] = json!(["src/a.py", "tests/test_a.py"]);
        let r = AddTasks.call(&kit.ctx, &c, "d.5b", &json!({"tasks": [spelled]})).await;
        assert!(r.is_error && r.content.contains("`done_test` and `files` duplicate existing"), "{}", r.content);

        // Independent duplicate done_test+files within one batch is refused.
        let kit = Kit::new().await;
        let pair = |key: &str, title: &str| {
            let mut t = task(key, &[]);
            t["title"] = json!(title);
            t["done_test"] = json!("python3 -m unittest tests.test_shared");
            t["files"] = json!(["src/shared.py"]);
            t
        };
        let r = AddTasks
            .call(
                &kit.ctx,
                &c,
                "d.6",
                &json!({"tasks": [pair("a", "Clean shared tests"), pair("b", "Tidy shared tests")]}),
            )
            .await;
        assert!(
            r.is_error && r.content.contains("`done_test` and `files` duplicate task `a` in this call"),
            "{}",
            r.content
        );
    }

    #[tokio::test]
    async fn store_admission_enforces_gate_wip_cluster_wip_and_born_blocked_atomically() {
        let c = caller();
        // Gate WIP cap = wip_limit (3) + ready_headroom (1) = 4 ready build tasks.
        let of_three = |mut kit: Kit| {
            let mut settings = (*kit.ctx.settings).clone();
            settings.flow.gate_wip_limit = 3;
            kit.ctx.settings = Arc::new(settings);
            kit
        };
        let kit = of_three(Kit::new().await);
        let batch = |n: usize, prefix: &str| -> Value {
            let tasks: Vec<Value> = (0..n).map(|i| distinct_task(&format!("{prefix}{i}"), &[])).collect();
            json!({"tasks": tasks})
        };
        let r = AddTasks.call(&kit.ctx, &c, "g.1", &batch(4, "a")).await;
        assert!(!r.is_error, "{}", r.content);
        let r = AddTasks.call(&kit.ctx, &c, "g.2", &batch(1, "z")).await;
        assert!(
            r.is_error
                && r.content.contains("gate WIP is full")
                && r.content.contains("the cap is 4 and 0 slot(s) remain"),
            "{}",
            r.content
        );
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 4, "the refused batch added nothing");

        // Per-cluster WIP cap: 1 configured agent * 2 = 2 tasks.
        let kit = Kit::new().await;
        let mut settings = (*kit.ctx.settings).clone();
        settings.clusters[0].agents = 1;
        let capped = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
        let r = AddTasks.call(&capped, &c, "c.1", &batch(2, "a")).await;
        assert!(!r.is_error, "{}", r.content);
        let r = AddTasks.call(&capped, &c, "c.2", &batch(1, "z")).await;
        assert!(
            r.is_error
                && r.content.contains("cluster `core` is at its WIP cap")
                && r.content.contains("the cap is 2 and 0 slot(s) remain"),
            "{}",
            r.content
        );
        assert_eq!(capped.store.tasks(capped.run_id).await.unwrap().len(), 2);

        // Born-blocked rule: a ready task whose hard lease overlaps a Running holder is refused
        // with the holder's id/state/cluster/lease; declaring a dependency makes it wait.
        let kit = Kit::new().await;
        kit.add_agent("builder-01").await;
        let holder = kit.add_task("Holder").await;
        let row = kit.ctx.store.task(&holder).await.unwrap().unwrap();
        assert!(kit.ctx.store.claim_task(&holder, "builder-01", row.data).await.unwrap());
        assert_eq!(kit.ctx.store.task(&holder).await.unwrap().unwrap().state, TaskState::Running);
        let mut blocked = distinct_task("blocked", &[]);
        blocked["title"] = json!("Touches the same files");
        blocked["files"] = json!(["src/**"]);
        blocked["done_test"] = json!("python3 -m unittest tests.test_block");
        let r = AddTasks.call(&kit.ctx, &c, "b.1", &json!({"tasks": [blocked]})).await;
        assert!(
            r.is_error
                && r.content.contains(&format!("would start lease-blocked by {holder}"))
                && r.content.contains("running")
                && r.content.contains("cluster `core`")
                && r.content.contains("src/**")
                && r.content.contains("dependency"),
            "{}",
            r.content
        );
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1);
        let mut waiting = distinct_task("waiting", &[holder.as_str()]);
        waiting["title"] = json!("Touches the same files after");
        waiting["files"] = json!(["src/**"]);
        waiting["done_test"] = json!("python3 -m unittest tests.test_waiting");
        let r = AddTasks.call(&kit.ctx, &c, "b.2", &json!({"tasks": [waiting]})).await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().last().unwrap().state, TaskState::Waiting);

        // Under optimistic leases, overlapping write intent is allowed (no hard scope).
        let optimistic = with_policy(&kit.ctx, LeasePolicy::Optimistic);
        let mut overlap = distinct_task("overlap", &[]);
        overlap["title"] = json!("Optimistic overlap");
        overlap["files"] = json!(["src/overlap.rs"]);
        overlap["done_test"] = json!("python3 -m unittest tests.test_overlap");
        let r = AddTasks.call(&optimistic, &c, "b.3", &json!({"tasks": [overlap]})).await;
        assert!(!r.is_error, "{}", r.content);

        // Two concurrent batches cannot both pass the same cap: SQLite serializes the transaction.
        let kit = of_three(Kit::new().await);
        let (a, b) = (caller_of(PLANNER, 1), caller_of(PLANNER, 2));
        let (pa, pb) = (batch(3, "p"), batch(3, "q"));
        let (first, second) =
            tokio::join!(AddTasks.call(&kit.ctx, &a, "x.1", &pa), AddTasks.call(&kit.ctx, &b, "x.2", &pb));
        let failures = [&first, &second].into_iter().filter(|r| r.is_error).count();
        assert_eq!(failures, 1, "one concurrent batch wins and the other is refused: {first:?} {second:?}");
        let refused = if first.is_error { first } else { second };
        assert!(refused.content.contains("gate WIP is full"), "{}", refused.content);
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 3, "only the winning batch was added");
    }

    #[test]
    fn what_a_done_test_runs_is_read_from_its_command() {
        let names = |cmd: &str| needed_tests(cmd).into_iter().map(|(name, _)| name).collect::<Vec<_>>();
        assert_eq!(
            names("python3 -m unittest tests.test_a.SomeCase tests.test_b -v && sh ./ci.sh"),
            ["ci.sh", "tests.test_a.SomeCase", "tests.test_b"]
        );
        assert_eq!(
            names("python3 -m unittest -v -k one.two tests.test_a; python3 -m unittest b.test_c"),
            ["b.test_c", "tests.test_a"]
        );
        // As it is written: `FooTest.java` and `footest.java` are two files.
        assert_eq!(names("java -cp out ./src/FooTest.java"), ["src/FooTest.java"]);
        for none in [
            "python3 -m unittest discover -s tests -p 'test_*.py'",
            "python3 -m unittest",
            "cargo test -p a.b",
            "go test ./...",
            "cd panel && python3 -m unittest tests.test_a",
            "PYTHONPATH=lib python3 -m unittest tests.test_a",
            "python3 -c 'import tests.test_a, sys; sys.exit(1)'",
            "node ../other/x.test.js",
        ] {
            assert_eq!(names(none), Vec::<String>::new(), "{none}");
        }
        let files = needed_tests("python3 -m unittest tests.test_a.SomeCase").remove(0).1;
        assert_eq!(
            files,
            ["tests.py", "tests/test_a.py", "tests/test_a/SomeCase.py", "tests/test_a/SomeCase/__init__.py"]
        );
    }

    #[tokio::test]
    async fn a_done_test_whose_file_nobody_makes_is_refused() {
        let kit = Kit::new().await;
        let c = caller();
        let task = |key: &str, done_test: &str, files: Value, reads: Value, deps: Value| -> Value {
            json!({
                "key": key, "title": format!("Work on the {key} part"), "description": "Do it.", "kind": "build",
                "cluster": "core", "done_test": done_test, "files": files, "reads": reads, "deps": deps
            })
        };
        let add = async |id: &str, tasks: Vec<Value>| AddTasks.call(&kit.ctx, &c, id, &json!({"tasks": tasks})).await;
        // A new project has no main yet: there is nothing to look a file up in.
        let r = add(
            "n.0",
            vec![task("first", "python3 -m unittest tests.test_new", json!(["a.sh"]), json!([]), json!([]))],
        )
        .await;
        assert!(!r.is_error, "{}", r.content);

        let git = crate::run::tools::testgit::TestGit::new(&kit).await;
        git.land("tests/test_there.py", "x = 1\n").await;
        git.land("spec/FooTest.java", "class FooTest {}\n").await;
        let missing = "main does not have";
        // Named as a module, and as a file the task may only read.
        for (n, (done_test, reads)) in [
            ("python3 -m unittest tests.test_gone.SomeCase && sh ./ci.sh", json!(["ci.sh"])),
            ("python3 tests/test_gone.py", json!(["tests/**"])),
        ]
        .into_iter()
        .enumerate()
        {
            let key = format!("gone{n}");
            let r = add(&format!("g.{n}"), vec![task(&key, done_test, json!(["ci.sh"]), reads, json!([]))]).await;
            assert!(r.is_error && r.content.contains(missing) && r.content.contains("test_gone"), "{}", r.content);
            assert!(r.content.contains(&format!("Work on the {key} part")), "{}", r.content);
        }
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1, "a refused call adds nothing");

        // On main, in the task's own files, or in those of a task it depends on: fine.
        let r = add(
            "ok",
            vec![
                task("there", "python3 -m unittest tests.test_there.SomeCase", json!(["b.sh"]), json!([]), json!([])),
                task(
                    "capital",
                    "java spec/FooTest.java",
                    json!(["src/Foo.java"]),
                    json!(["spec/FooTest.java"]),
                    json!([]),
                ),
                task(
                    "maker",
                    "python3 -m unittest tests.test_made",
                    json!(["tests/test_made.py"]),
                    json!([]),
                    json!([]),
                ),
                task("user", "python3 -m unittest tests.test_made.Other", json!(["c.sh"]), json!([]), json!(["maker"])),
            ],
        )
        .await;
        assert!(!r.is_error, "{}", r.content);

        // A repair is held to it too, with the dependencies the task has.
        let row = async |title: &str| {
            let all = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
            all.into_iter().find(|t| t.title == format!("Work on the {title} part")).unwrap().id
        };
        let amend = async |id: &str, change: Value| {
            let mut args = change;
            args["task"] = json!(id);
            AmendTask.call(&kit.ctx, &c, "a", &args).await
        };
        let there = row("there").await;
        let r = amend(&there, json!({"done_test": "python3 -m unittest tests.test_gone"})).await;
        assert!(r.is_error && r.content.contains(missing), "{}", r.content);
        let r =
            amend(&there, json!({"done_test": "python3 -m unittest tests.test_gone", "files": ["tests/test_g*.py"]}))
                .await;
        assert!(!r.is_error, "{}", r.content);
        let r = amend(&row("user").await, json!({"done_test": "python3 -m unittest tests.test_made.More"})).await;
        assert!(!r.is_error, "{}", r.content);
    }

    #[tokio::test]
    async fn add_tasks_validates_normalizes_and_rejects_bad_done_tests_and_placeholders() {
        let kit = Kit::new().await;
        let c = caller();
        let with = |key: &str, title: &str, done_test: &str, files: Value| -> Value {
            json!({"tasks": [{
                "key": key, "title": title, "description": "Do it.", "kind": "build", "cluster": "core",
                "done_test": done_test, "files": files
            }]})
        };
        let accept = Kit::new().await;
        let r = AddTasks
            .call(
                &accept.ctx,
                &c,
                "v.1",
                &with("p", "Pytest task", "python -m pytest tests/test_a.py", json!(["src/a.py", "tests/test_a.py"])),
            )
            .await;
        assert!(!r.is_error, "pytest is available on workers: {}", r.content);
        for (i, bad) in
            ["true", "echo ok", "python3 -c \"import sys; sys.exit(0)\"", "test 1 -eq 1"].into_iter().enumerate()
        {
            let r = AddTasks
                .call(&kit.ctx, &c, &format!("v.bad{i}"), &with("b", &format!("Bad {i}"), bad, json!(["src/b.py"])))
                .await;
            assert!(r.is_error, "{bad:?} accepted: {}", r.content);
            assert!(
                r.content.contains("placeholder") || r.content.contains("no test") || r.content.contains("always-pass"),
                "{bad:?}: {}",
                r.content
            );
        }
        // Bare `python` is normalized to `python3` and the answer records it.
        let r = AddTasks
            .call(
                &kit.ctx,
                &c,
                "v.ok",
                &with("ok", "Good task", "python -m unittest tests.test_a", json!(["src/a.py"])),
            )
            .await;
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("normalized `done_test`"), "{}", r.content);
        let tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
        assert_eq!(tasks[0].data.done_test, "python3 -m unittest tests.test_a");
        // A done-test that names a test file outside the task's lease/reads is refused.
        let r = AddTasks
            .call(
                &kit.ctx,
                &c,
                "v.path",
                &with("path", "Path task", "python3 tests/test_hidden.py", json!(["src/a.py"])),
            )
            .await;
        assert!(r.is_error && r.content.contains("outside `files` and `reads`"), "{}", r.content);
        let r = AddTasks
            .call(
                &kit.ctx,
                &c,
                "v.path2",
                &with(
                    "path2",
                    "Path task covered",
                    "python3 tests/test_covered.py",
                    json!(["src/a.py", "tests/test_covered.py"]),
                ),
            )
            .await;
        assert!(!r.is_error, "{}", r.content);
        // A done-test that repeats a configured check/project test is refused.
        let mut settings = (*kit.ctx.settings).clone();
        settings.done_test = Some("cargo test".into());
        let dup_ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
        let r = AddTasks.call(&dup_ctx, &c, "v.dup", &with("dup", "Whole CI", "cargo test", json!(["src/a.py"]))).await;
        assert!(r.is_error && r.content.contains("repeats the project's done-test"), "{}", r.content);
    }

    #[tokio::test]
    async fn add_tasks_refuses_bookkeeping_packets_and_keeps_real_work() {
        let kit = Kit::new().await;
        let c = caller();
        let with = |key: &str, title: &str, description: &str, files: Value| -> Value {
            json!({"tasks": [{
                "key": key, "title": title, "description": description, "kind": "build", "cluster": "core",
                "done_test": "python3 -m unittest tests.test_packet", "files": files
            }]})
        };
        for (i, (title, description)) in [
            (
                "T-999 withdrawal record + own-file stdlib guard only",
                "Write the withdrawal record and its own-file guard test.",
            ),
            (
                "Retire T-999: fragment + own-file stdlib guard only",
                "Write ONLY docs/supersessions/fragments/T-999.md and its guard.",
            ),
            (
                "Confirm T-123 is the single owner of core/jobs.py once T-999 is retired",
                "Confirm the canonical owner and record it.",
            ),
            (
                "Write ONLY docs/supersessions/fragments/T-999.md",
                "Supersession fragment for a superseded duplicate packet, with a guard.",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let r = AddTasks
                .call(
                    &kit.ctx,
                    &c,
                    &format!("bk{i}"),
                    &with("bk", title, description, json!(["docs/verification/record.md", "tests/test_packet.py"])),
                )
                .await;
            assert!(r.is_error && r.content.contains("bookkeeping about other tasks"), "{title}: {}", r.content);
            assert!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().is_empty(), "nothing was added");
        }
        // A real product task that happens to retire code is accepted.
        let r = AddTasks
            .call(
                &kit.ctx,
                &c,
                "real",
                &with(
                    "real",
                    "Retire the legacy /v1 invoice endpoint",
                    "Remove the deprecated endpoint and update its client and tests.",
                    json!(["api/invoices.py", "tests/test_packet.py"]),
                ),
            )
            .await;
        assert!(!r.is_error, "a real retirement of product code must stay allowed: {}", r.content);
        assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_task_that_only_looks_whether_the_checks_are_clean_is_refused() {
        let docs = ["docs/verification/core.md".to_owned()];
        let guarded = [docs[0].clone(), "tests/test_core_lint_record.py".to_owned()];
        for (title, files) in [
            ("Verify core/ is ruff-clean under the pinned ruff and record the result", &guarded[..]),
            ("Verify abuse/ is ruff-clean and record the evidence in main", &[]),
            ("Verify repo-wide lint green and list any residuals", &docs),
            ("Verify `sh ./ci.sh` runs green end to end on current main", &docs),
            ("Confirm the web crate is clean under clippy", &[]),
        ] {
            assert!(only_rechecks(title, files), "{title}");
        }
        for (title, files) in [
            // Real tests: they write the test.
            ("Verify the status light is green when the service is up", &guarded[1..]),
            ("Verify the parser is clean of unsafe input with fuzz tests", &guarded[1..]),
            ("Check the clean-up job drops expired sessions", &guarded[1..]),
            // Real fixes and docs.
            ("Fix the ruff findings in core/ and verify it is clean", &docs),
            ("Make lint green for site/: fix all findings", &docs),
            ("Verify the backup restores on a new host and record the result", &docs),
            ("ADR-0003: verify the sources for the database choice", &docs),
            ("Runner detection core with evidence and unit tests", &guarded[1..]),
            ("Research: evidence records and retention for abuse cases", &[]),
        ] {
            assert!(!only_rechecks(title, files), "{title}");
        }

        let kit = Kit::new().await;
        let packet = |title: &str| {
            json!({"tasks": [{
                "key": "k", "title": title, "description": "Run the linter and write down what it says.",
                "kind": "build", "cluster": "core", "done_test": "python3 -m unittest tests.test_packet",
                "files": ["docs/verification/core.md", "tests/test_packet.py"]
            }]})
        };
        let refused = packet("Verify core/ is ruff-clean and record the evidence");
        let r = AddTasks.call(&kit.ctx, &caller(), "a", &refused).await;
        assert!(r.is_error && r.content.contains("the gate says that on every merge"), "{}", r.content);
        let real = packet("Verify the backup restores on a new host and record the result");
        let r = AddTasks.call(&kit.ctx, &caller(), "b", &real).await;
        assert!(!r.is_error, "{}", r.content);
    }

    #[tokio::test]
    async fn reissue_request_supports_multi_target_replace_and_amend_task_repairs_paused_packets() {
        let kit = Kit::new().await;
        let c = caller();
        let a = kit.add_task("Alpha").await;
        let b = kit.add_task("Beta").await;
        let g = kit.add_task("Gamma").await;
        let req = PlanRequest::reissue(&[a.as_str(), g.as_str()], "repair the paused work");
        with_request(&kit, PLANNER, 1, &req).await;

        // amend_task repairs a task in place, normalizing python and resetting a paused state.
        kit.ctx.store.set_task_state(&a, TaskState::Paused, None).await.unwrap();
        let amend = json!({
            "task": a, "done_test": "python -m unittest tests.test_a", "files": ["src/a.py"],
            "description": "Repaired work", "requeue": true
        });
        let r = AmendTask.call(&kit.ctx, &c, "a.1", &amend).await;
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("normalized `done_test`"), "{}", r.content);
        let amended = kit.ctx.store.task(&a).await.unwrap().unwrap();
        assert_eq!(amended.state, TaskState::Ready);
        assert_eq!(amended.data.done_test, "python3 -m unittest tests.test_a");
        assert_eq!(amended.data.description, "Repaired work");
        assert_eq!(amended.data.lease_rev, 1, "a lease change bumps lease_rev");

        // amend_task is refused for a task outside the Reissue request or in a running state.
        let out = AmendTask.call(&kit.ctx, &c, "a.2", &json!({"task": b, "description": "nope"})).await;
        assert!(out.is_error && out.content.contains("cannot amend"), "{}", out.content);
        kit.ctx.store.set_task_state(&a, TaskState::Running, Some(Some("builder-01"))).await.unwrap();
        let running = AmendTask.call(&kit.ctx, &c, "a.3", &json!({"task": a, "description": "stale"})).await;
        assert!(
            running.is_error && running.content.contains("only ready, waiting, sent-back or paused"),
            "{}",
            running.content
        );
        kit.ctx.store.set_task_state(&a, TaskState::Ready, Some(None)).await.unwrap();

        // add_tasks with `replaces` as an array replaces both targets atomically and records lineage.
        kit.ctx.store.set_task_state(&g, TaskState::Paused, None).await.unwrap();
        let args = json!({
            "replaces": [a, g],
            "tasks": [
                {"key": "a2", "title": "Alpha repaired", "description": "do alpha", "kind": "build", "cluster": "core",
                 "done_test": "python3 -m unittest tests.test_alpha", "files": ["src/alpha.py"]},
                {"key": "g2", "title": "Gamma repaired", "description": "do gamma", "kind": "build", "cluster": "core",
                 "done_test": "python3 -m unittest tests.test_gamma", "files": ["src/gamma.py"]}
            ]
        });
        let r = AddTasks.call(&kit.ctx, &c, "a.5", &args).await;
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains(&format!("They replace {a}, {g}")), "{}", r.content);
        for old in [&a, &g] {
            let row = kit.ctx.store.task(old).await.unwrap().unwrap();
            assert_eq!(row.state, TaskState::Replaced, "{old}");
            assert_eq!(row.data.replaced_by.len(), 2);
        }
        // A Reissue request cannot replace a task outside its target list.
        let req2 = PlanRequest::reissue(&[a.as_str()], "only alpha");
        with_request(&kit, PLANNER, 2, &req2).await;
        let c2 = caller_of(PLANNER, 2);
        let out = AddTasks
            .call(
                &kit.ctx,
                &c2,
                "a.6",
                &json!({"replaces": g, "tasks": [
                    {"key": "x", "title": "X", "description": "d", "kind": "build", "cluster": "core",
                     "done_test": "python3 -m unittest tests.test_x", "files": ["src/x.py"]}
                ]}),
            )
            .await;
        assert!(out.is_error && out.content.contains("cannot include"), "{}", out.content);
    }

    #[tokio::test]
    async fn planner_admission_admits_research_and_over_cap_repairs_while_gate_is_full() {
        let kit = Kit::new().await;
        let mut settings = (*kit.ctx.settings).clone();
        settings.clusters[0].agents = 20;
        settings.flow.gate_wip_limit = 3;
        let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
        let c = caller();
        let batch = |n: usize, prefix: &str| -> Value {
            let tasks: Vec<Value> = (0..n).map(|i| distinct_task(&format!("{prefix}{i}"), &[])).collect();
            json!({"tasks": tasks})
        };
        // wip_limit 3 + ready_headroom 1 = 4; repair headroom max(2, 1) = 2.
        let r = AddTasks.call(&ctx, &c, "ad.1", &batch(4, "a")).await;
        assert!(!r.is_error, "{}", r.content);
        // The gate is full, but a research-only batch is admitted.
        let research = json!({"tasks": [{"key": "r", "title": "Research gap", "description": "read", "kind": "research",
            "cluster": "study"}]});
        let r = AddTasks.call(&ctx, &c, "ad.2", &research).await;
        assert!(!r.is_error, "{}", r.content);
        // Splitting a paused task 1->2 consumes repair headroom: 3 ready remain, 2 new pieces
        // free 1 -> after 5, above the normal cap 4 but within the repair cap 4 + 2 = 6.
        let paused = "T-001".to_owned();
        ctx.store.set_task_state(&paused, TaskState::Paused, None).await.unwrap();
        let split = json!({"replaces": paused, "tasks": [
            {"key": "s1", "title": "Split one", "description": "fix one", "kind": "build", "cluster": "core",
             "done_test": "python3 -m unittest tests.test_split1", "files": ["src/split1.py"]},
            {"key": "s2", "title": "Split two", "description": "fix two", "kind": "build", "cluster": "core",
             "done_test": "python3 -m unittest tests.test_split2", "files": ["src/split2.py"]}
        ]});
        let r = AddTasks.call(&ctx, &c, "ad.3", &split).await;
        assert!(!r.is_error, "repair-lane split: {}", r.content);
        assert_eq!(ctx.store.task(&paused).await.unwrap().unwrap().state, TaskState::Replaced);
        // An already over-cap graph refuses a normal add and a worsening split, but admits
        // research-only work and a net-zero replacement of a paused task.
        let raw: Vec<NewTask> = (0..5)
            .map(|i| NewTask {
                key: String::new(),
                cluster: "core".into(),
                title: format!("Raw {i}"),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData {
                    description: "raw".into(),
                    done_test: format!("python3 -m unittest tests.test_raw{i}"),
                    files: vec![format!("src/raw{i}.py")],
                    ..TaskData::default()
                },
            })
            .collect();
        let raw_ids = ctx.store.add_tasks(ctx.run_id, raw).await.unwrap().unwrap();
        let raw_paused = raw_ids[0].clone();
        ctx.store.set_task_state(&raw_paused, TaskState::Paused, None).await.unwrap();
        let normal = AddTasks.call(&ctx, &c, "ad.4", &batch(1, "over")).await;
        assert!(normal.is_error && normal.content.contains("gate WIP is full"), "{}", normal.content);
        let research_again = json!({"tasks": [{"key": "r2", "title": "Research more", "description": "read", "kind": "research",
            "cluster": "study"}]});
        let r = AddTasks.call(&ctx, &c, "ad.5", &research_again).await;
        assert!(!r.is_error, "research over cap: {}", r.content);
        let replace = json!({"replaces": raw_paused, "tasks": [
            {"key": "rep", "title": "Replacement one", "description": "fix", "kind": "build", "cluster": "core",
             "done_test": "python3 -m unittest tests.test_rep", "files": ["src/rep.py"]}
        ]});
        let r = AddTasks.call(&ctx, &c, "ad.6", &replace).await;
        assert!(!r.is_error, "net-zero replacement over cap: {}", r.content);
        assert_eq!(ctx.store.task(&raw_paused).await.unwrap().unwrap().state, TaskState::Replaced);
    }

    #[tokio::test]
    async fn the_plan_master_gets_the_whole_brief_and_not_its_beginning_alone() {
        let kit = Kit::new().await;
        let text = format!("# Tables\n\n{}\nNever take a version from NVD.\n", "One product per folder.\n".repeat(90));
        let mut settings = (*kit.ctx.settings).clone();
        settings.goal = crate::brief::goal(&text);
        let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
        let tools = read_tools(Arc::new(Reader::default()));
        let keep = async |text: String| {
            let brief = crate::brief::Brief { text, ..crate::brief::Brief::default() };
            crate::brief::keep(&ctx.store, &ctx.settings.project, brief).await.unwrap();
            packet(&ctx, &tools, "why", &HashSet::new()).await.unwrap()
        };
        let shown = keep(text.clone()).await;
        assert!(shown.contains("Never take a version from NVD.") && !shown.contains("begins so"), "{shown}");
        assert!(!shown.contains("## Goal"), "it is where the brief begins");
        let long = keep(format!("{text}{}The end.\n", "And more of it.\n".repeat(3_000))).await;
        assert!(long.contains("Read the rest in BRIEF.md.") && !long.contains("The end."));
        assert!(keep("Another brief.\n".into()).await.contains("## Goal"), "the owner wrote a goal of their own");
    }

    #[tokio::test]
    async fn packet_shows_flow_summary_budget_and_open_tasks() {
        let kit = Kit::new().await;
        kit.add_agent("builder-01").await;
        let closed = kit.add_task("Closed task").await;
        kit.ctx.store.set_task_state(&closed, TaskState::Merged, None).await.unwrap();
        let gated = kit.add_task("Gated task").await;
        kit.ctx.store.set_task_state(&gated, TaskState::Gate, None).await.unwrap();
        let _ready = kit.add_task("Ready task").await;
        let tools = read_tools(Arc::new(Reader::default()));
        let limits = FlowLimits::default();
        let req = PlanRequest::fill("core", "the core cluster is idle", 4, 2, &limits, 1_000_000);
        let shown = packet_for(&kit.ctx, &tools, &req, &HashSet::new()).await.unwrap();
        assert!(shown.contains("## Flow now"), "{shown}");
        assert!(shown.contains("Gate: queue") && shown.contains("gate WIP"), "{shown}");
        assert!(shown.contains("`core` (builder): idle"), "{shown}");
        assert!(shown.contains("gate 1"), "{shown}");
        assert!(shown.contains("Structured plan request: Fill for cluster `core`"), "{shown}");
        assert!(shown.contains("at most 4 task(s)") && shown.contains("at most 2 of them"), "{shown}");
        assert!(shown.contains("Gated task") && shown.contains("Ready task"), "open tasks listed:\n{shown}");
        assert!(shown.contains("## Merged so far\n\n- T-001 (core) \"Closed task\"\n"), "{shown}");
        let open = shown.split("## Open tasks").nth(1).unwrap();
        assert!(!open.contains("Closed task"), "a merged task is no open one:\n{shown}");
        assert!(open.contains("1 task(s) are merged and 0 replaced so far."), "{shown}");
    }

    /// Each plan read the repository again to learn what it holds, and the packet began with the
    /// reason, which is new every time, so no part of it came from the provider's cache.
    #[tokio::test]
    async fn the_packet_starts_the_same_and_lists_what_is_merged() {
        let kit = Kit::new().await;
        let done = |i: usize| {
            let (cluster, file) = if i == 7 { ("study", "notes/a.md") } else { ("core", "src/a.py") };
            let file = if i == 9 { "billing/ledger.py" } else { file };
            NewTask {
                key: format!("k{i}"),
                cluster: cluster.into(),
                title: format!("Piece {i}"),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData { files: vec![file.into()], ..TaskData::default() },
            }
        };
        let store = &kit.ctx.store;
        let ids = store.add_tasks(kit.ctx.run_id, (1..=130).map(done).collect()).await.unwrap().unwrap();
        for id in &ids {
            store.set_task_state(id, TaskState::Merged, None).await.unwrap();
        }
        let ledger =
            NewTask { data: TaskData { files: vec!["billing/**".into()], ..TaskData::default() }, ..done(131) };
        let ledger = store.add_tasks(kit.ctx.run_id, vec![ledger]).await.unwrap().unwrap().remove(0);
        let tools = read_tools(Arc::new(Reader::default()));
        let shown = async |req: PlanRequest| packet_for(&kit.ctx, &tools, &req, &HashSet::new()).await.unwrap();
        let study = shown(PlanRequest { cluster: Some("study".into()), ..PlanRequest::overseer("more notes") }).await;
        let repair = shown(PlanRequest::reissue(&[&ledger], "mend it")).await;

        let head = |p: &str| p.split("\nMerged before those").next().unwrap().to_owned();
        assert_eq!(head(&study), head(&repair), "what does not depend on the request comes first");
        let first = head(&study);
        assert!(first.contains("(core) \"Piece 61\"") && first.contains("(core) \"Piece 130\""), "{first}");
        assert!(!first.contains("\"Piece 60\""), "only the last ones: {first}");
        assert!(study.contains("(study) \"Piece 7\"") && !study.contains("\"Piece 9\""), "its cluster: {study}");
        assert!(repair.contains("(core) \"Piece 9\"") && !repair.contains("\"Piece 7\""), "its files: {repair}");

        store.set_task_state(&ledger, TaskState::Merged, None).await.unwrap();
        let next = shown(PlanRequest::overseer("again")).await;
        assert!(next.starts_with(&first), "a merge adds a line to the end of the list");
    }

    #[tokio::test]
    async fn planner_priority_lowers_fill_and_unblock_below_audits_and_masters_move_to_improve() {
        let kit = Kit::new().await;
        let models = kit.ctx.models.as_ref();
        assert_eq!(planner_priority(models, &PlanKind::Initial), Priority::Control);
        assert_eq!(planner_priority(models, &PlanKind::Split { target: "T-001".into() }), Priority::Control);
        assert_eq!(planner_priority(models, &PlanKind::Fill { cluster: "core".into() }), Priority::Improve);
        assert_eq!(planner_priority(models, &PlanKind::Unblock { cluster: "core".into() }), Priority::Improve);
        kit.models.set_spend(SpendState::Capped);
        assert_eq!(planner_priority(models, &PlanKind::Initial), Priority::Improve);
        assert_eq!(planner_priority(models, &PlanKind::Fill { cluster: "core".into() }), Priority::Improve);
    }

    fn waits(queued: Queued) -> bool {
        matches!(queued, Queued::Waiting { .. } | Queued::Joined)
    }

    #[test]
    fn plan_request_queue_coalesces_orders_and_never_drops_high_priority() {
        let limits = FlowLimits { plan_queue_max: 2, plan_max_planners: 2, ..FlowLimits::default() };
        let fill = |cluster: &str, now: i64| PlanRequest::fill(cluster, "fill", 2, 1, &limits, now);
        assert_eq!(PlanRequest::parse(&fill("core", 10).encode()), fill("core", 10));
        let plain = PlanRequest::parse("The overseer asks for a re-plan: more");
        assert_eq!(plain.kind, PlanKind::OverseerReplan);
        assert_eq!(plain.reason, "The overseer asks for a re-plan: more");

        let none = HashMap::new();
        let mut pending: Vec<PlanRequest> = Vec::new();
        assert!(waits(enqueue(&mut pending, &none, fill("a", 10), 20, &limits)));
        let newer = PlanRequest::fill("a", "newer fill", 3, 2, &limits, 30);
        assert!(waits(enqueue(&mut pending, &none, newer.clone(), 31, &limits)));
        let first_asked = PlanRequest { created_at: 10, ..newer };
        assert_eq!(pending, vec![first_asked], "a newer Fill for the same cluster takes the pending one's place");
        assert!(waits(enqueue(&mut pending, &none, fill("b", 10), 20, &limits)));
        assert!(
            !waits(enqueue(&mut pending, &none, fill("c", 10), 20, &limits)),
            "queue full: low-priority Fill dropped"
        );
        let overseer = PlanRequest::overseer("overseer replan");
        assert!(
            waits(enqueue(&mut pending, &none, overseer.clone(), 20, &limits)),
            "high-priority request is never dropped"
        );
        assert!(pending.contains(&overseer), "{pending:?}");
        assert!(pending.iter().any(|p| p.is_fill() && p.cluster_name() == Some("b")), "a low-priority fill made room");
        let split = PlanRequest::split("T-009", "split");
        assert!(waits(enqueue(&mut pending, &none, split.clone(), 20, &limits)));
        assert!(pending.contains(&split) && pending.contains(&overseer));

        // Ordering: Initial/Split/OverseerReplan > Unblock > Fill.
        let mut pending =
            vec![fill("a", 10), PlanRequest::unblock("a", "unblock", &limits, 10), split.clone(), overseer.clone()];
        let busy = HashMap::new();
        let i = pick_pending(&mut pending, &busy, 20, &limits, true).unwrap();
        let picked = pending.remove(i);
        assert!(picked.kind.rank() == 0, "high-priority first: {picked:?}");
        let i = pick_pending(&mut pending, &busy, 20, &limits, true).unwrap();
        let picked = pending.remove(i);
        assert!(picked.kind.rank() <= 1, "unblock before fill: {picked:?}");

        // With two planners one Fill runs at a time: it hides pending Fills, not Unblock.
        let mut pending = vec![fill("a", 10), PlanRequest::unblock("b", "u", &limits, 10)];
        let busy = HashMap::from([("master-plan".to_owned(), fill("x", 10))]);
        let i = pick_pending(&mut pending, &busy, 20, &limits, true).unwrap();
        assert!(pending[i].is_unblock(), "a Fill is refused while another Fill runs");
        pending.remove(i);
        assert!(pick_pending(&mut pending, &busy, 20, &limits, true).is_none(), "no second concurrent Fill");
        assert!(
            pick_pending(&mut pending, &HashMap::new(), 20, &limits, false).is_none(),
            "capped provider refuses Fill"
        );
        // A third planner lets another cluster's Fill run beside it, never the same cluster's, and
        // never on the last free planner.
        let three = FlowLimits { plan_max_planners: 3, ..limits };
        assert!(pick_pending(&mut pending, &busy, 20, &three, true).is_some_and(|i| pending[i].is_fill()));
        let same = HashMap::from([("master-plan".to_owned(), fill("a", 10))]);
        assert!(pick_pending(&mut pending, &same, 20, &three, true).is_none(), "one Fill per cluster");
        let two = HashMap::from([
            ("master-plan".to_owned(), fill("x", 10)),
            ("master-plan-2".to_owned(), PlanRequest::split("T-001", "b")),
        ]);
        assert!(pick_pending(&mut pending, &two, 20, &three, true).is_none(), "the last planner stays free");

        // Expired Fill requests are dropped; high-priority requests never expire.
        let mut pending = vec![fill("a", 10), overseer];
        let now = 10 + limits.plan_fill_expires_ms + 1;
        let i = pick_pending(&mut pending, &HashMap::new(), now, &limits, true).unwrap();
        assert_eq!(pending[i].kind, PlanKind::OverseerReplan);
        assert_eq!(pending.len(), 1, "the expired Fill was pruned");

        // Planner slot cap.
        let busy = HashMap::from([
            ("master-plan".to_owned(), PlanRequest::overseer("a")),
            ("master-plan-2".to_owned(), PlanRequest::split("T-001", "b")),
        ]);
        let mut pending = vec![PlanRequest::initial("initial")];
        assert!(pick_pending(&mut pending, &busy, 20, &limits, true).is_none(), "two planners already busy");
    }

    #[test]
    fn plan_queue_coalesces_split_and_reissue_requests_and_bounds_high_priority_overflow() {
        let limits = FlowLimits { plan_queue_max: 2, plan_max_planners: 2, ..FlowLimits::default() };
        let none = HashMap::new();
        let mut pending: Vec<PlanRequest> = Vec::new();
        assert!(waits(enqueue(&mut pending, &none, PlanRequest::split("T-001", "first split"), 10, &limits)));
        assert!(waits(enqueue(&mut pending, &none, PlanRequest::split("T-001", "second split"), 11, &limits)));
        assert_eq!(pending.len(), 1, "a split for the same target coalesces");
        assert_eq!(pending[0].reason, "first split\n\nsecond split", "and keeps both instructions");
        assert!(waits(enqueue(&mut pending, &none, PlanRequest::split("T-002", "other split"), 12, &limits)));
        assert_eq!(pending.len(), 2, "a different target is a separate request");
        // High-priority overflow is refused rather than exceeding the bound.
        assert!(!waits(enqueue(&mut pending, &none, PlanRequest::split("T-003", "third split"), 13, &limits)));
        assert_eq!(pending.len(), 2, "the queue never exceeds plan_queue_max");
        // A high-priority request still displaces a low-priority Fill when the queue is full.
        let one = FlowLimits { plan_queue_max: 1, plan_max_planners: 2, ..FlowLimits::default() };
        let mut pending = vec![PlanRequest::fill("core", "fill", 2, 1, &one, 10)];
        assert!(waits(enqueue(&mut pending, &none, PlanRequest::split("T-001", "split"), 11, &one)));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, PlanKind::Split { target: "T-001".into() });
        // Reissue coalesces per target set regardless of order.
        let mut pending: Vec<PlanRequest> = Vec::new();
        assert!(waits(enqueue(
            &mut pending,
            &none,
            PlanRequest::reissue(&["T-001", "T-002"], "repair a"),
            10,
            &limits
        )));
        assert!(waits(enqueue(
            &mut pending,
            &none,
            PlanRequest::reissue(&["T-002", "T-001"], "repair b"),
            11,
            &limits
        )));
        assert_eq!(pending.len(), 1, "the same target set coalesces");
        assert!(
            matches!(&pending[0].kind, PlanKind::Reissue { targets } if targets.iter().map(String::as_str).collect::<Vec<_>>() == ["T-001", "T-002"])
        );
        assert_eq!(PlanRequest::parse(&pending[0].encode()).kind, pending[0].kind);
        assert!(PlanRequest::parse(&PlanRequest::reissue(&["T-001"], "r").encode()).is_repair());
        assert_eq!(PlanRequest::split("T-001", "r").replace_targets(), vec!["T-001".to_owned()]);
    }
}
