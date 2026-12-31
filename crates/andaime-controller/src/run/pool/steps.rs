//! The two steps of a pass: idle agents move to other clusters, then extras come and go.

use super::demand::{Move, PoolSnapshot, plan_moves};
use super::gather::Gathered;
use super::{CreatedExtra, PoolBalancer, PoolError, ScaleOutcome};
use crate::run::scale::{ScalePlan, ScaleView, plan_scale};
use crate::run::{Capacity, Cluster, ModelRole};
use std::sync::PoisonError;
use std::time::Instant;

impl PoolBalancer {
    /// Moves idle agents to clusters that have more work than agents, unless the last move was a short
    /// time ago. Returns the moves that were made.
    pub(super) async fn move_idle(&self, gathered: &Gathered, now: Instant) -> Result<Vec<Move>, PoolError> {
        let cooling = {
            let last = *self.last_move.lock().unwrap_or_else(PoisonError::into_inner);
            last.is_some_and(|at| now.saturating_duration_since(at) < self.every)
        };
        let planned = if !self.rebalance || cooling {
            Vec::new()
        } else {
            plan_moves(&gathered.snapshot.clusters, &gathered.movable)
        };
        let mut moves = Vec::new();
        for m in planned {
            let Some(agent) = gathered.agents.get(&m.agent) else { continue };
            let Some(cluster) = self.cluster(&m.to) else { continue };
            if self.supervisor.reassign_idle(agent, cluster).await? {
                moves.push(m);
            }
        }
        if !moves.is_empty() {
            *self.last_move.lock().unwrap_or_else(PoisonError::into_inner) = Some(now);
        }
        Ok(moves)
    }

    fn cluster(&self, id: &str) -> Option<&Cluster> {
        self.ctx.settings.clusters.iter().find(|c| c.id == id)
    }

    /// Whether the last scale evaluation is long enough ago.
    pub(super) fn scale_is_due(&self, now: Instant) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.last_scale.is_none_or(|after| now.saturating_duration_since(after) >= self.ctx.settings.pool.scale_every)
    }

    /// Lets extras come and go as `seen` asks for. Returns what was done, and how the pool stands after
    /// it if anything was. The caller has the hub's turn to scale.
    pub(super) async fn scale(
        &self,
        seen: &Gathered,
        now: Instant,
    ) -> Result<(ScaleOutcome, Option<PoolSnapshot>), PoolError> {
        // Read what may fail before advancing the cooldown: headroom reads, the pure
        // plan, and the store actions. `last_scale` moves only after they succeed.
        // Other runs place their agents under the hub's placement lock; hold it from the
        // room snapshot through creating the extras, so a placement cannot take the last
        // free slot in between. First come, first served: a run due at the same time finds
        // the shared room taken and waits for its next due pass.
        let (view, outcome) = {
            let _placing = self.ctx.hub.placing().await;
            let view = self.scale_view(seen).await?;
            let plan = {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                plan_scale(&view, &self.ctx.settings.pool, now, &mut state)
            };
            log_evaluation(&plan, &view.capacity);
            let outcome = self.apply(plan).await?;
            (view, outcome)
        };
        let mut after = None;
        if outcome.acted() {
            // Re-gather after applying so the event and returned snapshot report the
            // post-action counts and rows, not the pre-action view.
            let snapshot = self.gather().await?.snapshot;
            self.record_scale(&outcome, &snapshot, &view.capacity, &view.worker_headroom).await;
            after = Some(snapshot);
        }
        self.state.lock().unwrap_or_else(PoisonError::into_inner).last_scale = Some(now);
        Ok((outcome, after))
    }

    /// All that the plan to scale goes by.
    async fn scale_view(&self, seen: &Gathered) -> Result<ScaleView, PoolError> {
        let ctx = &self.ctx;
        let worker_headroom = self.supervisor.cluster_headrooms(&ctx.settings.clusters).await?;
        let capacity = ctx.models.capacity(ModelRole::Worker);
        let runs = self.supervisor.runs_at_work().await?;
        Ok(ScaleView {
            clusters: seen.snapshot.clusters.clone(),
            extras: seen.extras.clone(),
            cluster_paused: seen.cluster_paused.clone(),
            worker_headroom,
            capacity,
            active_worker_agents: ctx.store.active_worker_agents(&runs).await?,
            at_work: ctx.store.agents_at_work(&runs).await?,
            base_total: seen.base_total,
            gate_saturated: seen.gate_saturated,
            light: self.light(),
            now_ms: andaime_store::now_ms(),
        })
    }

    /// Does what `plan` says: agents that rest first, then new ones, then those that leave.
    async fn apply(&self, plan: ScalePlan) -> Result<ScaleOutcome, PoolError> {
        let mut outcome = ScaleOutcome { decisions: plan.decisions, ..ScaleOutcome::default() };
        for r in plan.reactivate {
            let Some(cluster) = self.cluster(&r.cluster) else { continue };
            if self.supervisor.reactivate_extra(&r.agent, cluster).await? {
                outcome.reactivated.push(r);
            }
        }
        for c in plan.create {
            let Some(cluster) = self.cluster(&c.cluster) else { continue };
            if let Some(agent) = self.supervisor.create_extra(cluster, self.ctx.settings.pool.max_extra).await? {
                outcome.created.push(CreatedExtra { agent, cluster: c.cluster });
            }
        }
        for r in plan.retire {
            if self.supervisor.retire_extra(&r.agent).await? {
                outcome.retired.push(r);
            }
        }
        Ok(outcome)
    }
}

fn log_evaluation(plan: &ScalePlan, capacity: &Capacity) {
    tracing::debug!(
        decisions = ?plan.decisions,
        provider_streams = capacity.streams,
        provider_in_use = capacity.in_use,
        provider_waiting = capacity.waiting,
        provider_longest_wait_ms = capacity.longest_wait_ms,
        "pool scale evaluation"
    );
}
