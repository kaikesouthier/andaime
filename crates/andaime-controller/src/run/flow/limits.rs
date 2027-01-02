//! How much may be under way at once: in the gate, in a cluster and in the plan.

use crate::config::{MAX_GATE_PARALLELISM, MAX_GATE_PER_WORKER};
use crate::run::dispatch::priority_of;
use crate::run::first::urgent;
use crate::run::{RunCtx, RunSettings};
use andaime_agent::{Priority, Role};
use andaime_store::{RecoveryLimits, TaskRow};

/// The most attempts one batch may hold (`gate_batch_size` is validated 1..=8).
const MAX_GATE_BATCH_SIZE: u32 = 8;
/// Default maximum open gate entries (queued + checking); 0 means `max(2, 2 * parallelism * batch_size)`.
pub const DEFAULT_GATE_QUEUE_LIMIT: u32 = 0;
/// Default maximum build tasks in `Running + Gate + SentBack`; 0 means `queue_limit + parallelism`, and the
/// project's builders on top.
pub const DEFAULT_GATE_WIP_LIMIT: u32 = 0;
/// Default per-cluster WIP cap per configured agent (`Ready + Running + Gate + SentBack`); 0 off.
pub const DEFAULT_CLUSTER_WIP_PER_AGENT: u32 = 2;
/// Default most tasks one feeder Fill request asks for.
pub const DEFAULT_PLAN_FILL_MAX_TASKS: usize = 8;
/// Default `path`/`normal` quota per Fill request; the rest default to `improve`.
pub const DEFAULT_PLAN_FILL_NON_IMPROVE: usize = 2;
/// Default base cooldown per cluster after a Fill request, in milliseconds.
pub const DEFAULT_PLAN_FILL_COOLDOWN_MS: i64 = 300_000;
/// Default ceiling of the no-op backoff, in milliseconds: thirty minutes.
pub const DEFAULT_PLAN_FILL_MAX_COOLDOWN_MS: i64 = 30 * 60 * 1_000;
/// Default Fill request budget of one cluster per rolling hour; 0 disables feeder fills.
pub const DEFAULT_PLAN_FILL_REQUESTS_PER_HOUR: u32 = 12;
/// Default number of pending (waiting) plan requests.
pub const DEFAULT_PLAN_QUEUE_MAX: usize = 4;

/// Default concurrent planner sessions (capped by [`crate::run::plan::MAX_PLANNERS`]).
pub const DEFAULT_PLAN_MAX_PLANNERS: usize = 2;
/// Default planner session turn ceiling (never above the run's `max_turns`).
pub const DEFAULT_PLAN_MAX_TURNS: u32 = 40;
/// How long a queued Fill or Unblock request stays valid, in milliseconds.
pub const DEFAULT_PLAN_FILL_EXPIRES_MS: i64 = 10 * 60 * 1_000;
/// Default gate stall alert threshold, in milliseconds.
pub const DEFAULT_GATE_STALL_MS: i64 = 20 * 60 * 1_000;
/// Default target gate wait before the gate counts as saturated, in milliseconds.
pub const DEFAULT_TARGET_GATE_WAIT_MS: i64 = 30 * 60 * 1_000;
/// Default extra WIP allowed for repair/replacement batches; 0 means `max(2, parallelism)`.
pub const DEFAULT_REPAIR_HEADROOM: u32 = 0;
/// Default bounded automatic reissues/repairs per task/lineage before escalation.
pub const DEFAULT_MAX_REISSUES_PER_LINEAGE: u32 = 2;
/// Default delay before a paused task is eligible for automatic recovery, in milliseconds.
pub const DEFAULT_PAUSED_REPAIR_AFTER_MS: i64 = 30_000;

