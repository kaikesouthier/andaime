//! What a project is configured to: its checks, its gate, its clusters and its limits.

use super::{pages, scale};
use crate::sandbox::{NoSandbox, SandboxPlan};
use andaime_agent::{LadderConfig, Role};
use andaime_proto::Sandbox;
use andaime_store::{HelperLimits, LeasePolicy};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// One check of the merge gate: a shell command run on the merged tree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub command: String,
    pub timeout_secs: u32,
    /// Run this check at `finish` on a clean checkout of the pushed head, before the gate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pre_gate: bool,
    /// `finish` leaves the check out when the change touches nothing but these files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    /// `Some(Off)` opts this check out of the gate cache; `None` inherits `[project.gate] cache`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheMode>,
}

impl Check {
    /// Whether agents should leave this check to the gate: it may take longer than a few minutes.
    #[must_use]
    pub fn long(&self) -> bool {
        const FEW_MINUTES: u32 = 300;
        !self.pre_gate && self.timeout_secs > FEW_MINUTES
    }
}

/// Whether passing gate checks are remembered and reused on an exact tree/base/environment match.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
    #[default]
    Off,
    Run,
}

/// The `[project.gate]` knobs: finish-time preflight and the verified check cache. All off by
/// default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateSettings {
    pub pre_gate: bool,
    pub pre_gate_done_test: bool,
    pub pre_gate_timeout_secs: u32,
    /// The checks that only `finish` runs: the gate covers what they look at with others.
    pub at_finish: Vec<Check>,
    pub cache: CacheMode,
    pub toolchain_probe: Option<String>,
    /// The files and folders that the owner keeps to themself: no change of them is merged.
    pub owned: Vec<String>,
    /// The tasks the owner hands in keep their words and their test ([`crate::run::plan::as_written`]).
    pub as_written: bool,
    /// Agents only read, and write nothing but answers in these folders ([`reads`](super::reads)).
    pub fills_in: Vec<String>,
    /// Whether an agent reviews each piece before it is merged; off only where the owner's check decides.
    pub reviewer: bool,
}

impl Default for GateSettings {
    fn default() -> Self {
        Self {
            pre_gate: false,
            pre_gate_done_test: false,
            pre_gate_timeout_secs: 300,
            at_finish: Vec::new(),
            cache: CacheMode::Off,
            toolchain_probe: None,
            owned: Vec::new(),
            as_written: false,
            fills_in: Vec::new(),
            reviewer: true,
        }
    }
}

/// The flow-control knobs: gate admission, feeder fill requests and paused-task recovery.
/// Defaults are the constants in [`flow`](crate::run::flow).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlowSettings {
    pub gate_wip_limit: u32,
    pub gate_queue_limit: u32,
    pub repair_headroom: u32,
    pub cluster_wip_per_agent: u32,
    pub plan_fill_max_tasks: usize,
    pub plan_fill_non_improve: usize,
    pub plan_fill_cooldown_ms: i64,
    pub plan_fill_max_cooldown_ms: i64,
    pub plan_fill_requests_per_hour: u32,
    pub plan_queue_max: usize,
    pub plan_max_planners: usize,
    pub plan_max_turns: u32,
    pub plan_fill_expires_ms: i64,
    pub gate_stall_ms: i64,
    pub target_gate_wait_ms: i64,
    pub max_reissues_per_lineage: u32,
    pub paused_repair_after_ms: i64,
    /// The most documents of the first wave ([`prove::wave`](super::prove::wave)); 0: the project begins without one.
    pub wave_tasks: u32,
    /// Whether somebody who saw nothing of a test tries it too ([`prove::outsider`]), and somebody looks for the cause
    /// alone where work brings no new step ([`prove::cause`]).
    pub second_opinion: bool,
}

impl Default for FlowSettings {
    fn default() -> Self {
        let f = crate::run::flow::FlowLimits::default();
        Self {
            gate_wip_limit: f.gate_wip_limit,
            gate_queue_limit: f.gate_queue_limit,
            repair_headroom: f.repair_headroom,
            cluster_wip_per_agent: f.cluster_wip_per_agent,
            plan_fill_max_tasks: f.plan_fill_max_tasks,
            plan_fill_non_improve: f.plan_fill_non_improve,
            plan_fill_cooldown_ms: f.plan_fill_cooldown_ms,
            plan_fill_max_cooldown_ms: f.plan_fill_max_cooldown_ms,
            plan_fill_requests_per_hour: f.plan_fill_requests_per_hour,
            plan_queue_max: f.plan_queue_max,
            plan_max_planners: f.plan_max_planners,
            plan_max_turns: f.plan_max_turns,
            plan_fill_expires_ms: f.plan_fill_expires_ms,
            gate_stall_ms: f.gate_stall_ms,
            target_gate_wait_ms: f.target_gate_wait_ms,
            max_reissues_per_lineage: f.max_reissues_per_lineage,
            paused_repair_after_ms: f.paused_repair_after_ms,
            wave_tasks: 0,
            second_opinion: false,
        }
    }
}

