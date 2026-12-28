//! The dispatcher: rules in code that give ready tasks to idle agents.
//!
//! A ready task goes to an idle agent of its cluster whose worker is online (and, with
//! sandboxes on, can run the agent's sandbox), unless the shared occupancy oracle says its lease
//! conflicts with a task that occupies one now (running, in the gate, sent back, or worked on by
//! a live session; see [`super::lease`]). Leases compare exact paths, directory prefixes and
//! glob literal prefixes by path boundary, still erring toward waiting where a wildcard is
//! uncertain. A task the gate sent back waits [`OWNER_WAIT_MS`] for the agent that owns it (not at
//! all when it is on the path and that agent works on another task), then goes to any agent of its
//! cluster, and a task a session still works on waits until that session has ended. What is
//! [`urgent`] goes first, then tasks go by priority, then age (and under the optimistic policy a task
//! that does not overlap a current writer goes first).
//!
//! A running task whose owner is paused or stopped holds no lease: its work is not going on,
//! and its owner resumes only when the lease is free again ([`lease_conflict`]). A session
//! that is still winding down keeps its task's lease through `working` until it ends.
//!
//! The dispatcher wakes on run events (tasks, plans, agents) and when workers come or go: at once
//! after a quiet time, and at most every [`GROUP`] while events keep coming. What a pass itself
//! announces starts no other pass. It also sweeps every [`SWEEP`] to carry on sessions left
//! without one (a stop, restart or lost session), and to put running tasks no agent holds back in
//! the queue, even when no event arrives. It reads open tasks only.

pub(super) mod landing;

use super::first::{urgency, urgent};
use super::flow::{FlowLimits, gate_bound};
use super::gate::GateControl;
use super::host::WorkerLink;
use super::lease::Occupancy;
pub use super::lease::{declares_lease, holds_lease, lease_conflict, occupies};
use super::plan::CONTROL_CLUSTER;
use super::supervisor::{Supervisor, SupervisorError};
use super::{RunCtx, RunEvent};
use andaime_agent::Priority;
use andaime_proto::SandboxCaps;
pub use andaime_store::lease::{leases_overlap, literal_prefix};
use andaime_store::{AgentRow, AgentState, DispatchOutcome, LeasePolicy, StoreError, TaskRow, TaskState};
use futures::StreamExt;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::{
    self,
    error::{RecvError, TryRecvError},
};

/// How often the dispatcher sweeps for agents holding a task with no live session, and for
/// running tasks no agent holds.
const SWEEP: Duration = Duration::from_secs(30);
/// The least time from one pass to the next: what happens meanwhile goes into one pass.
const GROUP: Duration = Duration::from_millis(250);
/// How long sent-back work waits for the agent that owns it before another may take it, in
/// milliseconds.
pub const OWNER_WAIT_MS: i64 = 3 * 60 * 1_000;

/// What went wrong in a dispatch pass.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Supervisor(#[from] SupervisorError),
}

/// A task's priority by its name: `control`, `path`, `normal` (the default), `improve`.
#[must_use]
pub fn priority_of(name: &str) -> Priority {
    match name.trim().to_ascii_lowercase().as_str() {
        "control" | "p0" => Priority::Control,
        "path" | "critical" | "high" | "p1" => Priority::Path,
        "improve" | "low" | "p3" => Priority::Improve,
        _ => Priority::Normal,
    }
}

/// Why a task in the ready queue cannot be dispatched now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Blocker {
    /// Its file lease overlaps a task that holds the lease now (running, in the gate or sent back).
    Lease {
        /// The task holding the overlapping lease.
        task: String,
        state: TaskState,
        owner: Option<String>,
        /// The holder's lease entries that overlap the ready task's lease; empty means any file.
        leases: Vec<String>,
    },
    /// No idle agent fits the task (there is none for its cluster, or all are busy).
    NoIdleAgent,
    /// An idle agent fits, but its worker is offline or cannot host it.
    WorkerUnavailable { workers: Vec<String> },
    /// The task's owner is paused or stopped.
    PausedOwner { agent: String, state: AgentState },
    /// A live session still works on the task, so it is not handed out again yet.
    Working,
    /// A pending split/reissue holds the task off dispatch until the replacement is accepted.
    RepairPending,
    /// The gate WIP limit defers this build task; it stays ready and holds no lease.
    GateWip { wip: u32, limit: u32 },
}

/// One ready-queue task that cannot be dispatched now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskBlocker {
    pub task: String,
    pub state: TaskState,
    pub priority: String,
    pub blocker: Blocker,
    /// When the task row last changed (usually when it entered the ready queue).
    pub since: i64,
}

/// A task whose lease blocks one or more ready-queue tasks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseHolder {
    pub task: String,
    pub state: TaskState,
    pub owner: Option<String>,
    /// How many ready-queue tasks its lease blocks now.
    pub blocked: usize,
    /// The holder's overlapping lease entries; empty means any file.
    pub leases: Vec<String>,
}

/// A runnable queue task whose writes overlap an active holder's optimistic writes, allowed to
/// run and reconciled by the merge gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RiskBlocker {
    pub task: String,
    pub holder: String,
    pub state: TaskState,
    pub scopes: Vec<String>,
}

/// A compact summary of why tasks in the ready queue cannot run: counts by reason and the
/// lease holders responsible, most-blocking first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockerSummary {
    /// Ready or sent-back tasks in the queue (including ones a live session still works on).
    pub queue: usize,
    /// Tasks that can be given to an idle online agent now.
    pub runnable: usize,
    /// Tasks that cannot run now.
    pub blocked: usize,
    pub lease_blocked: usize,
    pub no_idle_agent: usize,
    pub worker_unavailable: usize,
    pub paused_owner: usize,
    pub working: usize,
    /// Ready tasks held off dispatch for an accepted split/reissue replacement.
    pub repair_pending: usize,
    /// Ready build tasks deferred by the gate WIP limit.
    pub gate_wip: usize,
    /// Per-blocked-task details, in dispatch order (priority, then age).
    pub tasks: Vec<TaskBlocker>,
    /// Lease holders, most ready tasks blocked first, then by task id.
    pub holders: Vec<LeaseHolder>,
    /// Runnable queue tasks that overlap an active holder's optimistic writes (not blocked).
    pub merge_risk: usize,
    pub risks: Vec<RiskBlocker>,
}

impl BlockerSummary {
    /// One compact line of the counts, for logs and tests. The merge-risk suffix appears only
    /// when there is at least one, so legacy output stays byte-identical.
    #[must_use]
    pub fn compact(&self) -> String {
        let mut out = format!(
            "{} of {} ready runnable; blocked {} (lease {}, no idle agent {}, worker unavailable {}, paused owner {}, \
             working {}",
            self.runnable,
            self.queue,
            self.blocked,
            self.lease_blocked,
            self.no_idle_agent,
            self.worker_unavailable,
            self.paused_owner,
            self.working
        );
        if self.merge_risk > 0 {
            let _ = write!(out, ", merge risk {}", self.merge_risk);
        }
        if self.repair_pending > 0 {
            let _ = write!(out, ", repair pending {}", self.repair_pending);
        }
        if self.gate_wip > 0 {
            let _ = write!(out, ", gate wip {}", self.gate_wip);
        }
        out.push(')');
        out
    }
}

fn record_blocker(summary: &mut BlockerSummary, task: &TaskRow, blocker: Blocker) {
    match &blocker {
        Blocker::Lease { .. } => summary.lease_blocked += 1,
        Blocker::NoIdleAgent => summary.no_idle_agent += 1,
        Blocker::WorkerUnavailable { .. } => summary.worker_unavailable += 1,
        Blocker::PausedOwner { .. } => summary.paused_owner += 1,
        Blocker::Working => summary.working += 1,
        Blocker::RepairPending => summary.repair_pending += 1,
        Blocker::GateWip { .. } => summary.gate_wip += 1,
    }
    summary.blocked += 1;
    summary.tasks.push(TaskBlocker {
        task: task.id.clone(),
        state: task.state,
        priority: task.priority.clone(),
        blocker,
        since: task.updated_at,
    });
}

/// Classifies every task in the ready queue (ready or sent back) that cannot be dispatched
/// now, mirroring [`assign`] through the shared occupancy oracle: a task is runnable when it
/// has no hard-conflicting held lease, its owner is not paused or stopped, and an idle online
/// agent fits it. Ready tasks competing for fewer idle agents are counted as `NoIdleAgent` in
/// dispatch order. Runnable tasks that overlap an active holder's optimistic writes are
/// recorded as merge risk, never as blocked. Pure and deterministic: tasks keep queue order;
/// holders are sorted by blocked count, then task id.
#[must_use]
pub fn analyze_blockers(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    online: &HashSet<String>,
    busy: &HashSet<String>,
    working: &HashSet<String>,
    policy: LeasePolicy,
) -> BlockerSummary {
    analyze_blockers_with_limits(tasks, agents, online, busy, working, policy, &FlowLimits::default())
}

