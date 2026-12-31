//! `[project]`: what is built, by whose rules, and how much of it at once.

use super::gate::{CheckSection, GateSection, default_phases};
use super::roles::RolesSection;
use super::team::ClusterConfig;
use super::{ConfigError, invalid};
use crate::run::pages::Pages;
use crate::run::scale::MAX_POOL_EXTRA;
use crate::run::{FlowSettings, scale};
use andaime_agent::Role;
use andaime_provider::Share;
use andaime_store::LeasePolicy;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Where a project's configuration came from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ProjectSource {
    /// The legacy inline `[project]`/`[[clusters]]` of `andaime.toml`.
    #[default]
    Legacy,
    /// A per-project file, normally `<data_dir>/projects/<id>/project.toml`.
    File(PathBuf),
}

/// One project's configuration: the legacy `[project]` + `[[clusters]]` fields, plus optional
/// per-project `[roles]` overrides. It carries no provider definitions or secrets: those stay in
/// the global [`Config`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    pub project: ProjectSection,
    pub clusters: Vec<ClusterConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<RolesSection>,
    /// The folder playbooks are named relative to. Not a key of the file.
    #[serde(skip)]
    pub base_dir: PathBuf,
    /// Where this configuration was read from. Not a key of the file.
    #[serde(skip)]
    pub source: ProjectSource,
}

impl ProjectConfig {
    /// The project id/slug (`[project] name`).
    #[must_use]
    pub fn id(&self) -> &str {
        &self.project.name
    }

    /// The configuration's source path, for a file-backed project.
    #[must_use]
    pub fn source_path(&self) -> Option<&Path> {
        match &self.source {
            ProjectSource::Legacy => None,
            ProjectSource::File(path) => Some(path),
        }
    }
}

