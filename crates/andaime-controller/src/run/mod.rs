//! A run: the agents, the dispatcher, the merge gate and the oversight that work one project
//! until its done-test passes on main. The design is in `docs/ARCHITECTURE.md`, "Agents, tasks
//! and the merge gate".
//!
//! This file holds only what the parts share. Each part lives in its own file and depends on
//! the others through these types:
//!
//! - `models`, `budget`: the providers, their limiters, scheduler pools and circuit breakers,
//!   the paid provider's dollar budget. They implement [`Models`]. `usage` adds up the day's
//!   tokens per role, for `andaime status` and the Providers page.
//! - `journal`, `host`, `supervisor`, `dispatch`: agents on tasks. The journal stores a
//!   session, the host runs its tool calls (worker tools through the hub, [`ControllerTool`]s
//!   in the controller), the supervisor runs sessions, the dispatcher hands out tasks.
//! - `gate`: the merge gate. `first`: what goes before all other work in every line.
//! - `plan`, `overseer`, `watch`: the plan master, the overseer, and the rules in code with
//!   the watchdogs.
//! - `desk`: the owner's desk, what needs the owner in short cards, and its rules in code.
//! - `api`: the panel's endpoints and live messages for agents, tasks and the gate.
//! - `done`: the rules that end a run, and what stops once it is done.
//! - `window`: the panel's floating windows, an agent's transcript and a worker's agents;
//!   `live`: each agent's turn in flight as it streams, which the transcript shows.

pub mod api;
pub mod budget;
pub mod control;
pub mod desk;
pub mod dispatch;
pub mod done;
pub mod feed;
pub(crate) mod first;
pub mod flow;
pub mod gate;
pub mod helpers;
pub mod host;
pub mod journal;
pub mod known;
pub mod lease;
pub mod lease_tools;
pub mod live;
pub mod live_rpc;
pub mod meter;
pub mod model_hub;
pub mod models;
pub mod names;
mod origin;
pub mod overseer;
pub mod pace;
pub mod pages;
mod pause;
pub mod plan;
pub mod pool;
mod preflight;
pub mod prove;
pub mod reads;
mod reasons;
pub mod repo;
pub mod results;
mod role_models;
pub mod scale;
pub mod search;
pub mod seats;
mod settings;
mod shape;
pub mod shots;
pub(crate) mod shown;
pub(crate) mod skills;
pub mod start;
pub mod supervisor;
#[cfg(test)]
pub(crate) mod testkit;
pub mod tidy;
pub mod tie;
pub mod tools;
mod unchecked;
mod undone;
mod unpaid;
pub mod usage;
pub mod verdict;
pub mod watch;
pub mod window;

pub use andaime_store::HelperLimits;
pub(crate) use pause::{PauseGate, run_paused, wait_while_paused, wait_while_paused_cancel};
pub use role_models::{Capacity, ModelRole, Models, POOL_AGENTS_PER_STREAM, RoleModel, Spend, SpendState, Unavailable};
pub use settings::{CacheMode, Check, Cluster, FlowSettings, GateSettings, RunSettings};

use crate::git::Repos;
use crate::hub::Hub;
use andaime_agent::Role;
use andaime_core::ToolSpec;
use andaime_store::{AgentRow, Store, StoreError};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Snapshot of the tasks live sessions still work on (the supervisor's live map), and the way to tell
/// the one that works on a task something about it.
#[derive(Clone)]
pub struct LiveSessions(Arc<dyn Fn() -> std::collections::HashSet<String> + Send + Sync>, Arc<Tell>);

/// Tells the session on a task what the gate found.
type Tell = dyn Fn(&str, &str) + Send + Sync;

impl LiveSessions {
    /// Wraps a non-blocking provider such as `move || supervisor.working_on()`.
    #[must_use]
    pub fn new(f: impl Fn() -> std::collections::HashSet<String> + Send + Sync + 'static) -> Self {
        Self(Arc::new(f), Arc::new(|_, _| ()))
    }

    /// The same, where `tell` hands a session what the gate found on its task.
    #[must_use]
    pub fn with_tell(self, tell: impl Fn(&str, &str) + Send + Sync + 'static) -> Self {
        Self(self.0, Arc::new(tell))
    }

    /// Tells the session that works on `task`, if there is one, what the gate `found`.
    pub fn tell(&self, task: &str, found: &str) {
        (self.1)(task, found);
    }

    /// No live session works on anything (tests, or a run without a supervisor).
    #[must_use]
    pub fn none() -> Self {
        Self::new(std::collections::HashSet::new)
    }

    /// The tasks live sessions still work on now.
    #[must_use]
    pub fn working_on(&self) -> std::collections::HashSet<String> {
        (self.0)()
    }
}

impl Default for LiveSessions {
    fn default() -> Self {
        Self::none()
    }
}

/// What changed in a run, for the parts that wait on each other and for the panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunEvent {
    /// A task changed state or data.
    Task { id: String },
    /// An agent changed state or activity.
    Agent { id: String },
    /// The gate queue changed.
    Gate,
    /// Tasks were added, split or re-planned.
    Plan,
    /// An agent needs the overseer: parked, too many send-backs, flagged by the watchdogs.
    Escalation { agent: String, reason: String },
    /// The run was paused or resumed, or its phase moved.
    Run,
    /// A question for the owner is on the desk.
    Desk,
    /// An outcome that did not work before works on main.
    Works { outcome: String },
}

/// Everything a part of the run needs. Cheap to clone.
#[derive(Clone)]
pub struct RunCtx {
    /// The store in the hands of this run ([`Store::for_run`]): what a part of the run records
    /// through it is the run's news, and the news it reads there is the run's or everyone's.
    pub store: Store,
    pub hub: Arc<Hub>,
    pub repos: Arc<Repos>,
    pub models: Arc<dyn Models>,
    pub settings: Arc<RunSettings>,
    pub run_id: i64,
    /// What the run's agents are called.
    pub names: names::Names,
    pub events: broadcast::Sender<RunEvent>,
    pub shutdown: CancellationToken,
    /// Each agent's turn in flight, for watching it think.
    pub live: Arc<live::LiveTurns>,
    /// What was found out about the last commits of main.
    pub known: Arc<known::Known>,
}

impl RunCtx {
    /// The run's agent that a caller means by `id`, which may leave the project's prefix out.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn agent_called(&self, id: &str) -> Result<Option<AgentRow>, StoreError> {
        let full = self.names.called(id);
        for name in [id, full.as_str()] {
            if let Some(agent) = self.store.agent(name).await?.filter(|a| a.run_id == self.run_id) {
                return Ok(Some(agent));
            }
        }
        Ok(None)
    }

    /// Tells the other parts; no listener is fine.
    pub fn emit(&self, event: RunEvent) {
        let _ = self.events.send(event);
    }
}

/// Who calls a controller tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub agent: String,
    pub session: u32,
    pub role: Role,
    pub task: Option<String>,
}

/// A tool that runs in the controller, such as `finish`, `note`, `add_tasks` or `verdict`.
#[async_trait]
pub trait ControllerTool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// Whether it only reads, so several calls of one answer may run at once.
    fn read_only(&self) -> bool {
        false
    }
    /// Runs one call. `exec_id` is stable across restarts, as long as the agent stays on its worker: a repeat must
    /// not act twice.
    async fn call(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> andaime_agent::HostResult;
}

#[cfg(test)]
mod tests;