/// [`analyze_blockers`] with explicit flow limits: gate-bound build tasks past the gate WIP cap
/// are reported as [`Blocker::GateWip`] deferrals instead of consuming an idle agent.
#[must_use]
pub fn analyze_blockers_with_limits(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    online: &HashSet<String>,
    busy: &HashSet<String>,
    working: &HashSet<String>,
    policy: LeasePolicy,
    limits: &FlowLimits,
) -> BlockerSummary {
    let occ = Occupancy::of(tasks, agents, working, policy);
    let free_idle = |a: &AgentRow| a.state == AgentState::Idle && a.task_id.is_none() && !busy.contains(&a.id);
    let mut idle_online: Vec<&AgentRow> = agents
        .iter()
        .filter(|a| free_idle(a))
        .filter(|a| a.worker_id.as_ref().is_some_and(|w| online.contains(w)))
        .collect();
    let idle_offline: Vec<&AgentRow> = agents
        .iter()
        .filter(|a| free_idle(a))
        .filter(|a| !a.worker_id.as_ref().is_some_and(|w| online.contains(w)))
        .collect();
    let mut queue: Vec<&TaskRow> =
        tasks.iter().filter(|t| matches!(t.state, TaskState::Ready | TaskState::SentBack)).collect();
    queue.sort_by_key(|t| (Reverse(urgency(t)), priority_of(&t.priority), t.seq));
    let elsewhere = at_work(tasks);
    let mut summary = BlockerSummary { queue: queue.len(), ..BlockerSummary::default() };
    let mut holders: BTreeMap<String, LeaseHolder> = BTreeMap::new();
    let limit = limits.wip_limit();
    let mut gate_wip = initial_gate_wip(tasks);
    let now = andaime_store::now_ms();
    for task in queue {
        // Keep the legacy precedence: a live session, then a paused owner, then hard leases.
        if working.contains(&task.id) {
            record_blocker(&mut summary, task, Blocker::Working);
            continue;
        }
        if task.data.repair_pending {
            record_blocker(&mut summary, task, Blocker::RepairPending);
            continue;
        }
        if let Some(owner) = task.owner.as_deref()
            && !given_up_on_owner(task, now, &elsewhere)
            && let Some(agent) = agents.iter().find(|a| a.id == owner)
            && matches!(agent.state, AgentState::Paused | AgentState::Stopped)
        {
            record_blocker(&mut summary, task, Blocker::PausedOwner { agent: agent.id.clone(), state: agent.state });
            continue;
        }
        let hard = occ.blockers(task);
        if let Some(first) = hard.first() {
            for blocker in &hard {
                let entry = holders.entry(blocker.holder.id.clone()).or_insert_with(|| LeaseHolder {
                    task: blocker.holder.id.clone(),
                    state: blocker.holder.state,
                    owner: blocker.holder.owner.clone(),
                    blocked: 0,
                    leases: Vec::new(),
                });
                entry.blocked += 1;
                for lease in &blocker.scopes {
                    if !entry.leases.contains(lease) {
                        entry.leases.push(lease.clone());
                    }
                }
            }
            record_blocker(
                &mut summary,
                task,
                Blocker::Lease {
                    task: first.holder.id.clone(),
                    state: first.holder.state,
                    owner: first.holder.owner.clone(),
                    leases: first.scopes.clone(),
                },
            );
            continue;
        }
        // A new Ready build task past the gate WIP cap is deferred before consuming an agent:
        // SentBack work already counts in the gate WIP and may always go back to its owner.
        let adds_wip = task.state == TaskState::Ready && gate_bound(task);
        if adds_wip && gate_wip >= limit && !urgent(task) {
            record_blocker(&mut summary, task, Blocker::GateWip { wip: gate_wip, limit });
            continue;
        }
        let fits = |a: &AgentRow| takes(a, task, now, &elsewhere);
        if let Some(at) = position_for(&idle_online, task, now, &elsewhere) {
            idle_online.remove(at);
            if adds_wip {
                gate_wip = gate_wip.saturating_add(1);
            }
            summary.runnable += 1;
            let risks = occ.merge_risks(task);
            if !risks.is_empty() {
                summary.merge_risk += 1;
                for risk in risks {
                    summary.risks.push(RiskBlocker {
                        task: task.id.clone(),
                        holder: risk.holder.id.clone(),
                        state: risk.holder.state,
                        scopes: risk.scopes,
                    });
                }
            }
            continue;
        }
        if idle_offline.iter().any(|a| fits(a)) {
            let mut workers: Vec<String> =
                idle_offline.iter().filter(|a| fits(a)).filter_map(|a| a.worker_id.clone()).collect();
            workers.sort();
            workers.dedup();
            record_blocker(&mut summary, task, Blocker::WorkerUnavailable { workers });
        } else {
            record_blocker(&mut summary, task, Blocker::NoIdleAgent);
        }
    }
    let mut holders: Vec<LeaseHolder> = holders.into_values().collect();
    for holder in &mut holders {
        holder.leases.sort();
        holder.leases.dedup();
    }
    holders.sort_by(|a, b| b.blocked.cmp(&a.blocked).then_with(|| a.task.cmp(&b.task)));
    summary.holders = holders;
    summary
}

/// The agents at work on a task they run now.
fn at_work(tasks: &[TaskRow]) -> HashSet<&str> {
    tasks.iter().filter(|t| t.state == TaskState::Running).filter_map(|t| t.owner.as_deref()).collect()
}

/// Whether sent-back work no longer waits for its owner, which is paused, stopped, gone or busy
/// with another task: any agent of the cluster may take it then, from the pushed branch. Work on
/// the path, which other work waits for, does not wait at all for an owner in `elsewhere`, the
/// agents at work on another task: that takes many times [`OWNER_WAIT_MS`].
fn given_up_on_owner(task: &TaskRow, now: i64, elsewhere: &HashSet<&str>) -> bool {
    let busy = || task.owner.as_deref().is_some_and(|owner| elsewhere.contains(owner));
    task.state == TaskState::SentBack
        && (now.saturating_sub(task.updated_at) >= OWNER_WAIT_MS
            || (priority_of(&task.priority) <= Priority::Path && busy()))
}

/// Whether `agent` may take `task`. Sent-back work goes on with the agent that has it in its
/// checkout and its conversation, unless that agent does not come for it.
fn takes(agent: &AgentRow, task: &TaskRow, now: i64, elsewhere: &HashSet<&str>) -> bool {
    let may = agent.cluster == task.cluster && !task.data.not_by.contains(&agent.id);
    match task.owner.as_deref() {
        Some(owner) if task.state == TaskState::SentBack => {
            agent.id == owner || (may && given_up_on_owner(task, now, elsewhere))
        }
        _ => may,
    }
}

/// The idle agent to give `task` to: the owner of sent-back work when it is idle, else the first
/// that may take it, those last who already worked on it when it was held.
fn position_for(idle: &[&AgentRow], task: &TaskRow, now: i64, elsewhere: &HashSet<&str>) -> Option<usize> {
    let owner = (task.state == TaskState::SentBack).then_some(task.owner.as_deref()).flatten();
    let first = |known: bool| {
        idle.iter().position(|a| task.data.worked_by.contains(&a.id) == known && takes(a, task, now, elsewhere))
    };
    idle.iter().position(|a| owner == Some(a.id.as_str())).or_else(|| first(false)).or_else(|| first(true))
}

/// Puts the idle agents of `agents` on the least busy workers first, since [`assign`] gives a task
/// to the first that may take it. What keeps a worker busy is the agents at work on it, for its
/// `slots`; each idle one counts as if those before it on the same worker had been given work.
/// Those on a worker in `short`, whose disk is nearly full, come last.
fn least_busy_first(agents: &mut [AgentRow], slots: &HashMap<String, u32>, short: &HashSet<String>) {
    const SCALE: u64 = 1_000_000;
    let mut busy: HashMap<String, u64> = HashMap::new();
    for worker in agents.iter().filter(|a| a.task_id.is_some()).filter_map(|a| a.worker_id.as_ref()) {
        *busy.entry(worker.clone()).or_default() += 1;
    }
    let mut keyed: HashMap<String, (bool, u64)> = HashMap::new();
    for a in agents.iter().filter(|a| a.state == AgentState::Idle && a.task_id.is_none()) {
        let Some(worker) = &a.worker_id else { continue };
        let n = busy.entry(worker.clone()).or_default();
        let pressure = *n * SCALE / u64::from(slots.get(worker).copied().unwrap_or(1).max(1));
        keyed.insert(a.id.clone(), (short.contains(worker), pressure));
        *n += 1;
    }
    agents.sort_by_key(|a| keyed.get(&a.id).copied().unwrap_or_default());
}

/// Build tasks already in `Running`, `Gate` or `SentBack`: the gate WIP dispatched work adds to.
#[must_use]
pub fn initial_gate_wip(tasks: &[TaskRow]) -> u32 {
    u32::try_from(
        tasks
            .iter()
            .filter(|t| gate_bound(t) && matches!(t.state, TaskState::Running | TaskState::Gate | TaskState::SentBack))
            .count(),
    )
    .unwrap_or(u32::MAX)
}

/// One task given to one agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pick {
    pub task: String,
    pub agent: String,
    pub worker: String,
}

