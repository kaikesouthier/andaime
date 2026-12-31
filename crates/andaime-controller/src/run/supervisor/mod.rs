//! The supervisor: the run's builder and researcher agents, where they work, and the session
//! each runs on its task.
//!
//! A session's life:
//!
//! 1. The dispatcher claims a task for an idle agent and calls [`Supervisor::start`].
//! 2. The agent's checkout of `task/<id>` is made on its worker (`repo checkout`), the task
//!    packet is written (with the shared notes that fit the task, five at most, and the merge gate's
//!    reason if it sent the task back) and stored as the session's first message.
//! 3. The session runs. `finish` ends it: the agent is idle again. A parked session pauses the
//!    agent, puts the task back in the queue (if it is still the agent's) and tells the overseer.
//!    One that used all its turns puts the task back too, but its agent is free. A stopped one
//!    (shutdown, pause) stays open and resumes from the journal later; while its agent is paused
//!    or stopped, its running task holds no file lease, and resuming waits until no other task
//!    occupies an overlapping lease. A resumed session first checks its checkout on the worker and
//!    checks it out again when it is gone.
//! 4. When the merge gate sends the work back and its agent claims it again, the agent's last
//!    session on the task goes on as a new session: the latest main is merged into the branch,
//!    and why the work came back is stored as its next message before it runs.
//!
//! How a session starts follows from the agent's last session on the task, so a claim, a
//! resume and a restart all start it the same way. At controller start,
//! [`Supervisor::resume_all`] carries on every agent that holds a task.
//!
//! With sandboxes on, an agent works only on a worker that can run its sandbox
//! ([`crate::sandbox`]), and every call of its sessions carries it, the checkout and the
//! commit included. An agent no online worker can take is reported and waits; it never runs
//! without its sandbox.

pub(crate) mod aside;
mod back;
mod packet;
mod placement;
mod recovery;
mod session;
mod setup;

pub use packet::{Before, packet};
pub(crate) use placement::calls_at_once;

use self::packet::role_name;
use super::host::{WORKER_TOOLS, WorkerLink};
use super::journal::LoadError;
use super::plan::CONTROL_CLUSTER;
use super::{Cluster, ControllerTool, RunCtx, RunEvent, Unavailable};
use crate::sandbox::{NoSandbox, Unfit};
use andaime_agent::{Ctl, JournalError, LeaseError, Role};
use andaime_core::ToolSpec;
use andaime_store::{AgentOrigin, AgentRow, NewAgent, StoreError};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Messages for one agent waiting for its next turn boundary.
const INBOX: usize = 32;
/// The most shared notes put in a task packet: fewer when fewer fit the task.
const PACKET_NOTES: usize = 5;
/// The session kind of a task, in `agent_sessions`.
const TASK_SESSION: &str = "task";
/// How a session that called `finish` ended, in `agent_sessions`.
const FINISHED: &str = "finished";
/// How a session ended whose task was handed back, or taken off its agent: it never goes on.
const MOVED_ON: &str = "moved_on";
/// How a session ended whose task was closed for good: its work is not kept.
pub const RETIRED: &str = "retired";
/// The key in an agent's `data` of its checkouts' absolute paths, by task.
const WORKSPACES: &str = "workspaces";
/// What an agent no online worker can take does, before why.
const WAITING: &str = "waiting for a worker that can run its sandbox";
/// Workers named in why an agent cannot be placed; the rest are counted.
const REASONS_SHOWN: usize = 4;
/// How long one evacuation's no-alternative warning is told once per worker of a run.
const NO_ALT_QUIET_MS: i64 = 10 * 60_000;
/// The pause reason of an agent stopped because its worker is being drained or repaired.
pub const EVACUATION_PAUSED_PREFIX: &str = "Worker evacuation paused this agent: ";
/// What follows [`EVACUATION_PAUSED_PREFIX`] and the worker when no healthy alternative worker
/// can take the agent; only this hold is resumed when the worker comes back.
pub(crate) const EVACUATION_NO_ALTERNATIVE: &str = "no healthy alternative worker can take it";
/// What follows [`EVACUATION_PAUSED_PREFIX`] and the worker when the agent's work could not be
/// checkpointed; it stays paused for the owner.
pub(crate) const EVACUATION_CHECKPOINT_FAILED: &str = "checkpoint failed: ";
/// The pause reason of an agent whose session could not start because its worker had no room
/// (a full disk or a quarantine); it goes on by itself once a worker can take it again.
pub(crate) const WORKER_UNAVAILABLE_PREFIX: &str = "Worker capacity paused this agent: ";

