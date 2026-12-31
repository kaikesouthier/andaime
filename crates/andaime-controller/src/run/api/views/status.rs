//! What `andaime status` prints.

use crate::overview::{
    GateSetup, RunHealth, WorkerCapacity, load_run_health, pressure_from_limiters, pressure_from_schedulers,
};
use crate::panel::PanelState;
use crate::run::Spend;
use crate::run::usage::{self, RoleUsage};
use andaime_store::{GateState, StoreError, now_ms};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RunStatus {
    pub id: i64,
    pub phase: String,
    pub paused: bool,
    pub started_at: i64,
    /// When the run was done; absent while it runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_at: Option<i64>,
    /// Main's commit when the run was done.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_commit: Option<String>,
    /// Why it is done: `17 tests passed`, or the overseer's summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_summary: Option<String>,
}

/// One entry of the gate's line, in serving order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GateLine {
    pub task: String,
    pub title: String,
    /// `checking` or `queued`.
    pub state: GateState,
    pub since: i64,
    /// How long it has been waiting as of the snapshot, in milliseconds.
    pub age_ms: i64,
}

/// Everything `andaime status` prints.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Status {
    pub project: String,
    /// Whether a run is configured.
    pub configured: bool,
    pub run: Option<RunStatus>,
    /// Tasks by state.
    pub tasks: BTreeMap<String, u32>,
    /// Agents by state.
    pub agents: BTreeMap<String, u32>,
    pub gate: Vec<GateLine>,
    /// Derived run health: overall, issues, gate queue/attempts/rates, agents and open work.
    pub health: RunHealth,
    /// Today's spend of each paid provider.
    pub spend: Vec<Spend>,
    /// Today's (UTC) usage per role; left out when nothing was used.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub usage_by_role: Vec<RoleUsage>,
}

/// What `andaime status` prints, now.
///
/// # Errors
/// The store failed.
pub async fn status_now(st: &PanelState, project: &str) -> Result<Status, StoreError> {
    let project_id = project.to_owned();
    let Some(ctx) = st.projects.run_ctx(project) else {
        return Ok(Status { project: project_id, ..Status::default() });
    };
    let run = ctx.store.run_by_id(ctx.run_id).await?.map(|r| RunStatus {
        id: r.id,
        phase: r.phase,
        paused: r.paused,
        started_at: r.started_at,
        done_at: r.done_at,
        done_commit: r.done_commit,
        done_summary: r.done_summary,
    });
    let tasks: BTreeMap<String, u32> = ctx.store.task_counts(ctx.run_id).await?.into_iter().collect();
    let mut agents: BTreeMap<String, u32> = BTreeMap::new();
    for c in ctx.store.agent_counts(ctx.run_id).await? {
        *agents.entry(c.state).or_default() += c.n;
    }
    let now = now_ms();
    let queue = ctx.store.gate_queue(ctx.run_id).await?;
    let ids: Vec<String> = queue.iter().map(|g| g.task_id.clone()).collect();
    let titles: HashMap<String, String> = ctx.store.task_titles(&ids).await?;
    let gate = queue
        .into_iter()
        .map(|g| {
            let since = g.started_at.unwrap_or(g.entered_at);
            GateLine {
                title: titles.get(&g.task_id).cloned().unwrap_or_default(),
                task: g.task_id,
                state: g.state,
                since,
                age_ms: now.saturating_sub(since).max(0),
            }
        })
        .collect();
    let live = st.hub.live_workers();
    let capacity = WorkerCapacity::of(&live, &ctx.settings.exclude_workers, ctx.settings.sandbox.is_some());
    let mut pressure = pressure_from_limiters(&ctx.models.limiter_snapshots(), None);
    pressure.apply_telemetry(&ctx.models.limit_telemetry());
    pressure.merge(&pressure_from_schedulers(&ctx.models.schedulers()));
    let health =
        load_run_health(&ctx.store, ctx.run_id, GateSetup::of(&ctx.settings), capacity, &pressure, now).await?;
    let usage_by_role = usage::today(&ctx.store, st.overview.config()).await?;
    Ok(Status {
        project: project_id,
        configured: true,
        run,
        tasks,
        agents,
        gate,
        health,
        spend: ctx.models.spend(),
        usage_by_role,
    })
}
