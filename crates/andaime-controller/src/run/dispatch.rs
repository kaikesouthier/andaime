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

mod across;
mod assign;
mod blockers;
pub(super) mod landing;
mod pass;

pub use super::lease::{declares_lease, holds_lease, lease_conflict, occupies};
pub use andaime_store::lease::{leases_overlap, literal_prefix};
pub use assign::{Pick, assign, assign_with_limits, initial_gate_wip, priority_of};
pub use blockers::{
    Blocker, BlockerSummary, LeaseHolder, RiskBlocker, TaskBlocker, analyze_blockers, analyze_blockers_with_limits,
};

use super::gate::GateControl;
use super::host::WorkerLink;
use super::supervisor::{Supervisor, SupervisorError};
use super::{RunCtx, RunEvent};
use andaime_store::StoreError;
use futures::StreamExt;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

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

    /// Announces what the pass did itself.
    fn announce(&mut self, ctx: &RunCtx, event: RunEvent) {
        self.own.push(event.clone());
        ctx.emit(event);
    }

    /// Waits for an event that can make a task dispatchable.
    async fn next_wake(&mut self) -> Wake {
        loop {
            match self.events.recv().await {
                Ok(RunEvent::Escalation { .. } | RunEvent::Desk | RunEvent::Works { .. }) => {}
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
mod tests;
