//! The elastic worker pool: reassigning idle agents between clusters when one cluster has no
//! work and another has more runnable ready tasks than idle agents, and (when
//! `pool_autoscale` is on) adding or re-activating extras in configured clusters and retiring
//! idle extras after a quiet period.
//!
//! With autoscale off, the total stays exactly the sum of the clusters' configured `agents`, the
//! user's budget. Only an agent that is idle, holds no task, runs no session and is not held by
//! the owner moves. Control agents are never part of the pool, and an agent whose cluster needs
//! a sandbox no online worker can run does not move there. The move updates the agent's cluster
//! and role row, removes its old sandbox and, when its worker cannot run the target cluster's
//! sandbox, unplaces it so [`Supervisor::place`] puts it on a fitting worker. The next session
//! reads the agent's row and so gets the target cluster's playbook, role, tools and network
//! profile.
//!
//! With `pool_autoscale`, total agents = configured floor + active extras. Configured and
//! owner-created rows are never retired; only `extra` rows can retire, and only when idle,
//! taskless, unheld and without an open session. Rows are never deleted: retirement stops the
//! row with `pool: retired` so sessions and exec ids stay attached, and re-activation reuses it.
//!
//! Rebalancing is opt-in (`[project] rebalance_agents = true`) and runs every
//! `rebalance_every_secs`. That interval is also the cooldown after a rebalance that moved
//! agents, so work shifting between clusters does not thrash the pool. Each rebalance records an
//! [`Level::Info`] event naming the agents and clusters involved.
//!
//! [`Level::Info`]: andaime_store::Level::Info

mod demand;
mod gather;
mod record;
mod steps;

pub use demand::{ClusterDemand, Move, PoolSnapshot, plan_moves};
pub use record::POOL_EVENT_KIND;

use super::RunCtx;
use super::scale::{ScaleDecision, ScaleState};
use super::supervisor::{Supervisor, SupervisorError};
use andaime_store::StoreError;
use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// What went wrong in a rebalance pass.
#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Supervisor(#[from] SupervisorError),
}

/// One extra agent created by the scaler.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CreatedExtra {
    pub agent: String,
    pub cluster: String,
}

/// What one scale evaluation did, with its per-cluster decisions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScaleOutcome {
    pub reactivated: Vec<super::scale::Reactivation>,
    pub created: Vec<CreatedExtra>,
    pub retired: Vec<super::scale::Retirement>,
    pub decisions: Vec<ScaleDecision>,
}

impl ScaleOutcome {
    /// Whether any agent came or went.
    fn acted(&self) -> bool {
        !self.reactivated.is_empty() || !self.created.is_empty() || !self.retired.is_empty()
    }
}

/// What one rebalance pass did and what it saw when it decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebalanceOutcome {
    pub moves: Vec<Move>,
    pub snapshot: PoolSnapshot,
    /// `None` when autoscale is off or the scale cooldown is not due.
    pub scale: Option<ScaleOutcome>,
}

/// The pool balancer of one run. Cheap to clone.
#[derive(Clone)]
pub struct PoolBalancer {
    ctx: RunCtx,
    supervisor: Supervisor,
    every: Duration,
    last_move: std::sync::Arc<Mutex<Option<Instant>>>,
    rebalance: bool,
    state: std::sync::Arc<Mutex<ScaleState>>,
}

impl PoolBalancer {
    /// A balancer for `ctx` moving agents through `supervisor`, looking every `every` (also the
    /// cooldown after a rebalance moved agents). Direct `pass_at` calls move by default.
    #[must_use]
    pub fn new(ctx: RunCtx, supervisor: Supervisor, every: Duration) -> Self {
        Self {
            ctx,
            supervisor,
            every,
            last_move: std::sync::Arc::new(Mutex::new(None)),
            rebalance: true,
            state: std::sync::Arc::new(Mutex::new(ScaleState::default())),
        }
    }

    /// Whether this balancer also moves idle agents between clusters (`rebalance_agents`).
    #[must_use]
    pub fn with_rebalance(mut self, enabled: bool) -> Self {
        self.rebalance = enabled;
        self
    }