/// What a worker evacuation did with its agents.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Evacuation {
    /// Agents moved to another healthy worker and carried on there.
    pub moved: u32,
    /// Agents held paused because no alternative worker could take them (or their checkpoint
    /// failed); their checkouts and tasks stay safe until the worker is repaired/undrained.
    pub paused: u32,
    /// Taskless idle agents unplaced from the worker.
    pub skipped: u32,
    /// Agents for which no healthy alternative worker existed.
    pub no_alternative: u32,
    /// Non-fatal errors (checkpoint failures and the like), bounded.
    pub errors: Vec<String>,
}

/// The most errors that are told of one evacuation.
const ERRORS: usize = 10;

impl Evacuation {
    /// Counts in what the evacuation of other agents did.
    pub(crate) fn add(&mut self, other: Self) {
        self.moved = self.moved.saturating_add(other.moved);
        self.paused = self.paused.saturating_add(other.paused);
        self.skipped = self.skipped.saturating_add(other.skipped);
        self.no_alternative = self.no_alternative.saturating_add(other.no_alternative);
        self.errors.extend(other.errors);
        self.errors.truncate(ERRORS);
    }
}

/// What went wrong when starting or steering a session.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Load(#[from] LoadError),
    #[error(transparent)]
    Journal(#[from] JournalError),
    #[error(transparent)]
    Models(#[from] Unavailable),
    #[error(transparent)]
    Lease(#[from] LeaseError),
    #[error("there is no agent {0}")]
    NoSuchAgent(String),
    #[error("there is no task {0}")]
    NoSuchTask(String),
    #[error("agent {0} has no worker")]
    NoWorker(String),
    #[error("agent {agent} belongs to cluster {cluster}, which is not configured")]
    NoCluster { agent: String, cluster: String },
    #[error("agent {agent} can have no sandbox: {source}")]
    NoSandbox { agent: String, source: NoSandbox },
    #[error("worker {worker} cannot run the agent's sandbox: {reason}")]
    Unfit { worker: String, reason: Unfit },
    #[error("agent {0} already runs a session")]
    Busy(String),
    #[error("the checkout of {branch} failed: {reason}")]
    Checkout { branch: String, reason: String },
    #[error("worker {worker} cannot take a checkout now ({code}): {reason}")]
    WorkerUnavailable { worker: String, code: String, reason: String },
    #[error(
        "{agent} cannot resume its task {task}: {other} holds an overlapping file lease now. Resume it once {other} \
         no longer holds its lease, or reassign {task}"
    )]
    LeaseConflict { agent: String, task: String, other: String },
    #[error("the run is stopping")]
    Closing,
    #[error("the run is paused")]
    RunPaused,
    #[error("agent {agent} is not ready to start on {task}: {why}")]
    NotReady { agent: String, task: String, why: String },
    #[error("the session was stopped before it began")]
    Stopped,
}

/// One running session, as the supervisor steers it.
struct Live {
    generation: u64,
    /// The task it works on.
    task: String,
    ctl: Ctl,
    inbox: mpsc::Sender<String>,
    /// Cancelled when the session's task has wound down.
    gone: CancellationToken,
}

/// How a session starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// A newly claimed task: check out, write the packet, start a session.
    Fresh,
    /// Carry on a stored session.
    Resume(u32),
    /// Carry on, as a new session, the session that finished a task whose work came back:
    /// bring in the latest main, then tell the agent why.
    SentBack(u32),
}