/// A named lease model fails parsing with its configuration key so the error names
/// `project.lease_model` (serde's plain enum error only names the variant).
fn deserialize_lease_model<'de, D>(deserializer: D) -> Result<LeasePolicy, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    match value.as_str() {
        "legacy" => Ok(LeasePolicy::Legacy),
        "optimistic" => Ok(LeasePolicy::Optimistic),
        other => Err(serde::de::Error::custom(format!(
            "project.lease_model: unknown lease model {other:?}, expected \"legacy\" or \"optimistic\""
        ))),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectSection {
    pub name: String,
    /// One line under the page title.
    pub description: String,
    /// The phases a run goes through, in order.
    pub phases: Vec<String>,
    /// What the plan master turns into tasks. A run needs one; the panel alone does not.
    pub goal: String,
    /// What every change must meet: how the product has to look, read and behave. The planner reads
    /// all of it. A section `## …` with a line such as `for: pages` right below it goes only to the
    /// agents and auditors of tasks that change such files (see `run/skills.rs`).
    pub standards: String,
    /// Which files show on a page, and whether someone has to look at such a change.
    pub pages: PagesSection,
    /// The command that says the project is done, run on main.
    pub done_test: Option<String>,
    /// The merge gate's checks, run in order on the merged tree.
    pub checks: Vec<CheckSection>,
    /// Workers no agent runs on, such as the one on the controller's own machine.
    pub exclude_workers: Vec<String>,
    /// The project's part of the providers' accounts while other projects want them too: one with
    /// weight 2 gets twice the streams and starts of one with 1. What a project does not use, the
    /// others get.
    pub weight: f64,
    /// Send-backs of one task before the overseer decides.
    pub max_send_backs: u32,
    /// Run-level lease model: `legacy` (default; every task serial, the kill switch) or
    /// `optimistic` (tasks follow their `lease_mode`; new tasks default to optimistic; legacy
    /// non-terminal build tasks migrate once at the run's first optimistic start).
    #[serde(default, deserialize_with = "deserialize_lease_model")]
    pub lease_model: LeasePolicy,
    /// Merge-conflict send-backs before a task is held; 0 means the same value as
    /// `max_send_backs` (0 to 100).
    pub max_conflict_send_backs: u32,
    /// The overseer reviews this often, when something changed.
    pub review_every_mins: u32,
    /// Good turns before a session gives up.
    pub max_turns: u32,
    /// Compact past this share of the context window, in percent.
    pub compact_at_pct: u8,
    /// Opt-in elastic worker pool: idle agents of a cluster with no ready work may be reassigned to
    /// another configured cluster that has more runnable ready tasks than idle agents. The total
    /// number of agents stays exactly the sum of the clusters' `agents`; no agent is added or
    /// removed, and agents on a task or held by the owner never move. Off by default.
    pub rebalance_agents: bool,
    /// How often the pool balancer looks for work to rebalance, in seconds; also the cooldown
    /// between rebalances, so a task moving between clusters does not thrash the agents.
    pub rebalance_every_secs: u32,
    /// Master switch for helper tasks (off by default): a running builder or researcher gets
    /// the `spawn_helper` tool and may delegate one research child task. The caps below bound
    /// children per parent, open children per parent, nesting depth and helper rows per run.
    pub helper_tasks: bool,
    /// Helper rows ever created for one parent (replaced rows count; 1 to 64).
    pub max_children_per_task: u32,
    /// Children of one parent not merged or replaced (1 to `max_children_per_task`).
    pub max_open_children_per_task: u32,
    /// A task spawns iff its `spawn_depth <= max_helper_depth`; 0 = only top-level tasks, max 4.
    pub max_helper_depth: u8,
    /// Helper rows in the run, any state (1 to 1000).
    pub max_helper_tasks_per_run: u32,
    /// Dynamic pool extras: when on, the pool may create or re-activate extra agents in configured
    /// worker clusters up to `pool_max_extra` and retire idle ones after
    /// `pool_scale_down_after_secs`. Configured agents (`sum(clusters.agents)`) are the permanent
    /// floor and are never retired. Off by default.
    pub pool_autoscale: bool,
    /// The most extra rows (active and retired) one run may ever create; at least 1 when
    /// `pool_autoscale` is on.
    pub pool_max_extra: u32,
    /// The most active extras one cluster may have at once.
    pub pool_max_extra_per_cluster: u32,
    /// The most extras one cluster may add or retire in one scale pass.
    pub pool_scale_step: u32,
    /// How often the scaler evaluates (1 to 3600 seconds); also the cooldown before a touched
    /// extra may retire.
    pub pool_scale_every_secs: u32,
    /// How long a cluster must stay quiet (idle > runnable) before idle extras retire (1 to 86400).
    pub pool_scale_down_after_secs: u32,
    /// Provider queue wait at or above which scale-up holds; 0 disables the wait-time rule (the
    /// queue-depth rule stays). Up to 3_600_000 ms.
    pub pool_max_queue_wait_ms: u32,
    /// How many tasks the merge gate may check at once (1 to 64, default 4), each in a checkout of
    /// its own and at most `gate_per_worker` of them on one worker. 1 checks one after the other.
    /// Changing it requires a restart; `gate.parallel_off.<run>` is the live switch.
    pub gate_parallelism: u32,
    /// How many tasks that passed may land together (1 to 8, default 8). They are merged onto main
    /// as it is now, and the checks run once on that. With 1 there is no such run: only a task that
    /// passed on the very main it lands on does, and every landing makes the others start over.
    pub gate_batch_size: u32,
    /// How many gate attempts one worker may check at once (1 to 16). 1 (default) gives each the
    /// machine; more suit workers with cores to spare, whose checks run in their own sandboxes.
    pub gate_per_worker: u32,
    /// Maximum open gate entries; 0 = automatic (`max(2, 2 * gate_parallelism * gate_batch_size)`).
    pub gate_queue_limit: u32,
    /// Maximum build tasks in `Running + Gate + SentBack`; 0 = automatic.
    pub gate_wip_limit: u32,
    /// Extra WIP allowed for repair/replacement batches; 0 = `max(2, gate_parallelism)`.
    pub repair_headroom: u32,
    /// Per-cluster WIP cap per configured agent; 0 disables.
    pub cluster_wip_per_agent: u32,
    /// Most tasks one feeder Fill request asks for.
    pub plan_fill_max_tasks: usize,
    /// Most `path`/`normal` tasks one Fill request may add.
    pub plan_fill_non_improve: usize,
    /// Base per-cluster cooldown after a Fill request, in milliseconds.
    pub plan_fill_cooldown_ms: i64,
    /// Ceiling of the no-op backoff cooldown, in milliseconds.
    pub plan_fill_max_cooldown_ms: i64,
    /// Fill requests one cluster may make per rolling hour; 0 disables fills.
    pub plan_fill_requests_per_hour: u32,
    /// Most plan requests that may wait at once.
    pub plan_queue_max: usize,
    /// Most concurrent planner sessions.
    pub plan_max_planners: usize,
    /// Planner session turn ceiling (never above the run's `max_turns`).
    pub plan_max_turns: u32,
    /// How long a queued Fill or Unblock request stays valid, in milliseconds.
    pub plan_fill_expires_ms: i64,
    /// Gate stall alert threshold, in milliseconds.
    pub gate_stall_ms: i64,
    /// Target gate wait before saturation, in milliseconds.
    pub target_gate_wait_ms: i64,
    /// Most bounded automatic reissues/repair requests per lineage before escalation.
    pub max_reissues_per_lineage: u32,
    /// How long a paused task waits before automatic recovery touches it, in milliseconds.
    pub paused_repair_after_ms: i64,
    /// A project with a brief begins with many agents that find things out and plan, all at once, before
    /// its tests are written and it is built. This is the most documents they write, those that answer
    /// each other's open questions among them (0, or 20 to 1000). 0, the default: it begins without them.
    pub wave_tasks: u32,
    /// A test of a goal is also tried on products of somebody who saw nothing of it, before it counts; and where three
    /// pieces of work brought no new step, somebody looks for the cause and builds nothing. Default true.
    pub second_opinion: bool,
    /// The only sites its agents and its checks may open, where they have the profile `own-sites`: hosts as
    /// an allowlist of `[network.profiles]` has them. There is no web search then.
    pub sites: Vec<String>,
    /// The only AI servers and models that get anything of this project, in whatever role: names of
    /// `[providers]`, or of models. When they are full or away it waits. Empty: those of its roles.
    pub ai_only: Vec<String>,
    /// Its agents only read, for what lies in it is not to be trusted, and write nothing but the answers: files
    /// in these folders. They have no command line and no web, and nothing runs but the owner's checks
    /// (`run/reads.rs`). Empty, the default: agents work as usual.
    pub fills_in: Vec<String>,
    /// Whether an agent reviews each piece before it is merged. Default true. `false` only where agents only read
    /// (`fills_in`) and a check of the owner's decides what is a good answer.
    pub reviewer: bool,
    /// Whether what works is looked at for more than its goals ask: the critic's questions and the types of
    /// agents (`[critic]`). Default true. `false` where the goals are all that is wanted, such as tables.
    pub critic: bool,
    /// Whether the tasks the owner hands in keep their title, text and test, whoever steers. Default false: what
    /// does not work in them is mended like everything else (`run/plan/as_written.rs`).
    pub as_written: bool,
    /// Finish-time preflight and the verified check cache (`[project.gate]`), off by default.
    pub gate: GateSection,
}