/// Agents of one role, one playbook and one network profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cluster {
    pub id: String,
    /// [`Role::Builder`], [`Role::Researcher`] or [`Role::Auditor`].
    pub role: Role,
    pub agents: u32,
    pub playbook: andaime_agent::Playbook,
    pub network_profile: String,
}

impl Cluster {
    /// Whether its agents build nothing: they read, look things up and write.
    #[must_use]
    pub fn is_light(&self) -> bool {
        self.role == Role::Researcher
    }
}

/// What a run needs from the configuration, validated.
#[derive(Clone, Debug)]
pub struct RunSettings {
    /// The project: also its repository's name.
    pub project: String,
    /// What the plan master turns into tasks.
    pub goal: String,
    /// What every change must meet. A task is given the sections for its files.
    pub standards: Option<andaime_agent::Playbook>,
    /// Which files show on a page someone has to look at.
    pub pages: pages::Pages,
    /// The command that says the project is done, run on main.
    pub done_test: Option<String>,
    pub checks: Vec<Check>,
    pub clusters: Vec<Cluster>,
    /// Workers no agent runs on (the controller's own machine).
    pub exclude_workers: Vec<String>,
    /// Send-backs before the overseer decides.
    pub max_send_backs: u32,
    /// The run-level lease model: legacy (every task serial, the default) or optimistic.
    pub lease_policy: LeasePolicy,
    /// Merge-conflict send-backs before a task is held; 0 means `max_send_backs`.
    pub max_conflict_send_backs: u32,
    /// How many merge gate attempts may run at once (1..=8; 1 is serial).
    pub gate_parallelism: u32,
    /// How many ready gate attempts may land together after one run of the checks (1..=8). With 1
    /// every landing makes the other attempts start over (see `gate::scheduler`).
    pub gate_batch_size: u32,
    /// How many gate attempts one worker may check at once (`project.gate_per_worker`).
    pub gate_per_worker: u32,
    /// The merge gate's preflight and cache knobs, off by default (`[project.gate]`).
    pub gate: GateSettings,
    /// Flow-control knobs (`[project]`): admission, feeder filling and paused-task recovery.
    pub flow: FlowSettings,
    /// The overseer reviews this often, when something changed.
    pub review_every: Duration,
    /// Good turns before a session gives up.
    pub max_turns: u32,
    /// Compact past this share of the context window, in percent.
    pub compact_at_pct: u8,
    pub ladder: LadderConfig,
    /// Agents' sandboxes, when `[sandbox]` is on: every call of a cluster's agent on a worker
    /// then runs in its sandbox, and never without it.
    pub sandbox: Option<SandboxPlan>,
    /// Dynamic pool limits; off by default (`pool.autoscale`).
    pub pool: scale::PoolSettings,
    /// Helper task switch and caps; off by default (`project.helper_tasks`).
    pub helpers: HelperLimits,
    /// Who looks at what is finished (`[critic]`).
    pub critic: crate::config::CriticSection,
}

impl RunSettings {
    /// Whether `done_test` is one of the gate's own long checks: the gate runs it, and nobody waits
    /// for it before.
    #[must_use]
    pub fn left_to_the_gate(&self, done_test: &str) -> bool {
        self.checks.iter().any(|check| check.long() && check.command.trim() == done_test.trim())
    }

    /// The sandbox every worker call of `agent`, of cluster `cluster`, carries: `None` when
    /// sandboxes are off.
    ///
    /// # Errors
    /// Sandboxes are on and the agent can have none (its cluster or its profile is not
    /// configured): it must then run nothing.
    pub fn agent_sandbox(&self, agent: &str, cluster: &str) -> Result<Option<Sandbox>, NoSandbox> {
        let Some(plan) = &self.sandbox else { return Ok(None) };
        let cluster =
            self.clusters.iter().find(|c| c.id == cluster).ok_or_else(|| NoSandbox::NoCluster(cluster.to_owned()))?;
        plan.sandbox(agent, &cluster.network_profile).map(Some)
    }
}