struct Inner {
    ctx: RunCtx,
    link: Arc<dyn WorkerLink>,
    tools: Vec<Arc<dyn ControllerTool>>,
    worker_specs: Vec<ToolSpec>,
    live: Mutex<HashMap<String, Live>>,
    next_generation: Mutex<u64>,
    tracker: TaskTracker,
    /// Fired when the run winds down: no session starts after it.
    closing: CancellationToken,
    /// Agents no online worker can take, reported once until one can.
    unplaced: Mutex<HashSet<String>>,
    /// When the no-alternative warning of each worker was last told by this run.
    evac_told: Mutex<HashMap<String, i64>>,
    /// Serializes a dispatch pass's claims with an agent resuming its paused task, so a task
    /// whose paused owner holds no lease is never handed out as that owner resumes on it.
    leases: Arc<tokio::sync::Mutex<()>>,
}

/// The agents' sessions. Cheap to clone.
#[derive(Clone)]
pub struct Supervisor {
    inner: Arc<Inner>,
}

impl Supervisor {
    /// A supervisor whose agents reach workers through `link` and get `tools` (see
    /// [`super::tools::agent_tools`]) on top of the worker tools.
    #[must_use]
    pub fn new(ctx: RunCtx, link: Arc<dyn WorkerLink>, tools: Vec<Arc<dyn ControllerTool>>) -> Self {
        let worker_specs = andaime_tools::Registry::standard()
            .specs()
            .into_iter()
            .filter(|s| WORKER_TOOLS.contains(&s.name.as_str()))
            .collect();
        Self {
            inner: Arc::new(Inner {
                ctx,
                link,
                tools,
                worker_specs,
                live: Mutex::new(HashMap::new()),
                next_generation: Mutex::new(0),
                tracker: TaskTracker::new(),
                closing: CancellationToken::new(),
                unplaced: Mutex::new(HashSet::new()),
                evac_told: Mutex::default(),
                leases: Arc::default(),
            }),
        }
    }

    /// The run whose agents these are.
    #[must_use]
    pub fn run_id(&self) -> i64 {
        self.inner.ctx.run_id
    }

    /// The project whose agents these are.
    #[must_use]
    pub fn project(&self) -> &str {
        &self.inner.ctx.settings.project
    }

    /// Who of its run waits for an answer now.
    pub(crate) fn schedulers(&self) -> Vec<andaime_agent::SchedulerSnapshot> {
        self.inner.ctx.models.schedulers()
    }