impl ProjectSection {
    /// Lets the project, with `clusters` as its team, grow to `most` agents while there is work for them,
    /// and shrink again after a quiet while. No more than the team: it stays as it is.
    pub fn grows_to(&mut self, clusters: &[ClusterConfig], most: u32) {
        let extra = most.saturating_sub(team_of(clusters)).min(MAX_POOL_EXTRA);
        self.pool_autoscale = extra > 0;
        if extra > 0 {
            // Before one is added, one that is free goes where work waits.
            self.rebalance_agents = true;
            (self.pool_max_extra, self.pool_max_extra_per_cluster) = (extra, extra);
            // Twenty to forty tasks may come at once: their agents are there within seconds.
            (self.pool_scale_step, self.pool_scale_every_secs) = (32, 5);
            self.pool_scale_down_after_secs = 300;
        }
    }

    /// The most agents the project has at once, with `clusters` as its team.
    #[must_use]
    pub fn most_agents(&self, clusters: &[ClusterConfig]) -> u32 {
        team_of(clusters).saturating_add(if self.pool_autoscale { self.pool_max_extra } else { 0 })
    }

    /// The most of them that build at once.
    #[must_use]
    pub fn most_builders(&self, clusters: &[ClusterConfig]) -> u32 {
        let others = clusters.iter().filter(|c| c.role() != Role::Builder).map(|c| c.agents);
        self.most_agents(clusters).saturating_sub(others.fold(0, u32::saturating_add))
    }
}

/// The agents that `clusters` have at all times.
#[must_use]
pub fn team_of(clusters: &[ClusterConfig]) -> u32 {
    clusters.iter().map(|c| c.agents).fold(0, u32::saturating_add)
}