    /// The balancing interval (and cooldown after a move).
    #[must_use]
    pub fn every(&self) -> Duration {
        self.every
    }

    /// The run's clusters' capacity and demand now.
    ///
    /// # Errors
    /// The store failed.
    pub async fn snapshot(&self) -> Result<PoolSnapshot, StoreError> {
        Ok(self.gather().await?.snapshot)
    }

    /// One rebalance pass at the current time.
    ///
    /// # Errors
    /// The store failed or an agent's worker sandbox could not be updated.
    pub async fn pass(&self) -> Result<RebalanceOutcome, PoolError> {
        self.pass_at(Instant::now()).await
    }

    /// One rebalance pass at `now`: takes the supervisor's lease gate (so a dispatch claim, a
    /// move, and a scale action never interleave), checks the cooldowns, plans and applies moves,
    /// then (with `pool_autoscale` due) evaluates and applies scale actions.
    ///
    /// # Errors
    /// The store failed or an agent's worker sandbox could not be updated.
    pub async fn pass_at(&self, now: Instant) -> Result<RebalanceOutcome, PoolError> {
        let ctx = &self.ctx;
        if Self::run_inactive(ctx).await {
            self.reset_quiet_since();
            return Ok(Self::inactive_outcome(ctx.run_id));
        }
        let gate = self.supervisor.lease_gate();
        let _holding = gate.lock().await;
        if Self::run_inactive(ctx).await {
            self.reset_quiet_since();
            return Ok(Self::inactive_outcome(ctx.run_id));
        }
        let gathered = self.gather().await?;
        let moves = self.move_idle(&gathered, now).await?;
        let seen = if moves.is_empty() { gathered } else { self.gather().await? };
        let mut snapshot = seen.snapshot.clone();
        let (mut scale, mut turn) = (None, None);
        if ctx.settings.pool.autoscale && self.scale_is_due(now) {
            turn = Some(ctx.hub.scaling().await);
            let (outcome, after) = self.scale(&seen, now).await?;
            snapshot = after.unwrap_or(snapshot);
            scale = Some(outcome);
        }
        if !moves.is_empty() || scale.as_ref().is_some_and(ScaleOutcome::acted) {
            if let Err(e) = self.supervisor.place().await {
                tracing::warn!(error = %e, "could not place the agents after a pool pass");
            }
            drop(turn);
            if !moves.is_empty() {
                self.record(&moves, &snapshot).await;
            }
        }
        Ok(RebalanceOutcome { moves, snapshot, scale })
    }

    /// Runs until the run shuts down: one pass every `every` (or `pool_scale_every` when that is
    /// shorter and autoscale is on).
    pub async fn run(self) {
        let pool = self.ctx.settings.pool;
        let every = if pool.autoscale { self.every.min(pool.scale_every) } else { self.every };
        let every = if every.is_zero() { Duration::from_secs(1) } else { every };
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                () = self.ctx.shutdown.cancelled() => return,
                _ = tick.tick() => {
                    if let Err(e) = self.pass().await {
                        tracing::warn!(error = %e, "a pool rebalance pass failed");
                    }
                }
            }
        }
    }

    fn inactive_outcome(run_id: i64) -> RebalanceOutcome {
        RebalanceOutcome {
            moves: Vec::new(),
            snapshot: PoolSnapshot { run_id, clusters: Vec::new(), extras: 0, retired_extras: 0, owner_agents: 0 },
            scale: None,
        }
    }

    fn reset_quiet_since(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).quiet_since.clear();
    }

    async fn run_inactive(ctx: &RunCtx) -> bool {
        match ctx.store.run_by_id(ctx.run_id).await {
            Ok(run) => run.is_some_and(|r| r.paused || r.is_done()),
            Err(e) => {
                tracing::warn!(error = %e, "could not read whether the run is active for rebalancing");
                true
            }
        }
    }

    /// The clusters whose agents build nothing.
    fn light(&self) -> BTreeSet<String> {
        self.ctx.settings.clusters.iter().filter(|c| c.is_light()).map(|c| c.id.clone()).collect()
    }
}

#[cfg(test)]
#[path = "pool_tests.rs"]
mod tests;