/// The flow-control knobs. Defaults are stable constants until the configuration exposes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlowLimits {
    /// `gate_parallelism` from the run settings (1 to [`MAX_GATE_PARALLELISM`]).
    pub gate_parallelism: u32,
    /// `gate_batch_size` from the run settings (1 to 8): how many ready gate attempts may land
    /// together. 1 means unbatched.
    pub gate_batch_size: u32,
    /// `gate_per_worker` from the run settings (1 to [`MAX_GATE_PER_WORKER`]): how many gate
    /// attempts one worker may check at once.
    pub gate_per_worker: u32,
    /// Effective gate concurrency when the eligible workers are known:
    /// `min(gate_parallelism, eligible_workers * gate_per_worker)`. 0 means not computed.
    pub gate_effective_cap: u32,
    /// Maximum open gate entries (`queued + checking`); 0 = automatic.
    pub gate_queue_limit: u32,
    /// Maximum build tasks in `Running + Gate + SentBack`; 0 = automatic.
    pub gate_wip_limit: u32,
    /// The project's builders, those that the pool may add too: without a `gate_wip_limit` all of them may
    /// be at work while the gate's queue is full.
    pub builders: u32,
    /// Extra WIP allowed for a split/reissue/repair batch that adds more ready work than it
    /// frees; 0 means `max(2, gate_parallelism)`.
    pub repair_headroom: u32,
    /// Per-cluster `Ready + Running + Gate + SentBack` cap per configured agent; 0 disables.
    pub cluster_wip_per_agent: u32,
    /// Most tasks one feeder Fill request asks for.
    pub plan_fill_max_tasks: usize,
    /// Most `path`/`normal` tasks one Fill request may add.
    pub plan_fill_non_improve: usize,
    /// Base per-cluster cooldown after a request, in milliseconds.
    pub plan_fill_cooldown_ms: i64,
    /// Maximum no-op backoff cooldown, in milliseconds.
    pub plan_fill_max_cooldown_ms: i64,
    /// Fill requests one cluster may make per rolling hour; 0 disables them.
    pub plan_fill_requests_per_hour: u32,
    /// Most plan requests that may wait at once.
    pub plan_queue_max: usize,
    /// Most concurrent planner sessions.
    pub plan_max_planners: usize,
    /// Planner session turn ceiling (clamped by the run's `max_turns`).
    pub plan_max_turns: u32,
    /// How long a queued Fill or Unblock request stays valid, in milliseconds.
    pub plan_fill_expires_ms: i64,
    /// Gate stall alert threshold, in milliseconds.
    pub gate_stall_ms: i64,
    /// Target gate wait before saturation, in milliseconds.
    pub target_gate_wait_ms: i64,
    /// Most bounded automatic reissues/repair requests per task/lineage before escalation.
    pub max_reissues_per_lineage: u32,
    /// How long a paused task waits before automatic recovery touches it, in milliseconds.
    pub paused_repair_after_ms: i64,
}

impl Default for FlowLimits {
    fn default() -> Self {
        Self {
            gate_parallelism: 1,
            gate_batch_size: 1,
            gate_per_worker: 1,
            gate_effective_cap: 0,
            gate_queue_limit: DEFAULT_GATE_QUEUE_LIMIT,
            gate_wip_limit: DEFAULT_GATE_WIP_LIMIT,
            builders: 0,
            repair_headroom: DEFAULT_REPAIR_HEADROOM,
            cluster_wip_per_agent: DEFAULT_CLUSTER_WIP_PER_AGENT,
            plan_fill_max_tasks: DEFAULT_PLAN_FILL_MAX_TASKS,
            plan_fill_non_improve: DEFAULT_PLAN_FILL_NON_IMPROVE,
            plan_fill_cooldown_ms: DEFAULT_PLAN_FILL_COOLDOWN_MS,
            plan_fill_max_cooldown_ms: DEFAULT_PLAN_FILL_MAX_COOLDOWN_MS,
            plan_fill_requests_per_hour: DEFAULT_PLAN_FILL_REQUESTS_PER_HOUR,
            plan_queue_max: DEFAULT_PLAN_QUEUE_MAX,
            plan_max_planners: DEFAULT_PLAN_MAX_PLANNERS,
            plan_max_turns: DEFAULT_PLAN_MAX_TURNS,
            plan_fill_expires_ms: DEFAULT_PLAN_FILL_EXPIRES_MS,
            gate_stall_ms: DEFAULT_GATE_STALL_MS,
            target_gate_wait_ms: DEFAULT_TARGET_GATE_WAIT_MS,
            max_reissues_per_lineage: DEFAULT_MAX_REISSUES_PER_LINEAGE,
            paused_repair_after_ms: DEFAULT_PAUSED_REPAIR_AFTER_MS,
        }
    }
}