    fn live(&self) -> MutexGuard<'_, HashMap<String, Live>> {
        self.inner.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lock a dispatch pass holds while it decides and claims, and a resume holds while it
    /// makes a paused agent's task active again.
    #[must_use]
    pub fn lease_gate(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.inner.leases)
    }

    /// The agents running a session now.
    #[must_use]
    pub fn running(&self) -> HashSet<String> {
        self.live().keys().cloned().collect()
    }

    /// The tasks the running sessions work on. Until its session has ended, such a task is
    /// not handed out again, whatever its row says.
    #[must_use]
    pub fn working_on(&self) -> HashSet<String> {
        self.live().values().map(|l| l.task.clone()).collect()
    }

    /// Tells the session that works on `task` what the gate found after it sent that back. One that
    /// starts later reads it with the gate's reason.
    pub fn found_late(&self, task: &str, found: &str) {
        let agent = self.live().iter().find(|(_, l)| l.task == task).map(|(agent, _)| agent.clone());
        if let Some(agent) = agent
            && !self.message(&agent, &back::found_late(task, found))
        {
            tracing::warn!(%agent, %task, "what the gate found late did not fit the session's inbox");
        }
    }

    /// Creates the run's agents from its clusters: `builder-01`, `builder-02`, … numbered per
    /// role across clusters. Returns their ids. An agent whose cluster changed, or that no
    /// cluster has any more, has its sandbox removed from its worker (if it is connected): its
    /// next calls carry another sandbox, or none. One that works for another cluster than its own, as
    /// an idle one is lent, stays there while it holds that task: with its own cluster's role it would
    /// lose its sandbox and the tools of that work in the middle of it. Active extras and owner-created agents in a
    /// configured cluster keep their sandbox and row across a restart; extras of a removed
    /// cluster are retired if idle and taskless, and kept otherwise. An agent beyond a number the
    /// owner lowered becomes an extra: it retires now, or once what it holds is finished
    /// ([`Self::retire_surplus`]).
    ///
    /// # Errors
    /// The store failed.
    pub async fn ensure_agents(&self) -> Result<Vec<String>, SupervisorError> {
        let ctx = &self.inner.ctx;
        let mut numbers: HashMap<Role, u32> = HashMap::new();
        let mut ids = Vec::new();
        for cluster in &ctx.settings.clusters {
            let mut there = 0;
            while there < cluster.agents {
                let n = numbers.entry(cluster.role).or_insert(0);
                *n += 1;
                let id = ctx.names.worker_agent(cluster.role, *n);
                let before = ctx.store.agent(&id).await?;
                let cluster = self.works_for(before.as_ref()).await?.unwrap_or(cluster);
                let agent = NewAgent {
                    id: id.clone(),
                    run_id: ctx.run_id,
                    cluster: cluster.id.clone(),
                    role: role_name(cluster.role),
                };
                // An agent another project had under this name, from when all had plain ones, is
                // that project's: this one goes on with the next number.
                if !ctx.store.ensure_configured_agent(agent).await? {
                    continue;
                }
                there += 1;
                if let Some(before) = before.filter(|b| b.cluster != cluster.id) {
                    self.remove_sandbox(&before).await;
                }
                ids.push(id);
            }
        }
        let configured: HashSet<&str> = ctx.settings.clusters.iter().map(|c| c.id.as_str()).collect();
        for gone in ctx.store.agents(ctx.run_id).await? {
            if gone.cluster == CONTROL_CLUSTER || ids.contains(&gone.id) {
                continue;
            }
            match gone.origin {
                AgentOrigin::Extra => {
                    if configured.contains(gone.cluster.as_str()) {
                        continue;
                    }
                    self.remove_sandbox(&gone).await;
                    if ctx.store.retire_extra_agent(&gone.id).await? {
                        ctx.emit(RunEvent::Agent { id: gone.id.clone() });
                    }
                }
                AgentOrigin::Owner => {
                    if !configured.contains(gone.cluster.as_str()) {
                        self.remove_sandbox(&gone).await;
                    }
                }
                AgentOrigin::Configured => {
                    ctx.store.release_configured_agent(&gone.id).await?;
                    if !self.retire_extra(&gone.id).await? && !configured.contains(gone.cluster.as_str()) {
                        self.remove_sandbox(&gone).await;
                    }
                }
            }
        }
        Ok(ids)
    }

    /// The cluster of the task that this agent of the run holds.
    async fn works_for(&self, agent: Option<&AgentRow>) -> Result<Option<&Cluster>, SupervisorError> {
        let ctx = &self.inner.ctx;
        let Some(agent) = agent.filter(|a| a.run_id == ctx.run_id) else { return Ok(None) };
        let Some(id) = &agent.task_id else { return Ok(None) };
        let task = ctx.store.task(id).await?.filter(|t| t.owner.as_deref() == Some(agent.id.as_str()));
        Ok(task.and_then(|t| ctx.settings.clusters.iter().find(|c| c.id == t.cluster)))
    }

    /// Asks the agent's worker, if it has one, to remove the agent's sandbox.
    async fn remove_sandbox(&self, agent: &AgentRow) {
        if let Some(worker) = &agent.worker_id {
            self.inner.link.remove_sandbox(worker, &agent.id).await;
        }
    }

    /// Winds the sessions down for a shutdown: no new session starts, the running ones stop at
    /// their next turn boundary, and those still running after `grace` stop at once. Waits for
    /// all of them. They resume from the journal at the next start.
    pub async fn wind_down(&self, grace: std::time::Duration) {
        self.inner.closing.cancel();
        for live in self.live().values() {
            live.ctl.stop.cancel();
        }
        self.inner.tracker.close();
        if tokio::time::timeout(grace, self.inner.tracker.wait()).await.is_err() {
            tracing::info!(running = self.live().len(), "sessions still running after the grace; stopping them now");
        }
        self.stop_all().await;
    }

    /// Stops every session now (they resume from the journal) and waits for them to end.
    pub async fn stop_all(&self) {
        for live in self.live().values() {
            live.ctl.abort.cancel();
        }
        self.inner.tracker.close();
        self.inner.tracker.wait().await;
    }
}