/// The tasks to hand out now, in order. `online` are the workers that take work; `busy` the
/// agents that run a session, and `working` the tasks those sessions are on: whatever its row
/// says, a task a session still works on is not handed out again, and holds its lease, until
/// that session has ended. What is [`urgent`] goes first. Under the optimistic policy, a task that
/// overlaps an active writer goes after equal-priority tasks that do not.
#[must_use]
pub fn assign(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    online: &HashSet<String>,
    busy: &HashSet<String>,
    working: &HashSet<String>,
    policy: LeasePolicy,
) -> Vec<Pick> {
    assign_with_limits(tasks, agents, online, busy, working, policy, &FlowLimits::default())
}

/// [`assign`] with explicit flow limits: no new Ready build task is started once the gate WIP
/// (`Running + Gate + SentBack` build tasks) reaches the limit. Sent-back work already counts in
/// the WIP and research tasks are exempt; both may still be dispatched, and so may what is urgent, for
/// it does not wait behind that work.
#[must_use]
pub fn assign_with_limits(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    online: &HashSet<String>,
    busy: &HashSet<String>,
    working: &HashSet<String>,
    policy: LeasePolicy,
    limits: &FlowLimits,
) -> Vec<Pick> {
    let mut occ = Occupancy::of(tasks, agents, working, policy);
    let mut idle: Vec<&AgentRow> = agents
        .iter()
        .filter(|a| a.state == AgentState::Idle && a.task_id.is_none() && !busy.contains(&a.id))
        .filter(|a| a.worker_id.as_ref().is_some_and(|w| online.contains(w)))
        .collect();
    let mut queue: Vec<&TaskRow> = tasks
        .iter()
        .filter(|t| {
            matches!(t.state, TaskState::Ready | TaskState::SentBack)
                && !working.contains(&t.id)
                && !t.data.repair_pending
        })
        .collect();
    let overlap_now = |t: &TaskRow| policy == LeasePolicy::Optimistic && !occ.merge_risks(t).is_empty();
    // Cached: what a task overlaps takes a look at every other open task.
    queue.sort_by_cached_key(|t| (Reverse(urgency(t)), priority_of(&t.priority), overlap_now(t), t.seq));
    let limit = limits.wip_limit();
    let mut gate_wip = initial_gate_wip(tasks);
    let now = andaime_store::now_ms();
    let elsewhere = at_work(tasks);
    let mut picks = Vec::new();
    for task in queue {
        if idle.is_empty() {
            break;
        }
        if occ.conflict(task).is_some() {
            continue;
        }
        let adds_wip = task.state == TaskState::Ready && gate_bound(task);
        if adds_wip && gate_wip >= limit && !urgent(task) {
            continue;
        }
        let Some(at) = position_for(&idle, task, now, &elsewhere) else { continue };
        let agent = idle.remove(at);
        let Some(worker) = agent.worker_id.clone() else { continue };
        occ.hold(task);
        if adds_wip {
            gate_wip = gate_wip.saturating_add(1);
        }
        picks.push(Pick { task: task.id.clone(), agent: agent.id.clone(), worker });
    }
    picks
}

/// Hands out tasks for one run.
#[derive(Clone)]
pub struct Dispatcher {
    ctx: RunCtx,
    link: Arc<dyn WorkerLink>,
    supervisor: Supervisor,
    gate_control: Arc<GateControl>,
}

/// Why the dispatcher woke.
enum Wake {
    Look,
    Workers,
    Sweep,
    Stop,
}

/// The run's events as the dispatcher hears them, without the ones its own last pass made.
struct Heard {
    events: broadcast::Receiver<RunEvent>,
    /// The last pass's own events not heard yet.
    own: Vec<RunEvent>,
}

impl Heard {
    fn new(events: broadcast::Receiver<RunEvent>) -> Self {
        Self { events, own: Vec::new() }
    }

    /// Forgets what was announced so far. Everything is written before it is announced, so what
    /// is read from the store after this call holds it.
    fn catch_up(&mut self) {
        self.own.clear();
        loop {
            match self.events.try_recv() {
                Err(TryRecvError::Empty | TryRecvError::Closed) => return,
                Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            }
        }
    }

    /// Waits for an event that can make a task dispatchable.
    async fn next_wake(&mut self) -> Wake {
        loop {
            match self.events.recv().await {
                Ok(RunEvent::Escalation { .. } | RunEvent::Desk) => {}
                Ok(event) => match self.own.iter().position(|own| *own == event) {
                    Some(at) => drop(self.own.swap_remove(at)),
                    None => return Wake::Look,
                },
                Err(RecvError::Lagged(_)) => return Wake::Look,
                Err(RecvError::Closed) => return Wake::Stop,
            }
        }
    }
}

impl Dispatcher {
    #[must_use]
    pub fn new(ctx: RunCtx, link: Arc<dyn WorkerLink>, supervisor: Supervisor) -> Self {
        Self { ctx, link, supervisor, gate_control: Arc::default() }
    }

    /// Lands research documents under the lock of the run's gate, `control`.
    #[must_use]
    pub fn with_gate_control(self, control: Arc<GateControl>) -> Self {
        Self { gate_control: control, ..self }
    }

    /// The online workers agents may work on, with what their sandboxes can do.
    fn workers(&self) -> Vec<(String, SandboxCaps)> {
        let exclude = &self.ctx.settings.exclude_workers;
        self.link.sandbox_caps().into_iter().filter(|(w, _)| !exclude.contains(w)).collect()
    }

    /// One pass: claims what [`assign`] picks and starts the sessions. Returns what it gave.
    ///
    /// # Errors
    /// The store failed.
    pub async fn pass(&self) -> Result<Vec<Pick>, DispatchError> {
        self.pass_hearing(&mut Heard::new(self.ctx.events.subscribe())).await
    }

    /// [`Dispatcher::pass`] for the loop: `heard` drops the events the pass covers, and learns
    /// the pass's own.
    async fn pass_hearing(&self, heard: &mut Heard) -> Result<Vec<Pick>, DispatchError> {
        let ctx = &self.ctx;
        // Also for a paused run: its resume must not wait behind the events of the pause.
        heard.catch_up();
        let run = ctx.store.current_run(&ctx.settings.project).await?;
        // A done run hands out nothing; nothing is open in it anyway.
        if run.id == ctx.run_id && (run.paused || run.is_done()) {
            return Ok(Vec::new());
        }
        // One pass at a time with an agent resuming its paused task: a task whose paused
        // owner's lease is free must not be handed out as that owner resumes on it.
        let gate = self.supervisor.lease_gate();
        let _holding = gate.lock().await;
        // A pause may have landed while this pass waited for the gate.
        let run = ctx.store.current_run(&ctx.settings.project).await?;
        if run.id == ctx.run_id && (run.paused || run.is_done()) {
            return Ok(Vec::new());
        }
        // Agents the owner resumed while the run was paused stay idle with their task; carry
        // them on now, under the same gate as the claims below.
        if let Err(e) = self.supervisor.carry_waiting().await {
            tracing::warn!(error = %e, "could not carry on the waiting agents");
        }
        heard.catch_up();
        let workers = self.workers();
        let online: HashSet<String> = workers.iter().map(|(w, _)| w.clone()).collect();
        let mut all = ctx.store.agents(ctx.run_id).await?;
        if self.supervisor.retire_surplus(&all).await? {
            heard.catch_up();
            all = ctx.store.agents(ctx.run_id).await?;
        }
        // An idle agent without a worker (API-created, re-activated by the pool, or one that lost
        // its worker) is placed here so the dispatcher can hand it work in this same pass.
        if all.iter().any(|a| {
            a.state == AgentState::Idle
                && a.task_id.is_none()
                && a.worker_id.is_none()
                && !a.is_retired()
                && a.cluster != CONTROL_CLUSTER
        }) {
            if let Err(e) = self.supervisor.place().await {
                tracing::warn!(error = %e, "could not place the unplaced idle agents");
            }
            heard.catch_up();
            all = ctx.store.agents(ctx.run_id).await?;
        }
        // Only open tasks can be handed out or hold a lease: a run's closed ones are nearly all of it.
        let tasks = ctx.store.open_tasks(ctx.run_id).await?;
        // An idle agent gets work only where it can run: on a worker that runs its sandbox.
        // Held agents stay in the list: `assign` reads from it whose running task holds no lease.
        let mut agents: Vec<AgentRow> = all
            .into_iter()
            .filter(|a| {
                a.task_id.is_some()
                    || matches!(a.state, AgentState::Paused | AgentState::Stopped)
                    || self.supervisor.may_work(a, &workers)
            })
            .collect();
        let live = ctx.hub.live_workers();
        let short = live.iter().filter(|w| w.load.short_of_disk()).map(|w| w.id.clone()).collect();
        let slots = live.into_iter().map(|w| (w.id, w.capabilities.slots)).collect();
        least_busy_first(&mut agents, &slots, &short);
        let (busy, working) = (self.supervisor.running(), self.supervisor.working_on());
        // `dispatch_task` refuses an agent that is no longer idle or already has a task, so a
        // pause or resume between this snapshot and the claim cannot assign a held agent.
        let picks = assign_with_limits(
            &tasks,
            &agents,
            &online,
            &busy,
            &working,
            ctx.settings.lease_policy,
            &FlowLimits::for_settings(&ctx.settings),
        );
        let mut given = Vec::with_capacity(picks.len());
        let mut announce = |event: RunEvent| {
            heard.own.push(event.clone());
            ctx.emit(event);
        };
        for pick in picks {
            let Some(task) = tasks.iter().find(|t| t.id == pick.task) else { continue };
            let mut data = task.data.clone();
            if data.branch.is_empty() {
                data.branch = format!("task/{}", task.id);
            }
            data.worker = Some(pick.worker.clone());
            data.claims = data.claims.saturating_add(1);
            // Claiming the task, giving it to the agent and writing its lease claim are one write.
            // The claim is re-checked against every active serial/exclusive claim inside that
            // transaction, so two racing dispatches cannot double-claim a conflicting lease.
            match ctx
                .store
                .dispatch_task_leased(&pick.task, &pick.agent, &pick.worker, data, ctx.settings.lease_policy)
                .await?
            {
                DispatchOutcome::Claimed => {}
                DispatchOutcome::NotAvailable => continue,
                DispatchOutcome::Conflict { holder } => {
                    tracing::debug!(task = %pick.task, %holder, "a lease claim conflicts with an active holder");
                    announce(RunEvent::Task { id: pick.task.clone() });
                    continue;
                }
            }
            announce(RunEvent::Task { id: pick.task.clone() });
            announce(RunEvent::Agent { id: pick.agent.clone() });
            if let Err(e) = self.supervisor.start(&pick.agent, &pick.task).await {
                tracing::warn!(agent = %pick.agent, task = %pick.task, error = %e, "could not start a session");
                ctx.store.release_task(&pick.task, &pick.agent).await?;
                // Only clear the task this pass gave; an agent paused meanwhile stays held.
                let row = ctx.store.agent(&pick.agent).await?;
                if row.is_some_and(|a| a.task_id.as_deref() == Some(pick.task.as_str())) {
                    ctx.store.set_agent_work(&pick.agent, None, None).await?;
                }
                announce(RunEvent::Task { id: pick.task.clone() });
                continue;
            }
            tracing::info!(task = %pick.task, agent = %pick.agent, worker = %pick.worker, "task dispatched");
            given.push(pick);
        }
        Ok(given)
    }

