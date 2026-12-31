//! The feeder: asks the plan master for more work when a cluster's idle agents outnumber the work
//! that waits for them, or asks it to narrow/release a running task's lease when every ready task
//! is blocked by one — so no agent waits for the overseer's next review or for tomorrow.
//!
//! Rules only: the feeder calls no model. Every ten seconds it builds the shared
//! [`FlowSnapshot`](super::flow::FlowSnapshot) from the same occupancy oracle dispatch, the gate
//! and the pool use. A cluster is fed when what is ready for its idle agents, or soon will be,
//! falls under half of what they could take: the idle agents, as far as the cluster's WIP cap and,
//! for builders, the gate leave room for new work ([`refill`]). It is asked for the difference, a
//! builder cluster for at most the per-request maximum. Research goes past the gate, so its ask
//! follows the idle researchers up to [`RESEARCH_FILL_MAX`]. Nothing is asked while the gate is
//! saturated (builders), the control provider has moved the masters to the worker model, or the
//! cluster's Fill budget is spent.
//!
//! A lease-blocked cluster gets an `Unblock` request only when at least one hard blocker is a
//! `Running` holder (which `narrow_lease`/`release_lease` can act on); gate/sent-back holders,
//! paused holders and unactionable blockers produce one escalation event instead of repeated
//! planner sessions. Gate saturation or a WIP cap produces one `Planning paused` note per
//! episode and clears when the state changes.
//!
//! Cooldown and no-op backoff are keyed per cluster on its own progress (merged tasks, in-flight
//! gate/running/sent-back work, holder lease revisions), never on global task additions, so a
//! planner answering a request does not reset every cluster's backoff. The control cluster is
//! never fed; neither is a run with no tasks yet or one whose planner the owner holds.

mod ask;
mod due;
mod recover;
#[cfg(test)]
mod testkit;

pub(crate) use ask::ASKED_FOR_BUILDS;

use super::flow::{FlowClusterConfig, FlowLimits, FlowSnapshot, configured_clusters};
use super::plan::{PlanAsk, PlanRequest, held};
use super::prove::steers;
use super::supervisor::Supervisor;
use super::{RunCtx, run_paused, wait_while_paused};
use andaime_store::{GateRow, NewEvent, now_ms};
use ask::{escalate_event, feed_event, for_what_is_there, request, throttle_event, unblock_event, unblock_request};
use due::{Action, Memory, due};
use recover::recover_paused;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

/// How often the feeder looks.
const EVERY: Duration = Duration::from_secs(10);

/// Most gate rows read to compute gate pressure.
const GATE_ROWS: u32 = 200;

/// Runs the feeder until shutdown, or until the plan master is gone (a done run).
pub async fn run_feeder(ctx: RunCtx, supervisor: Supervisor, replan: mpsc::Sender<PlanAsk>) {
    let mut events = ctx.events.subscribe();
    // Check at once on (re)start: in-memory requests were lost with the previous controller.
    let mut wait = Duration::ZERO;
    let mut feeder = Feeder {
        limits: FlowLimits::for_run(&ctx),
        configured: configured_clusters(&ctx.settings),
        memory: Memory::default(),
        ctx,
        supervisor,
        replan,
    };
    loop {
        tokio::select! {
            biased;
            () = feeder.ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(wait) => {}
        }
        wait = EVERY;
        // A paused run asks for no work: wait for its resume, or shutdown.
        if !wait_while_paused(&feeder.ctx, &mut events).await {
            return;
        }
        if !feeder.look().await {
            return;
        }
    }
}

/// What the feeder looks at, and what it remembers from look to look. Its steps that send something
/// return `false` once the plan master is gone.
struct Feeder {
    ctx: RunCtx,
    supervisor: Supervisor,
    replan: mpsc::Sender<PlanAsk>,
    limits: FlowLimits,
    configured: Vec<FlowClusterConfig>,
    memory: Memory,
}