impl Default for ProjectSection {
    fn default() -> Self {
        Self {
            name: "demo".into(),
            description: String::new(),
            phases: default_phases(),
            goal: String::new(),
            standards: String::new(),
            pages: PagesSection::default(),
            done_test: None,
            checks: Vec::new(),
            exclude_workers: Vec::new(),
            weight: Share::DEFAULT_WEIGHT,
            max_send_backs: 3,
            lease_model: LeasePolicy::Legacy,
            max_conflict_send_backs: 0,
            review_every_mins: 15,
            max_turns: 200,
            compact_at_pct: 60,
            rebalance_agents: false,
            rebalance_every_secs: 30,
            helper_tasks: false,
            max_children_per_task: 3,
            max_open_children_per_task: 2,
            max_helper_depth: 0,
            max_helper_tasks_per_run: 20,
            pool_autoscale: false,
            pool_max_extra: scale::DEFAULT_POOL_MAX_EXTRA,
            pool_max_extra_per_cluster: scale::DEFAULT_POOL_MAX_EXTRA_PER_CLUSTER,
            pool_scale_step: scale::DEFAULT_POOL_SCALE_STEP,
            pool_scale_every_secs: scale::DEFAULT_POOL_SCALE_EVERY_SECS,
            pool_scale_down_after_secs: scale::DEFAULT_POOL_SCALE_DOWN_AFTER_SECS,
            pool_max_queue_wait_ms: scale::DEFAULT_POOL_MAX_QUEUE_WAIT_MS,
            gate_parallelism: 4,
            gate_batch_size: 8,
            gate_per_worker: 1,
            gate_queue_limit: FlowSettings::default().gate_queue_limit,
            gate_wip_limit: FlowSettings::default().gate_wip_limit,
            repair_headroom: FlowSettings::default().repair_headroom,
            cluster_wip_per_agent: FlowSettings::default().cluster_wip_per_agent,
            plan_fill_max_tasks: FlowSettings::default().plan_fill_max_tasks,
            plan_fill_non_improve: FlowSettings::default().plan_fill_non_improve,
            plan_fill_cooldown_ms: FlowSettings::default().plan_fill_cooldown_ms,
            plan_fill_max_cooldown_ms: FlowSettings::default().plan_fill_max_cooldown_ms,
            plan_fill_requests_per_hour: FlowSettings::default().plan_fill_requests_per_hour,
            plan_queue_max: FlowSettings::default().plan_queue_max,
            plan_max_planners: FlowSettings::default().plan_max_planners,
            plan_max_turns: FlowSettings::default().plan_max_turns,
            plan_fill_expires_ms: FlowSettings::default().plan_fill_expires_ms,
            gate_stall_ms: FlowSettings::default().gate_stall_ms,
            target_gate_wait_ms: FlowSettings::default().target_gate_wait_ms,
            max_reissues_per_lineage: FlowSettings::default().max_reissues_per_lineage,
            paused_repair_after_ms: FlowSettings::default().paused_repair_after_ms,
            wave_tasks: FlowSettings::default().wave_tasks,
            second_opinion: true,
            sites: Vec::new(),
            ai_only: Vec::new(),
            fills_in: Vec::new(),
            reviewer: true,
            critic: true,
            as_written: false,
            gate: GateSection::default(),
        }
    }
}

impl ProjectSection {
    /// How the project stands beside the others on the providers' accounts.
    #[must_use]
    pub fn share(&self) -> Share {
        Share::new(self.name.as_str(), self.weight)
    }
}

/// The `[project.pages]` section. A change to a file that shows on a page is finished and merged
/// only by someone who looked at the page with the `look` tool, on workers that have it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PagesSection {
    /// Off: nobody has to look.
    pub look: bool,
    /// More files that show on a page, besides style sheets, templates and components.
    pub files: Vec<String>,
    /// Files that show on no page after all.
    pub ignore: Vec<String>,
}

impl Default for PagesSection {
    fn default() -> Self {
        Self { look: true, files: Vec::new(), ignore: Vec::new() }
    }
}

impl PagesSection {
    pub(super) fn rules(&self) -> Result<Pages, ConfigError> {
        Pages::new(self.look, &self.files, &self.ignore).map_err(|e| invalid("project.pages", e))
    }
}

#[cfg(test)]
#[path = "project_tests.rs"]
mod tests;