    /// Runs until the run's shutdown: hands out the tasks, and lands the documents of the
    /// research that ended.
    pub async fn run(self) {
        let lander = landing::Lander::new(self.ctx.clone(), Arc::clone(&self.link), Arc::clone(&self.gate_control));
        tokio::join!(self.hand_out(), lander.run());
    }

    /// A pass now, then one after every wake-up (see the module's docs for their pace).
    async fn hand_out(&self) {
        let mut heard = Heard::new(self.ctx.events.subscribe());
        let mut workers = self.link.changes();
        let mut sweep = tokio::time::interval_at(tokio::time::Instant::now() + SWEEP, SWEEP);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut lost = HashSet::new();
        let mut place = true;
        loop {
            if place && let Err(e) = self.supervisor.place().await {
                tracing::warn!(error = %e, "could not place the agents");
            }
            if let Err(e) = self.pass_hearing(&mut heard).await {
                tracing::warn!(error = %e, "a dispatch pass failed");
            }
            let next = tokio::time::Instant::now() + GROUP;
            let wake = tokio::select! {
                () = self.ctx.shutdown.cancelled() => Wake::Stop,
                w = heard.next_wake() => w,
                w = workers.next() => if w.is_some() { Wake::Workers } else { Wake::Stop },
                _ = sweep.tick() => Wake::Sweep,
            };
            place = match wake {
                Wake::Stop => return,
                Wake::Workers => true,
                Wake::Look => false,
                Wake::Sweep => {
                    if let Err(e) = self.supervisor.release_lost(&mut lost).await {
                        tracing::warn!(error = %e, "could not look for running tasks no agent holds");
                    }
                    false
                }
            };
            tokio::select! {
                () = self.ctx.shutdown.cancelled() => return,
                () = tokio::time::sleep_until(next) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_store::TaskData;
    use serde_json::json;

    fn task(id: &str, seq: i64, priority: &str, state: TaskState, files: &[&str]) -> TaskRow {
        TaskRow {
            id: id.into(),
            run_id: 1,
            seq,
            cluster: "build".into(),
            title: id.into(),
            kind: "build".into(),
            priority: priority.into(),
            state,
            owner: None,
            updated_at: 0,
            deps: Vec::new(),
            data: TaskData { files: files.iter().map(|f| (*f).to_owned()).collect(), ..TaskData::default() },
        }
    }

    fn agent(id: &str, worker: &str) -> AgentRow {
        AgentRow {
            id: id.into(),
            run_id: 1,
            cluster: "build".into(),
            role: "builder".into(),
            state: AgentState::Idle,
            updated_at: 0,
            worker_id: Some(worker.into()),
            task_id: None,
            doing: String::new(),
            turns: 0,
            session: 0,
            paused_reason: String::new(),
            data: json!({}),
            origin: andaime_store::AgentOrigin::Configured,
        }
    }

    /// Eight of nine builders worked on one of three equal workers, and the next task went there
    /// too, since its idle builder had the first name.
    #[test]
    fn new_work_goes_to_the_least_busy_worker_for_its_size() {
        let working = |id: &str, worker: &str| AgentRow {
            state: AgentState::Tool,
            task_id: Some(format!("T-{id}")),
            ..agent(id, worker)
        };
        let order_short = |mut agents: Vec<AgentRow>, slots: &[(&str, u32)], short: &[&str]| -> Vec<String> {
            let slots = slots.iter().map(|(w, n)| ((*w).to_owned(), *n)).collect();
            least_busy_first(&mut agents, &slots, &set(short));
            agents.into_iter().filter(|a| a.task_id.is_none()).map(|a| a.id).collect()
        };
        let order = |agents, slots| order_short(agents, slots, &[]);
        let agents = || {
            vec![
                agent("b-1", "w-1"),
                working("b-2", "w-1"),
                working("b-3", "w-1"),
                agent("b-4", "w-2"),
                agent("b-5", "w-2"),
                agent("b-6", "w-3"),
                working("b-7", "w-3"),
            ]
        };
        let equal = [("w-1", 16), ("w-2", 16), ("w-3", 16)];
        assert_eq!(order(agents(), &equal), ["b-4", "b-5", "b-6", "b-1"], "the second on w-2 comes after its first");
        let sized = [("w-1", 32), ("w-2", 4), ("w-3", 16)];
        assert_eq!(order(agents(), &sized), ["b-4", "b-1", "b-6", "b-5"], "a large worker carries more");
        assert_eq!(order(agents(), &[]), ["b-4", "b-5", "b-6", "b-1"], "by number while nothing is known of them");
        let short = order_short(agents(), &equal, &["w-2"]);
        assert_eq!(short, ["b-6", "b-1", "b-4", "b-5"], "a worker whose disk is nearly full comes last");
    }

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn lease(globs: &[&str]) -> Vec<String> {
        globs.iter().map(|g| (*g).to_owned()).collect()
    }

    #[test]
    fn leases_compare_their_literal_prefixes() {
        assert_eq!(literal_prefix("src/links/**/*.py"), "src/links/");
        assert_eq!(literal_prefix("./tests/test_[ab].py"), "tests/test_");
        assert!(leases_overlap(&lease(&["src/links/**"]), &lease(&["src/links/store.py"])));
        assert!(leases_overlap(&lease(&["src/**"]), &lease(&["src/links/*.py"])));
        assert!(!leases_overlap(&lease(&["src/links/**"]), &lease(&["src/links.py"])));
        assert!(!leases_overlap(&lease(&["src/a/**", "docs/a.md"]), &lease(&["src/b/**", "tests/**"])));
        assert!(leases_overlap(&lease(&[]), &lease(&["anything"])), "no lease is every file");
        assert!(leases_overlap(&lease(&["src/{a,b}.py"]), &lease(&["src/c.py"])), "braces err toward waiting");
    }

    #[test]
    fn exact_file_leases_respect_path_boundaries_and_directory_prefixes() {
        assert!(leases_overlap(&lease(&["src/a"]), &lease(&["src/a"])), "the same file overlaps itself");
        assert!(leases_overlap(&lease(&["src/a", "docs/x.md"]), &lease(&["docs/x.md"])));
        assert!(!leases_overlap(&lease(&["src/a"]), &lease(&["src/ab"])), "a prefix is not a directory");
        assert!(!leases_overlap(&lease(&["src/a"]), &lease(&["src/a/b"])), "a file is not its child path");
        assert!(!leases_overlap(&lease(&["src/ab"]), &lease(&["src/a"])), "the reverse also does not overlap");
        assert!(!leases_overlap(&lease(&["src/a"]), &lease(&["src/a/**"])), "a file is not a directory tree");
        // A trailing slash explicitly names a directory prefix.
        assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/a/b"])));
        assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/a/b/c.rs"])));
        assert!(!leases_overlap(&lease(&["src/a/"]), &lease(&["src/ab"])));
        assert!(!leases_overlap(&lease(&["src/a/"]), &lease(&["src/a"])), "the directory name is not a file in it");
        assert!(leases_overlap(&lease(&["src/"]), &lease(&["src/a/b.rs"])));
        assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/"])));
    }

    #[test]
    fn glob_leases_compare_literal_prefixes_by_boundary() {
        assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/a"])));
        assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/ab"])));
        assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/ab.rs"])));
        assert!(!leases_overlap(&lease(&["src/ab*"]), &lease(&["src/a"])), "the longer prefix cannot match a");
        assert!(!leases_overlap(&lease(&["src/a*"]), &lease(&["src/b*"])));
        assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/ab*"])));
        assert!(leases_overlap(&lease(&["src/a/b*"]), &lease(&["src/a*"])));
        assert!(!leases_overlap(&lease(&["src/a/b*"]), &lease(&["src/ab*"])));
        assert!(leases_overlap(&lease(&["src/**"]), &lease(&["src/ab"])));
        assert!(leases_overlap(&lease(&["src/**"]), &lease(&["src/a/b.rs"])));
        assert!(!leases_overlap(&lease(&["src/**"]), &lease(&["srcx"])), "src/ is not a prefix of srcx");
        assert!(!leases_overlap(&lease(&["src/**"]), &lease(&["src"])), "a file named src is not under src/");
        assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/a/b*"])));
        assert!(!leases_overlap(&lease(&["src/a/"]), &lease(&["src/ab*"])));
    }

    #[test]
    fn wildcard_leases_stay_conservative_and_normalize_dot_slash() {
        assert!(leases_overlap(&lease(&["./src/a"]), &lease(&["src/a"])));
        assert!(!leases_overlap(&lease(&["./src/a"]), &lease(&["src/ab"])));
        assert!(leases_overlap(&lease(&["./src/**"]), &lease(&["./src/a/b.rs"])));
        assert!(leases_overlap(&lease(&["././src/a*"]), &lease(&["src/ab"])));
        assert!(leases_overlap(&lease(&["src\\a"]), &lease(&["src/a"])), "separators normalize");
        assert!(leases_overlap(&lease(&["src/file?.py"]), &lease(&["src/file1.py"])));
        assert!(leases_overlap(&lease(&["src/file[ab].py"]), &lease(&["src/filea.py"])));
        assert!(leases_overlap(&lease(&["src/a?*"]), &lease(&["src/a"])));
        assert!(leases_overlap(&lease(&[""]), &lease(&["src/a"])), "an empty glob names any file");
        assert!(leases_overlap(&lease(&["src/{a,b}.py"]), &lease(&["src/{a,b}.py"])));
    }

    #[test]
    fn a_task_whose_lease_overlaps_running_work_waits() {
        let tasks = vec![
            task("T-001", 1, "normal", TaskState::Running, &["src/links/**"]),
            task("T-002", 2, "normal", TaskState::Ready, &["src/links/store.py"]),
            task("T-003", 3, "normal", TaskState::Ready, &["src/plans/**"]),
            task("T-004", 4, "normal", TaskState::Ready, &["src/plans/picker.py"]),
        ];
        let agents = vec![agent("builder-01", "w-1"), agent("builder-02", "w-1"), agent("builder-03", "w-1")];
        let picks = assign(&tasks, &agents, &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy);
        let given: Vec<&str> = picks.iter().map(|p| p.task.as_str()).collect();
        assert_eq!(given, ["T-003"], "T-002 overlaps a running task, T-004 overlaps T-003 given in the same pass");
    }

    #[test]
    fn tasks_go_by_priority_then_age_to_idle_agents_on_online_workers() {
        let tasks = vec![
            task("T-001", 1, "improve", TaskState::Ready, &["a/**"]),
            task("T-002", 2, "normal", TaskState::Ready, &["b/**"]),
            task("T-003", 3, "path", TaskState::Ready, &["c/**"]),
            task("T-004", 4, "normal", TaskState::Ready, &["d/**"]),
            task("T-005", 5, "control", TaskState::Waiting, &["e/**"]),
        ];
        let mut busy_agent = agent("builder-04", "w-1");
        busy_agent.task_id = Some("T-009".into());
        let agents = vec![
            agent("builder-01", "w-1"),
            agent("builder-02", "w-2"),
            agent("builder-03", "w-off"),
            busy_agent,
            agent("builder-05", "w-1"),
        ];
        let picks =
            assign(&tasks, &agents, &set(&["w-1", "w-2"]), &set(&["builder-05"]), &set(&[]), LeasePolicy::Legacy);
        let given: Vec<(&str, &str)> = picks.iter().map(|p| (p.task.as_str(), p.agent.as_str())).collect();
        assert_eq!(given, [("T-003", "builder-01"), ("T-002", "builder-02")]);
    }

    #[test]
    fn work_that_was_held_goes_to_an_agent_that_does_not_know_it_if_there_is_one() {
        let mut held = task("T-001", 1, "normal", TaskState::Ready, &["src/**"]);
        held.data.worked_by = vec!["builder-01".into()];
        let agents = [agent("builder-01", "w-1"), agent("builder-02", "w-1")];
        let given = |agents: &[AgentRow]| {
            let tasks = std::slice::from_ref(&held);
            assign(tasks, agents, &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy).remove(0).agent
        };
        assert_eq!(given(&agents), "builder-02");
        assert_eq!(given(&agents[..1]), "builder-01", "it does not wait for another one");
    }

    #[test]
    fn sent_back_work_waits_for_its_owner_and_research_never_conflicts() {
        let mut back = task("T-001", 1, "normal", TaskState::SentBack, &["src/**"]);
        back.owner = Some("builder-02".into());
        let mut research = task("T-002", 2, "normal", TaskState::Ready, &[]);
        research.kind = "research".into();
        let blocked = task("T-003", 3, "normal", TaskState::Ready, &["src/x.py"]);
        let agents = vec![agent("builder-01", "w-1"), agent("builder-02", "w-1")];
        let picks =
            assign(&[back, research, blocked], &agents, &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy);
        let given: Vec<(&str, &str)> = picks.iter().map(|p| (p.task.as_str(), p.agent.as_str())).collect();
        assert_eq!(given, [("T-001", "builder-02"), ("T-002", "builder-01")]);
    }

    #[test]
    fn sent_back_work_goes_to_another_agent_when_its_owner_does_not_come_for_it() {
        let now = andaime_store::now_ms();
        let mut back = task("T-001", 1, "normal", TaskState::SentBack, &["src/**"]);
        back.owner = Some("builder-01".into());
        let mut paused = agent("builder-01", "w-1");
        paused.state = AgentState::Paused;
        let mut busy = agent("builder-01", "w-1");
        busy.task_id = Some("T-009".into());
        let mut far = agent("builder-03", "w-1");
        far.cluster = "research".into();
        let other = agent("builder-02", "w-1");
        let given = |waited: i64, owner: Option<&AgentRow>| -> (Vec<String>, BlockerSummary) {
            let tasks = [TaskRow { updated_at: now - waited, ..back.clone() }];
            let agents: Vec<AgentRow> = [far.clone(), other.clone()].into_iter().chain(owner.cloned()).collect();
            let (online, none) = (set(&["w-1"]), set(&[]));
            let picks = assign(&tasks, &agents, &online, &none, &none, LeasePolicy::Legacy);
            let summary = analyze_blockers(&tasks, &agents, &online, &none, &none, LeasePolicy::Legacy);
            assert_eq!(picks.len(), summary.runnable, "the analysis says what a pass does");
            (picks.into_iter().map(|p| p.agent).collect(), summary)
        };
        for owner in [Some(&paused), Some(&busy), None] {
            assert!(given(OWNER_WAIT_MS - 60_000, owner).0.is_empty(), "it waits first: {owner:?}");
            assert_eq!(given(OWNER_WAIT_MS, owner).0, ["builder-02"], "{owner:?}");
        }
        let blocked = given(OWNER_WAIT_MS - 60_000, Some(&paused)).1;
        assert!(matches!(blocked.tasks[0].blocker, Blocker::PausedOwner { .. }), "{blocked:?}");
        let idle = agent("builder-01", "w-1");
        assert_eq!(given(OWNER_WAIT_MS, Some(&idle)).0, ["builder-01"], "an owner that is idle goes first");
    }

    #[test]
    fn sent_back_work_on_the_path_does_not_wait_for_an_owner_at_work_elsewhere() {
        let now = andaime_store::now_ms();
        let mut other = task("T-009", 9, "normal", TaskState::Running, &["docs/**"]);
        other.owner = Some("builder-01".into());
        let mut busy = agent("builder-01", "w-1");
        busy.state = AgentState::Tool;
        busy.task_id = Some("T-009".into());
        let agents = [busy, agent("builder-02", "w-1")];
        let given = |priority: &str, running: bool| -> Vec<String> {
            let mut back = task("T-001", 1, priority, TaskState::SentBack, &["src/**"]);
            back.owner = Some("builder-01".into());
            back.updated_at = now;
            let tasks: Vec<TaskRow> = [back].into_iter().chain(running.then(|| other.clone())).collect();
            let (online, none) = (set(&["w-1"]), set(&[]));
            let picks = assign(&tasks, &agents, &online, &none, &none, LeasePolicy::Legacy);
            let summary = analyze_blockers(&tasks, &agents, &online, &none, &none, LeasePolicy::Legacy);
            assert_eq!(picks.len(), summary.runnable, "the analysis says what a pass does");
            picks.into_iter().map(|p| p.agent).collect()
        };
        assert_eq!(given("path", true), ["builder-02"]);
        assert!(given("path", false).is_empty(), "an owner that is not on another task may come at once");
        assert!(given("normal", true).is_empty(), "other work waits for the agent that knows it");
    }

    #[test]
    fn a_task_goes_to_nobody_who_must_not_have_it() {
        let agents = [agent("builder-01", "w-1"), agent("builder-02", "w-1")];
        let given = |not_by: &[&str]| -> Vec<String> {
            let mut one = task("T-001", 1, "path", TaskState::Ready, &["src/**"]);
            one.data.not_by = not_by.iter().map(|a| (*a).to_owned()).collect();
            let (online, none) = (set(&["w-1"]), set(&[]));
            let picks = assign(&[one.clone()], &agents, &online, &none, &none, LeasePolicy::Legacy);
            let summary = analyze_blockers(&[one], &agents, &online, &none, &none, LeasePolicy::Legacy);
            assert_eq!(picks.len(), summary.runnable, "the analysis says what a pass does");
            picks.into_iter().map(|p| p.agent).collect()
        };
        assert_eq!(given(&[]), ["builder-01"]);
        assert_eq!(given(&["builder-01"]), ["builder-02"]);
        assert!(given(&["builder-01", "builder-02"]).is_empty());
    }

    #[test]
    fn a_task_a_live_session_still_works_on_is_not_given_again_and_holds_its_lease() {
        // T-001 was taken from its agent by its row alone: its session has not ended yet.
        let tasks = vec![
            task("T-001", 1, "normal", TaskState::Ready, &["src/links/**"]),
            task("T-002", 2, "normal", TaskState::Ready, &["src/links/store.py"]),
            task("T-003", 3, "normal", TaskState::Ready, &["src/plans/**"]),
        ];
        let agents = vec![agent("builder-02", "w-1"), agent("builder-03", "w-1")];
        let picks =
            assign(&tasks, &agents, &set(&["w-1"]), &set(&["builder-01"]), &set(&["T-001"]), LeasePolicy::Legacy);
        let given: Vec<&str> = picks.iter().map(|p| p.task.as_str()).collect();
        assert_eq!(given, ["T-003"]);
    }

    #[test]
    fn a_paused_or_stopped_owners_running_task_does_not_hold_its_lease() {
        let ready = || task("T-002", 2, "normal", TaskState::Ready, &["site/app/chrome/__init__.py"]);
        let mut stuck = task("T-001", 1, "normal", TaskState::Running, &["site/app/chrome/**"]);
        stuck.owner = Some("builder-01".into());
        let mut paused = agent("builder-01", "w-1");
        paused.state = AgentState::Paused;
        paused.task_id = Some("T-001".into());
        let mut stopped = paused.clone();
        stopped.state = AgentState::Stopped;
        let other = agent("builder-02", "w-1");

        let given = |owner: &AgentRow| -> Vec<String> {
            assign(
                &[stuck.clone(), ready()],
                &[owner.clone(), other.clone()],
                &set(&["w-1"]),
                &set(&[]),
                &set(&[]),
                LeasePolicy::Legacy,
            )
            .into_iter()
            .map(|p| p.task)
            .collect()
        };
        assert_eq!(given(&paused), ["T-002"], "a paused owner's running task blocks nothing");
        assert_eq!(given(&stopped), ["T-002"], "a stopped owner's running task blocks nothing");
        let mut active = paused.clone();
        active.state = AgentState::Idle;
        assert!(given(&active).is_empty(), "a running task with a working owner holds its lease");
        // A task a live session still works on holds its lease even with its owner paused.
        let working = set(&["T-001"]);
        let picks = assign(
            &[stuck.clone(), ready()],
            &[paused.clone(), other.clone()],
            &set(&["w-1"]),
            &set(&[]),
            &working,
            LeasePolicy::Legacy,
        );
        assert!(picks.is_empty(), "the session has not ended yet: {picks:?}");
        // Work the gate sent back keeps its lease whatever its owner's state.
        let mut back = task("T-003", 3, "normal", TaskState::SentBack, &["site/app/chrome/**"]);
        back.owner = Some("builder-01".into());
        back.updated_at = andaime_store::now_ms();
        let picks = assign(
            &[back, ready()],
            &[paused.clone(), other],
            &set(&["w-1"]),
            &set(&[]),
            &set(&[]),
            LeasePolicy::Legacy,
        );
        assert!(picks.is_empty(), "sent-back work still holds its lease: {picks:?}");
    }

    #[test]
    fn a_lease_conflict_names_the_task_holding_the_overlapping_lease() {
        let mut stuck = task("T-001", 1, "normal", TaskState::Running, &["site/app/chrome/**"]);
        stuck.owner = Some("builder-01".into());
        let mut other = task("T-002", 2, "normal", TaskState::Running, &["site/app/chrome/x.py"]);
        other.owner = Some("builder-02".into());
        let tasks = vec![stuck.clone(), other.clone()];
        let no_paused = HashSet::new();
        assert_eq!(
            lease_conflict(&stuck, &tasks, &no_paused, &HashSet::new(), LeasePolicy::Legacy).as_deref(),
            Some("T-002")
        );
        let paused: HashSet<&str> = ["builder-02"].into_iter().collect();
        assert_eq!(
            lease_conflict(&stuck, &tasks, &paused, &HashSet::new(), LeasePolicy::Legacy),
            None,
            "T-002's owner is paused"
        );
        let working: HashSet<String> = ["T-002".to_owned()].into_iter().collect();
        assert_eq!(
            lease_conflict(&stuck, &tasks, &paused, &working, LeasePolicy::Legacy).as_deref(),
            Some("T-002"),
            "a live session still works on T-002"
        );
        let disjoint = task("T-003", 3, "normal", TaskState::Running, &["site/other/**"]);
        assert_eq!(
            lease_conflict(
                &stuck,
                &[stuck.clone(), disjoint.clone()],
                &no_paused,
                &HashSet::new(),
                LeasePolicy::Legacy
            ),
            None
        );
    }

    #[test]
    fn blockers_classify_lease_capacity_worker_and_owner_reasons() {
        // T-001 (gate) holds src/**, blocking T-004.
        // T-005 is ready and disjoint, but the fitting builders are busy.
        // T-006 is ready; its cluster only has an idle agent on an offline worker.
        // T-007 is sent back to a paused owner.
        // T-008 is ready while a live session still works on it.
        let mut holder = task("T-001", 1, "normal", TaskState::Gate, &["src/**"]);
        holder.owner = Some("builder-01".into());
        let mut sent_back = task("T-007", 7, "normal", TaskState::SentBack, &["docs/x.md"]);
        sent_back.updated_at = andaime_store::now_ms();
        sent_back.owner = Some("builder-02".into());

        let mut builder_owner = agent("builder-01", "w-1");
        builder_owner.state = AgentState::Tool;
        builder_owner.task_id = Some("T-001".into());
        let mut builder_busy = agent("builder-03", "w-1");
        builder_busy.state = AgentState::Thinking;
        builder_busy.task_id = Some("T-009".into());
        let mut builder_paused = agent("builder-02", "w-1");
        builder_paused.state = AgentState::Paused;
        builder_paused.task_id = Some("T-007".into());
        let mut other_cluster = agent("tester-01", "w-off");
        other_cluster.cluster = "other".into();
        let mut other_task = task("T-006", 6, "normal", TaskState::Ready, &["other/x.rs"]);
        other_task.cluster = "other".into();
        let mut working = task("T-008", 8, "normal", TaskState::Ready, &["lib/**"]);
        working.updated_at = 1_000;
        let tasks = vec![
            holder,
            task("T-004", 4, "normal", TaskState::Ready, &["src/a.rs"]),
            task("T-005", 5, "normal", TaskState::Ready, &["tests/**"]),
            other_task,
            sent_back,
            working,
        ];
        let agents = vec![builder_owner, builder_busy, builder_paused, other_cluster];
        let online = set(&["w-1"]);
        let working_set = set(&["T-008"]);
        let summary = analyze_blockers(&tasks, &agents, &online, &set(&[]), &working_set, LeasePolicy::Legacy);
        assert_eq!(summary.queue, 5);
        assert_eq!(summary.runnable, 0, "{}", summary.compact());
        assert_eq!(summary.blocked, 5, "{}", summary.compact());
        assert_eq!(
            (
                summary.lease_blocked,
                summary.no_idle_agent,
                summary.worker_unavailable,
                summary.paused_owner,
                summary.working
            ),
            (1, 1, 1, 1, 1),
            "{}",
            summary.compact()
        );
        let blocker = |id: &str| summary.tasks.iter().find(|b| b.task == id).map(|b| &b.blocker);
        assert_eq!(
            blocker("T-004"),
            Some(&Blocker::Lease {
                task: "T-001".into(),
                state: TaskState::Gate,
                owner: Some("builder-01".into()),
                leases: vec!["src/**".into()],
            })
        );
        assert_eq!(blocker("T-005"), Some(&Blocker::NoIdleAgent));
        assert_eq!(blocker("T-006"), Some(&Blocker::WorkerUnavailable { workers: vec!["w-off".into()] }));
        assert_eq!(
            blocker("T-007"),
            Some(&Blocker::PausedOwner { agent: "builder-02".into(), state: AgentState::Paused })
        );
        assert_eq!(blocker("T-008"), Some(&Blocker::Working));
        assert_eq!(summary.holders.len(), 1);
        assert_eq!(summary.holders[0].task, "T-001");
        assert_eq!((summary.holders[0].blocked, summary.holders[0].leases.as_slice()), (1, &["src/**".to_owned()][..]));
        assert!(summary.compact().contains("0 of 5 ready runnable; blocked 5 (lease 1"));
    }

    #[test]
    fn blockers_count_capacity_and_sort_holders_by_blocked_count() {
        // Two disjoint ready tasks and one idle online agent: one runs, the other has no idle agent.
        // Two gate holders block more and fewer ready tasks; the top holder comes first.
        let holder_small = task("T-001", 1, "normal", TaskState::Running, &["docs/a.md"]);
        let holder_big = task("T-002", 2, "normal", TaskState::Gate, &["docs/**"]);
        let tasks = vec![
            holder_small,
            holder_big,
            task("T-003", 3, "normal", TaskState::Ready, &["docs/guides/README.md"]),
            task("T-004", 4, "normal", TaskState::Ready, &["docs/a.md"]),
            task("T-005", 5, "normal", TaskState::Ready, &["src/a.rs"]),
            task("T-006", 6, "normal", TaskState::Ready, &["docs/d.md"]),
            task("T-007", 7, "normal", TaskState::Ready, &["tests/a.rs"]),
        ];
        let agents = vec![agent("builder-01", "w-1")];
        let online = set(&["w-1"]);
        // Keep the capacity scenario separate from the gate WIP cap (2 build holders already
        // occupy 2 of the default 3 WIP slots).
        let wide = FlowLimits { gate_wip_limit: 100, ..FlowLimits::default() };
        let summary =
            analyze_blockers_with_limits(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy, &wide);
        let ids: Vec<&str> = summary.holders.iter().map(|h| h.task.as_str()).collect();
        assert_eq!(ids, ["T-002", "T-001"], "most-blocking holder first: {:?}", summary.holders);
        assert_eq!(
            (summary.holders[0].blocked, summary.holders[1].blocked),
            (3, 1),
            "T-002 blocks T-003, T-004 and T-006 (docs/**), T-001 blocks T-004 (docs/a.md)"
        );
        assert_eq!(summary.lease_blocked, 3, "{}", summary.compact());
        assert_eq!(summary.runnable, 1, "one disjoint task gets the one idle agent: {}", summary.compact());
        assert_eq!(summary.no_idle_agent, 1, "the other disjoint task has no idle agent: {}", summary.compact());
        let no_idle = summary.tasks.iter().find(|b| b.blocker == Blocker::NoIdleAgent).unwrap();
        assert_eq!(no_idle.task, "T-007", "tasks are dispatched by priority then age");
    }

    #[test]
    fn research_tasks_ignore_leases_and_any_file_lease_blocks_all_writes() {
        let mut research = task("T-002", 2, "normal", TaskState::Ready, &[]);
        research.kind = "research".into();
        let tasks = vec![
            task("T-001", 1, "normal", TaskState::Running, &["docs/**"]),
            research,
            task("T-003", 3, "normal", TaskState::Ready, &["docs/x.md"]),
        ];
        let agents = vec![agent("builder-01", "w-1"), agent("builder-02", "w-1")];
        let summary = analyze_blockers(&tasks, &agents, &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy);
        assert_eq!(summary.runnable, 1, "the research task runs: {}", summary.compact());
        assert_eq!(summary.lease_blocked, 1);
        let empty = analyze_blockers(
            &[
                task("T-001", 1, "normal", TaskState::Gate, &[]),
                task("T-002", 2, "normal", TaskState::Ready, &["src/a.rs"]),
            ],
            &agents[..1],
            &set(&["w-1"]),
            &set(&[]),
            &set(&[]),
            LeasePolicy::Legacy,
        );
        assert_eq!(empty.lease_blocked, 1, "an empty lease names any file");
        assert!(empty.holders[0].leases.is_empty());
    }

    #[test]
    fn a_research_task_with_an_explicit_lease_waits_and_blocks_like_any_other() {
        let mut research = task("T-002", 2, "normal", TaskState::Ready, &["docs/x.md"]);
        research.kind = "research".into();
        let running = task("T-001", 1, "normal", TaskState::Running, &["docs/**"]);
        let tasks = vec![running, research.clone()];
        let none: HashSet<&str> = HashSet::new();
        let no_work = set(&[]);
        assert_eq!(lease_conflict(&research, &tasks, &none, &no_work, LeasePolicy::Legacy).as_deref(), Some("T-001"));
        let agents = vec![agent("researcher-01", "w-1"), agent("builder-01", "w-1")];
        let summary = analyze_blockers(&tasks, &agents, &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy);
        let row = summary.tasks.iter().find(|b| b.task == "T-002").unwrap();
        assert!(matches!(row.blocker, Blocker::Lease { .. }), "{}", summary.compact());
        let waiting = task("T-003", 3, "normal", TaskState::Ready, &["docs/x.md"]);
        let mut holder = task("T-004", 4, "normal", TaskState::Gate, &[]);
        holder.data.files = vec!["docs/**".into()];
        assert_eq!(
            lease_conflict(&waiting, &[holder, waiting.clone()], &none, &no_work, LeasePolicy::Legacy).as_deref(),
            Some("T-004")
        );
        let mut held_research = research;
        held_research.state = TaskState::Gate;
        let tasks = vec![held_research, waiting];
        let summary = analyze_blockers(&tasks, &agents, &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy);
        assert_eq!(summary.lease_blocked, 1, "an explicit research lease blocks a ready task: {}", summary.compact());
    }

    fn optimistic(mut t: TaskRow) -> TaskRow {
        t.data.lease_mode = andaime_store::LeaseMode::Optimistic;
        t
    }

    #[test]
    fn optimistic_broad_holder_leaves_narrow_tasks_runnable() {
        let mut holder = optimistic(task("T-001", 1, "normal", TaskState::Running, &["docs/**"]));
        holder.owner = Some("builder-01".into());
        let mut tasks = vec![holder];
        for i in 2..=9 {
            tasks.push(optimistic(task(&format!("T-00{i}"), i, "normal", TaskState::Ready, &["docs/topic.md"])));
        }
        let mut agents = vec![agent("builder-01", "w-1")];
        agents[0].state = AgentState::Tool;
        agents[0].task_id = Some("T-001".into());
        for i in 2..=9 {
            agents.push(agent(&format!("builder-{i:02}"), "w-1"));
        }
        let online = set(&["w-1"]);
        // Lease behavior only: lift the gate WIP cap so every task can be considered.
        let wide = FlowLimits { gate_wip_limit: 100, ..FlowLimits::default() };
        let picks = assign_with_limits(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Optimistic, &wide);
        assert_eq!(picks.len(), 8, "every narrow optimistic task runs beside the broad writer");
        let picks = assign_with_limits(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy, &wide);
        assert!(picks.is_empty(), "under legacy the broad lease blocks every overlapping task");

        // A serial holder still blocks optimistic narrow tasks.
        let mut serial = task("T-001", 1, "normal", TaskState::Running, &["docs/**"]);
        serial.owner = Some("builder-01".into());
        let mut serial_tasks = vec![serial];
        for i in 2..=9 {
            serial_tasks.push(optimistic(task(&format!("T-00{i}"), i, "normal", TaskState::Ready, &["docs/topic.md"])));
        }
        assert!(
            assign_with_limits(&serial_tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Optimistic, &wide)
                .is_empty()
        );

        // Read-only research never waits on a serial holder.
        let mut research = task("T-001", 1, "normal", TaskState::Running, &[]);
        research.kind = "research".into();
        let ready = task("T-002", 2, "normal", TaskState::Ready, &["docs/a.md"]);
        let agents = vec![agent("builder-01", "w-1"), agent("builder-02", "w-1")];
        let picks = assign(&[research, ready], &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
        assert_eq!(picks.len(), 1, "research is read-only and blocks nothing");

        // An exclusive resource blocks an overlapping writer even in optimistic mode.
        let mut exclusive = optimistic(task("T-001", 1, "normal", TaskState::Running, &["src/a.rs"]));
        exclusive.data.exclusive = vec!["resource:db".into()];
        exclusive.owner = Some("builder-01".into());
        let mut writer = optimistic(task("T-002", 2, "normal", TaskState::Ready, &["src/b.rs"]));
        writer.data.exclusive = vec!["resource:db".into()];
        let picks = assign(&[exclusive, writer], &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Optimistic);
        assert!(picks.is_empty(), "the shared resource serializes them");
    }

    #[test]
    fn equal_priority_disjoint_tasks_are_preferred_over_overlapping_ones() {
        let mut holder = optimistic(task("T-001", 1, "normal", TaskState::Running, &["docs/**"]));
        holder.owner = Some("builder-99".into());
        let overlapping = optimistic(task("T-002", 2, "normal", TaskState::Ready, &["docs/a.md"]));
        let disjoint = optimistic(task("T-003", 3, "normal", TaskState::Ready, &["src/a.rs"]));
        let tasks = vec![holder, overlapping, disjoint];
        let one = vec![agent("builder-01", "w-1")];
        let online = set(&["w-1"]);
        let picks = assign(&tasks, &one, &online, &set(&[]), &set(&[]), LeasePolicy::Optimistic);
        assert_eq!(picks.iter().map(|p| p.task.as_str()).collect::<Vec<_>>(), ["T-003"]);
        let mut two = one.clone();
        two.push(agent("builder-02", "w-1"));
        let picks = assign(&tasks, &two, &online, &set(&[]), &set(&[]), LeasePolicy::Optimistic);
        assert_eq!(picks.iter().map(|p| p.task.as_str()).collect::<Vec<_>>(), ["T-003", "T-002"]);
        // Under legacy the overlapping task is blocked, not merely ordered later.
        let picks = assign(&tasks, &two, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
        assert_eq!(picks.iter().map(|p| p.task.as_str()).collect::<Vec<_>>(), ["T-003"]);
    }

    #[test]
    fn scheduler_reports_merge_risk_without_counting_it_blocked() {
        let mut holder = optimistic(task("T-001", 1, "normal", TaskState::Running, &["docs/**"]));
        holder.owner = Some("builder-01".into());
        let mut ready = optimistic(task("T-002", 2, "normal", TaskState::Ready, &["docs/a.md"]));
        ready.data.lease_mode = andaime_store::LeaseMode::Optimistic;
        let mut owner = agent("builder-01", "w-1");
        owner.state = AgentState::Tool;
        owner.task_id = Some("T-001".into());
        let idle = agent("builder-02", "w-1");
        let online = set(&["w-1"]);
        let summary = analyze_blockers(
            &[holder.clone(), ready.clone()],
            &[owner.clone(), idle.clone()],
            &online,
            &set(&[]),
            &set(&[]),
            LeasePolicy::Optimistic,
        );
        assert_eq!(
            (summary.queue, summary.runnable, summary.blocked, summary.merge_risk),
            (1, 1, 0, 1),
            "{}",
            summary.compact()
        );
        assert_eq!(summary.risks.len(), 1);
        assert_eq!(
            (summary.risks[0].task.as_str(), summary.risks[0].holder.as_str(), summary.risks[0].state),
            ("T-002", "T-001", TaskState::Running)
        );
        assert_eq!(summary.risks[0].scopes, ["docs/**"]);
        assert!(summary.compact().ends_with(", merge risk 1)"), "{}", summary.compact());
        // Legacy reports the same snapshot as a hard block with no merge risk.
        let legacy =
            analyze_blockers(&[holder, ready], &[owner, idle], &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
        assert_eq!((legacy.blocked, legacy.merge_risk, legacy.risks.len()), (1, 0, 0));
        assert!(!legacy.compact().contains("merge risk"), "{}", legacy.compact());
    }

    #[test]
    fn priorities_are_read_by_name() {
        assert_eq!(priority_of("PATH"), Priority::Path);
        assert_eq!(priority_of("p0"), Priority::Control);
        assert_eq!(priority_of("whatever"), Priority::Normal);
        assert_eq!(priority_of("improve"), Priority::Improve);
    }

    #[test]
    fn gate_wip_limit_defers_ready_build_tasks_but_not_research_or_sent_back() {
        // One Running build task and one Gate build task already fill 2 of the 3 WIP slots.
        let mut running = task("T-001", 1, "normal", TaskState::Running, &["a/**"]);
        running.owner = Some("builder-99".into());
        let gate = task("T-002", 2, "normal", TaskState::Gate, &["b/**"]);
        let ready1 = task("T-003", 3, "normal", TaskState::Ready, &["c/**"]);
        let ready2 = task("T-004", 4, "normal", TaskState::Ready, &["d/**"]);
        let ready3 = task("T-005", 5, "normal", TaskState::Ready, &["e/**"]);
        let mut research = task("T-006", 6, "normal", TaskState::Ready, &[]);
        research.kind = "research".into();
        research.cluster = "research".into();
        let mut back = task("T-007", 7, "normal", TaskState::SentBack, &["f/**"]);
        back.owner = Some("builder-06".into());
        let mut agents: Vec<AgentRow> = (1..=6).map(|i| agent(&format!("builder-{i:02}"), "w-1")).collect();
        let researcher = agent("research-01", "w-1");
        let mut researcher = researcher;
        researcher.cluster = "research".into();
        researcher.role = "researcher".into();
        agents.push(researcher);
        let online = set(&["w-1"]);
        let tasks = vec![running, gate, ready1, ready2, ready3, research, back];
        // Running + Gate + SentBack are already 3 build tasks in WIP; lift the cap to 4 so one
        // new Ready build task fits while the next two are deferred.
        let limits = FlowLimits { gate_wip_limit: 4, ..FlowLimits::default() };
        let picks = assign_with_limits(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy, &limits);
        let given: Vec<&str> = picks.iter().map(|p| p.task.as_str()).collect();
        assert_eq!(
            given,
            ["T-003", "T-006", "T-007"],
            "one ready build fits (wip 3 -> 4), research is exempt, sent-back proceeds: {picks:?}"
        );
        assert_eq!(initial_gate_wip(&tasks), 3);
        let summary =
            analyze_blockers_with_limits(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy, &limits);
        assert_eq!(summary.gate_wip, 2, "T-004 and T-005 are deferred: {}", summary.compact());
        assert!(summary.compact().contains("gate wip 2"), "{}", summary.compact());
        assert_eq!(summary.runnable, 3, "T-003, T-006 and T-007 run: {}", summary.compact());
        let deferred: Vec<&str> = summary
            .tasks
            .iter()
            .filter(|b| matches!(b.blocker, Blocker::GateWip { .. }))
            .map(|b| b.task.as_str())
            .collect();
        assert_eq!(deferred, ["T-004", "T-005"]);
        assert!(matches!(
            summary.tasks.iter().find(|b| b.task == "T-004").map(|b| &b.blocker),
            Some(Blocker::GateWip { wip: 4, limit: 4 })
        ));
        // The default limit (3) defers every new ready build task because WIP is already 3/3.
        let defaults = assign(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
        let given: Vec<&str> = defaults.iter().map(|p| p.task.as_str()).collect();
        assert_eq!(given, ["T-006", "T-007"], "research and sent-back still run at the gate WIP cap: {defaults:?}");
        // A larger explicit limit restores the old behavior.
        let wide = FlowLimits { gate_wip_limit: 10, ..FlowLimits::default() };
        let picks = assign_with_limits(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy, &wide);
        assert_eq!(picks.len(), 5, "{picks:?}");
        // What is urgent waits for nobody's work in the gate, and is given away first.
        let mut urgent = tasks;
        urgent[4].data.mends = 1;
        let picks = assign(&urgent, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
        let given: Vec<&str> = picks.iter().map(|p| p.task.as_str()).collect();
        assert_eq!(given, ["T-005", "T-006", "T-007"], "{picks:?}");
        let summary = analyze_blockers(&urgent, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
        assert_eq!((summary.runnable, summary.gate_wip), (3, 2), "{}", summary.compact());
    }

    #[test]
    fn repair_pending_tasks_are_held_out_of_dispatch_and_reported() {
        let ready = task("T-001", 1, "normal", TaskState::Ready, &["a/**"]);
        let mut pending = task("T-002", 2, "normal", TaskState::Ready, &["b/**"]);
        pending.data.repair_pending = true;
        let agents = vec![agent("builder-01", "w-1"), agent("builder-02", "w-1")];
        let online = set(&["w-1"]);
        let picks =
            assign(&[ready.clone(), pending.clone()], &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
        assert_eq!(picks.iter().map(|p| p.task.as_str()).collect::<Vec<_>>(), ["T-001"]);
        let summary = analyze_blockers(&[ready, pending], &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
        assert_eq!((summary.runnable, summary.blocked, summary.repair_pending), (1, 1, 1));
        assert!(matches!(
            summary.tasks.iter().find(|b| b.task == "T-002").map(|b| &b.blocker),
            Some(Blocker::RepairPending)
        ));
        assert!(summary.compact().contains("repair pending 1"), "{}", summary.compact());
    }

    #[tokio::test]
    async fn a_gate_event_wakes_the_dispatcher() {
        let (tx, rx) = broadcast::channel(8);
        tx.send(RunEvent::Gate).unwrap();
        let mut heard = Heard::new(rx);
        let wake = tokio::time::timeout(Duration::from_secs(1), heard.next_wake()).await.expect("gate event wakes");
        assert!(matches!(wake, Wake::Look));
    }

    #[tokio::test]
    async fn a_passs_own_events_wake_nothing_but_any_other_does() {
        let (tx, rx) = broadcast::channel(8);
        let mut heard = Heard::new(rx);
        let event = |id: &str| RunEvent::Task { id: id.into() };
        tx.send(event("T-001")).unwrap();
        heard.catch_up();
        let quiet = Duration::from_millis(20);
        assert!(tokio::time::timeout(quiet, heard.next_wake()).await.is_err(), "the pass read what that told");

        heard.own.push(event("T-001"));
        tx.send(event("T-001")).unwrap();
        assert!(tokio::time::timeout(quiet, heard.next_wake()).await.is_err(), "its own");
        tx.send(event("T-001")).unwrap();
        let wake = tokio::time::timeout(Duration::from_secs(1), heard.next_wake()).await;
        assert!(matches!(wake, Ok(Wake::Look)), "the same task changed again");
    }
}