impl Feeder {
    /// One look at the run: what is paused is helped on, and every cluster gets what is due for it.
    async fn look(&mut self) -> bool {
        // Bounded automatic recovery of paused tasks: normalize/requeue safe faults and ask
        // the planner to repair or replace packets that need a decision. Runs even while the
        // planner is held; the NeedsRepair branch respects the hold and sends nothing then.
        if !recover_paused(&self.ctx, &self.limits, &self.replan).await {
            return false;
        }
        if held(&self.ctx, &self.ctx.names.planner(1)).await {
            return true;
        }
        let Some(snapshot) = self.snapshot().await else { return true };
        let before = self.memory.clone();
        let actions = due(&snapshot, &self.limits, self.ctx.models.masters_moved(), &mut self.memory, now_ms());
        // A pause landing while the counts are read still enqueues no plan: undo the ask
        // marks and wait for the resume on the next round.
        if run_paused(&self.ctx).await {
            self.memory = before;
            return true;
        }
        let actions = if steers(&self.ctx).await { for_what_is_there(actions) } else { actions };
        for action in actions {
            if !self.act(&snapshot, action).await {
                return false;
            }
        }
        true
    }

    /// The run as it stands; `None` if it cannot be read or has no task yet.
    async fn snapshot(&self) -> Option<FlowSnapshot> {
        let ctx = &self.ctx;
        let (agents, tasks, merged) = match (
            ctx.store.agents(ctx.run_id).await,
            ctx.store.open_tasks(ctx.run_id).await,
            ctx.store.merged_by_cluster(ctx.run_id).await,
        ) {
            (Ok(a), Ok(t), Ok(m)) => (a, t, m),
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                tracing::warn!(error = %e, "the feeder could not read the run");
                return None;
            }
        };
        // Without any task yet, the first plan is on its way.
        if tasks.is_empty() && ctx.store.task_counts(ctx.run_id).await.is_ok_and(|counts| counts.is_empty()) {
            return None;
        }
        let gate_rows = self.gate_rows().await;
        let busy = self.supervisor.running();
        let working = self.supervisor.working_on();
        let limits = FlowLimits::for_run(ctx);
        let mut snapshot = FlowSnapshot::snapshot(
            &tasks,
            &agents,
            &working,
            &busy,
            ctx.settings.lease_policy,
            &limits,
            &gate_rows,
            &self.configured,
            now_ms(),
        );
        snapshot.set_merged(&merged);
        Some(snapshot)
    }

    /// What is in the gate, for its pressure; nothing if it cannot be read.
    async fn gate_rows(&self) -> Vec<GateRow> {
        match self.ctx.store.gate_rows(self.ctx.run_id, GATE_ROWS).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, "the feeder could not read the gate rows");
                Vec::new()
            }
        }
    }

    /// Does one action that is due.
    async fn act(&mut self, snapshot: &FlowSnapshot, action: Action) -> bool {
        let planner = self.ctx.names.planner(1);
        match action {
            Action::Fill { cluster, ask, non_improve } => {
                let Some(c) = snapshot.clusters.get(&cluster) else { return true };
                let now = now_ms();
                let event = feed_event(planner, &cluster, c, ask);
                let req = PlanRequest::fill(&cluster, request(&cluster, c, ask), ask, non_improve, &self.limits, now);
                return self.send(&cluster, req, event, true).await;
            }
            Action::UnblockLease { cluster, holders } => {
                let Some(c) = snapshot.clusters.get(&cluster) else { return true };
                let event = unblock_event(planner, &cluster, c, &holders);
                let req =
                    PlanRequest::unblock(&cluster, unblock_request(&cluster, c, &holders), &self.limits, now_ms());
                return self.send(&cluster, req, event, false).await;
            }
            Action::Throttled { cluster, reason } => {
                let event = throttle_event(planner, &cluster, &reason);
                if let Err(e) = self.ctx.store.add_event(event).await {
                    tracing::warn!(error = %e, "recording a feeder throttle event failed");
                }
            }
            Action::Escalate { cluster, kind } => {
                let Some(c) = snapshot.clusters.get(&cluster) else { return true };
                let event = escalate_event(&cluster, kind, c);
                if let Err(e) = self.ctx.store.add_event(event).await {
                    tracing::warn!(error = %e, "recording a feeder escalation failed");
                }
            }
        }
        true
    }

    /// Sends the plan master a request for `cluster` and records its `event`. One that finds no room is
    /// made again at the next look. `fill`: it counts against the cluster's Fill budget.
    async fn send(&mut self, cluster: &str, req: PlanRequest, event: NewEvent, fill: bool) -> bool {
        match self.replan.try_send(req.into()) {
            Ok(()) => {
                if let Err(e) = self.ctx.store.add_event(event).await {
                    tracing::warn!(error = %e, "recording a feeder event failed");
                }
            }
            Err(TrySendError::Full(_)) => self.memory.forget_action(cluster, fill),
            Err(TrySendError::Closed(_)) => return false,
        }
        true
    }
}
