//! The flow of a run as a planner is told it: what could run now, and how full the merge gate is.

use crate::run::RunCtx;
use crate::run::flow::{ClusterFlow, FlowLimits, FlowSnapshot, GatePressure, configured_clusters};
use andaime_store::{AgentRow, TaskRow, now_ms};
use std::collections::HashSet;

/// Most rows of the gate read for the packet's flow summary.
const PACKET_GATE_ROWS: u32 = 200;

/// The flow summary's snapshot: what is runnable, what the gate holds and how full it is, with
/// the gate capped by the workers that can host it now.
pub(super) async fn snapshot(
    ctx: &RunCtx,
    tasks: &[TaskRow],
    agents: &[AgentRow],
    working: &HashSet<String>,
) -> FlowSnapshot {
    let s = &ctx.settings;
    let limits = FlowLimits::for_run(ctx);
    let gate_rows = ctx.store.gate_rows(ctx.run_id, PACKET_GATE_ROWS).await.unwrap_or_default();
    let configured = configured_clusters(s);
    let busy = HashSet::new();
    FlowSnapshot::snapshot(tasks, agents, working, &busy, s.lease_policy, &limits, &gate_rows, &configured, now_ms())
}

/// Flow summary: what is runnable, what the gate holds and how full it is. The planner sees
/// the same truth as the feeder and dispatcher instead of an empty-looking task list.
pub(super) async fn now(ctx: &RunCtx, tasks: &[TaskRow], agents: &[AgentRow], working: &HashSet<String>) -> String {
    let flow = snapshot(ctx, tasks, agents, working).await;
    let clusters: String = flow.clusters.values().map(cluster_line).collect();
    format!("\n## Flow now\n\n{}{clusters}", gate_line(&flow.gate))
}

fn gate_line(g: &GatePressure) -> String {
    format!(
        "- Gate: queue {}/{} (queued {}, checking {}), gate WIP {}/{}, oldest wait {}s, EWMA round {}s, ETA {}s, \
         merged 15m {} / 60m {}, sent back 60m {}{}\n",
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
    )
}

fn cluster_line(c: &ClusterFlow) -> String {
    let wip_limit = if c.wip_limit == u32::MAX { "unlimited".to_owned() } else { c.wip_limit.to_string() };
    format!(
        "- `{}` ({}): idle {} (pinned {}, unplaced {}), ready {} (runnable {}, deferred by gate WIP {}, \
         lease-blocked {}, gate-blocked {}, paused-blocked {}, working {}), running {}, gate {}, sent_back {}, \
         waiting {} (soon {}), paused {}, open {} (gate-bound {}, research {}), WIP {}/{}\n",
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
    )
}