impl FlowLimits {
    /// The limits for a run, deriving what exists in [`RunSettings`] today. This is the single
    /// wiring point for the new `[project]` knobs: once they are on `RunSettings`, copy them here.
    #[must_use]
    pub fn for_settings(settings: &RunSettings) -> Self {
        let f = settings.flow;
        Self {
            gate_parallelism: settings.gate_parallelism.clamp(1, MAX_GATE_PARALLELISM),
            gate_batch_size: settings.gate_batch_size.clamp(1, MAX_GATE_BATCH_SIZE),
            gate_per_worker: settings.gate_per_worker.clamp(1, MAX_GATE_PER_WORKER),
            gate_effective_cap: 0,
            gate_queue_limit: f.gate_queue_limit,
            gate_wip_limit: f.gate_wip_limit,
            builders: builders(settings),
            repair_headroom: f.repair_headroom,
            cluster_wip_per_agent: f.cluster_wip_per_agent,
            plan_fill_max_tasks: f.plan_fill_max_tasks.max(1),
            plan_fill_non_improve: f.plan_fill_non_improve,
            plan_fill_cooldown_ms: f.plan_fill_cooldown_ms.max(0),
            plan_fill_max_cooldown_ms: f.plan_fill_max_cooldown_ms.max(f.plan_fill_cooldown_ms.max(0)),
            plan_fill_requests_per_hour: f.plan_fill_requests_per_hour,
            plan_queue_max: f.plan_queue_max.max(1),
            plan_max_planners: f.plan_max_planners.clamp(1, 8),
            plan_max_turns: f.plan_max_turns.max(1),
            plan_fill_expires_ms: f.plan_fill_expires_ms.max(1_000),
            gate_stall_ms: f.gate_stall_ms.max(1_000),
            target_gate_wait_ms: f.target_gate_wait_ms.max(1_000),
            max_reissues_per_lineage: f.max_reissues_per_lineage,
            paused_repair_after_ms: f.paused_repair_after_ms.max(1_000),
        }
    }

    /// The limits of `ctx`'s run: [`FlowLimits::for_settings`], with the gate concurrency capped
    /// by the live workers that can host its merge gate now.
    #[must_use]
    pub fn for_run(ctx: &RunCtx) -> Self {
        let live = ctx.hub.live_workers();
        let eligible = crate::run::gate::eligible_count(&live, &ctx.settings);
        Self::for_settings(&ctx.settings).with_eligible_workers(eligible)
    }

    /// The gate batch size in effect (`gate_batch_size` clamped to 1..=8).
    #[must_use]
    pub fn batch_size(&self) -> u32 {
        self.gate_batch_size.clamp(1, MAX_GATE_BATCH_SIZE)
    }

    /// The effective gate concurrency: the configured parallelism capped by the eligible
    /// workers' room when that is known.
    #[must_use]
    pub fn effective_cap(&self) -> u32 {
        let configured = self.gate_parallelism.clamp(1, MAX_GATE_PARALLELISM);
        if self.gate_effective_cap == 0 { configured } else { self.gate_effective_cap.clamp(1, configured) }
    }

    /// These limits with the gate concurrency capped by `eligible_workers` as the gate scheduler
    /// admits it: `min(gate_parallelism, max(1, eligible_workers * gate_per_worker))`.
    #[must_use]
    pub fn with_eligible_workers(mut self, eligible_workers: u32) -> Self {
        let configured = self.gate_parallelism.clamp(1, MAX_GATE_PARALLELISM);
        let per_worker = self.gate_per_worker.clamp(1, MAX_GATE_PER_WORKER);
        let room = eligible_workers.saturating_mul(per_worker).max(1);
        self.gate_effective_cap = configured.min(room);
        self
    }

    /// The effective maximum number of open gate entries (queued + checking): a round in flight
    /// (`parallelism * batch_size`) plus a waiting buffer of the same size.
    #[must_use]
    pub fn queue_limit(&self) -> u32 {
        if self.gate_queue_limit > 0 {
            self.gate_queue_limit
        } else {
            let parallelism = self.gate_parallelism.clamp(1, MAX_GATE_PARALLELISM);
            parallelism.saturating_mul(self.batch_size()).saturating_mul(2).max(2)
        }
    }

    /// The effective maximum number of build tasks in `Running + Gate + SentBack`.
    #[must_use]
    pub fn wip_limit(&self) -> u32 {
        if self.gate_wip_limit > 0 {
            self.gate_wip_limit
        } else {
            let gate = self.queue_limit().saturating_add(self.gate_parallelism.clamp(1, MAX_GATE_PARALLELISM));
            gate.saturating_add(self.builders)
        }
    }

    /// How many build tasks may be under way when `task` begins. What is urgent waits for none of them, and work that
    /// a goal waits for has a quarter of the limit more, which nothing else may use. Seen live: sixty small
    /// improvements that could not land yet filled the limit, and two pages that a goal waited for had not begun after
    /// two days.
    #[must_use]
    pub fn wip_limit_for(&self, task: &TaskRow) -> u32 {
        let limit = self.wip_limit();
        if urgent(task) {
            u32::MAX
        } else if priority_of(&task.priority) <= Priority::Path {
            limit.saturating_add(limit / 4)
        } else {
            limit
        }
    }

    /// Extra WIP allowed for a split/reissue/repair batch; `max(2, parallelism)` when unset.
    #[must_use]
    pub fn repair_headroom(&self) -> u32 {
        if self.repair_headroom > 0 {
            self.repair_headroom
        } else {
            self.gate_parallelism.clamp(1, MAX_GATE_PARALLELISM).max(2)
        }
    }

    /// The bounded paused-task recovery limits derived from these flow knobs.
    #[must_use]
    pub fn recovery_limits(&self) -> RecoveryLimits {
        RecoveryLimits {
            max_reissues_per_lineage: self.max_reissues_per_lineage,
            paused_retry_after_ms: self.paused_repair_after_ms,
        }
    }

    /// The per-cluster WIP cap for a cluster with `configured_agents` configured agents.
    /// `u32::MAX` when the cap is disabled (the knob is 0) or no agents are configured.
    #[must_use]
    pub fn cluster_wip_limit(&self, configured_agents: u32) -> u32 {
        if self.cluster_wip_per_agent == 0 || configured_agents == 0 {
            u32::MAX
        } else {
            configured_agents.saturating_mul(self.cluster_wip_per_agent)
        }
    }

    /// The planner session turn ceiling, never above `settings_max_turns`.
    #[must_use]
    pub fn planner_turns(&self, settings_max_turns: u32) -> u32 {
        let cap = if self.plan_max_turns == 0 { u32::MAX } else { self.plan_max_turns };
        settings_max_turns.max(1).min(cap)
    }

    /// The maximum concurrent planner sessions, clamped to `1..=MAX_PLANNERS`.
    #[must_use]
    pub fn max_planners(&self) -> usize {
        self.plan_max_planners.clamp(1, crate::run::plan::MAX_PLANNERS)
    }
}

/// The agents of `settings` that build, with those the pool may add.
pub(super) fn builders(settings: &RunSettings) -> u32 {
    let extra = if settings.pool.autoscale { settings.pool.max_extra } else { 0 };
    settings.clusters.iter().filter(|c| c.role == Role::Builder).map(|c| c.agents).fold(extra, u32::saturating_add)
}
