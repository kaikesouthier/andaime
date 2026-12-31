//! What a run gets of the settings: its own, and the accounts and limits of its models.

use super::gate::CheckSection;
use super::project::{ProjectConfig, ProjectSection};
use super::rules::{load_playbook, standards};
use super::{Config, ConfigError, CriticSection, invalid};
use crate::run::{Cluster, FlowSettings, GateSettings, RunSettings, scale};
use andaime_agent::LadderConfig;
use andaime_provider::Limits;
use andaime_store::HelperLimits;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

impl Config {
    /// A global copy for one project: its `[project]`, `[[clusters]]`, playbook folder and
    /// merged roles, with the controller-global providers, budgets and services unchanged.
    #[must_use]
    pub fn effective_config(&self, p: &ProjectConfig) -> Self {
        let mut c = self.clone();
        c.project = p.project.clone();
        c.clusters = p.clusters.clone();
        c.roles = self.roles_of(p);
        c.base_dir = p.base_dir.clone();
        c
    }

    /// What a run needs, checked: the project's goal, checks and clusters with their
    /// playbooks. A cluster's `playbook` names a file relative to `base_dir` (the
    /// configuration's folder); an empty one means [`DEFAULT_PLAYBOOK`].
    ///
    /// # Errors
    /// The project has no goal, or a playbook file cannot be read.
    pub fn run_settings(&self, base_dir: &Path) -> Result<RunSettings, ConfigError> {
        let p = &self.project;
        if p.goal.trim().is_empty() {
            return Err(invalid("project.goal", "must say what the run builds"));
        }
        let clusters = self.run_clusters(base_dir)?;
        Ok(RunSettings {
            project: p.name.clone(),
            goal: p.goal.trim().to_owned(),
            standards: standards(&p.standards, &p.gate.owned, &p.fills_in),
            pages: p.pages.rules()?,
            done_test: p.done_test.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned),
            checks: p.checks.iter().filter(|c| c.gate).map(CheckSection::check).collect(),
            clusters,
            exclude_workers: p.exclude_workers.clone(),
            max_send_backs: p.max_send_backs,
            lease_policy: p.lease_model,
            max_conflict_send_backs: p.max_conflict_send_backs,
            gate_parallelism: p.gate_parallelism,
            gate_batch_size: p.gate_batch_size,
            gate_per_worker: p.gate_per_worker,
            flow: flow(p),
            gate: gate(p),
            review_every: Duration::from_secs(u64::from(p.review_every_mins) * 60),
            max_turns: p.max_turns,
            compact_at_pct: p.compact_at_pct,
            ladder: LadderConfig::default(),
            sandbox: self.sandbox_plan()?.map(|mut plan| {
                if let Some(network) = &p.gate.network_profile {
                    plan.gate.profile.clone_from(network);
                }
                plan
            }),
            pool: pool(p),
            helpers: helpers(p),
            critic: CriticSection { nobody: !p.critic, ..self.critic.clone() },
        })
    }

    /// The clusters with their playbooks, read from files relative to `base_dir`.
    fn run_clusters(&self, base_dir: &Path) -> Result<Vec<Cluster>, ConfigError> {
        self.clusters
            .iter()
            .map(|c| {
                Ok(Cluster {
                    id: c.id.clone(),
                    role: c.role(),
                    agents: c.agents,
                    playbook: load_playbook(base_dir, &c.playbook)?,
                    network_profile: c.network_profile.clone(),
                })
            })
            .collect()
    }

    /// Each provider account with its limits, in order: one limiter each. For an explicit key
    /// pool each enabled key's billing account appears with the first enabled key's limits.
    #[must_use]
    pub fn accounts(&self) -> BTreeMap<String, Limits> {
        let mut out = BTreeMap::new();
        for (id, p) in &self.providers {
            if p.keys.is_empty() {
                out.entry(p.account_id(id).to_owned()).or_insert_with(|| p.limits.clone());
            } else {
                for key in p.resolved_keys(id) {
                    if !key.enabled {
                        continue;
                    }
                    out.entry(key.billing_account).or_insert(key.limits);
                }
            }
        }
        out
    }

    /// Every limiter the controller should create, by its runtime name. Legacy providers keep
    /// one per account (the account id); explicit keys get one per key (`provider/key`), or one
    /// per billing account when `rate_scope = "account"`.
    #[must_use]
    pub fn limiter_specs(&self) -> BTreeMap<String, Limits> {
        let mut out = BTreeMap::new();
        for (id, p) in &self.providers {
            if p.keys.is_empty() {
                out.entry(p.account_id(id).to_owned()).or_insert_with(|| p.limits.clone());
            } else {
                for key in p.resolved_keys(id) {
                    if !key.enabled {
                        continue;
                    }
                    let name = key.limiter_name(p.rate_scope);
                    out.entry(name).or_insert(key.limits);
                }
            }
        }
        out
    }
}

/// How much work is planned and under way at once.
fn flow(p: &ProjectSection) -> FlowSettings {
    FlowSettings {
        gate_wip_limit: p.gate_wip_limit,
        gate_queue_limit: p.gate_queue_limit,
        repair_headroom: p.repair_headroom,
        cluster_wip_per_agent: p.cluster_wip_per_agent,
        plan_fill_max_tasks: p.plan_fill_max_tasks,
        plan_fill_non_improve: p.plan_fill_non_improve,
        plan_fill_cooldown_ms: p.plan_fill_cooldown_ms,
        plan_fill_max_cooldown_ms: p.plan_fill_max_cooldown_ms,
        plan_fill_requests_per_hour: p.plan_fill_requests_per_hour,
        plan_queue_max: p.plan_queue_max,
        plan_max_planners: p.plan_max_planners,
        plan_max_turns: p.plan_max_turns,
        plan_fill_expires_ms: p.plan_fill_expires_ms,
        gate_stall_ms: p.gate_stall_ms,
        target_gate_wait_ms: p.target_gate_wait_ms,
        max_reissues_per_lineage: p.max_reissues_per_lineage,
        paused_repair_after_ms: p.paused_repair_after_ms,
        wave_tasks: p.wave_tasks,
        second_opinion: p.second_opinion,
    }
}

/// What the merge gate does with a task, and what it leaves to the agent before.
fn gate(p: &ProjectSection) -> GateSettings {
    let probe = p.gate.toolchain_probe.as_deref().map(str::trim).filter(|p| !p.is_empty());
    GateSettings {
        pre_gate: p.gate.pre_gate,
        pre_gate_done_test: p.gate.pre_gate && p.gate.pre_gate_done_test,
        pre_gate_timeout_secs: p.gate.pre_gate_timeout_secs,
        at_finish: p.checks.iter().filter(|c| !c.gate).map(CheckSection::check).collect(),
        cache: p.gate.cache,
        toolchain_probe: probe.map(str::to_owned),
        owned: p.gate.owned.clone(),
        as_written: p.as_written,
        fills_in: p.fills_in.clone(),
        reviewer: p.reviewer,
    }
}

/// How agents move between the clusters, and when more of them come and go.
fn pool(p: &ProjectSection) -> scale::PoolSettings {
    scale::PoolSettings {
        moves: p.rebalance_agents,
        autoscale: p.pool_autoscale,
        max_extra: p.pool_max_extra,
        max_extra_per_cluster: p.pool_max_extra_per_cluster,
        step: p.pool_scale_step,
        scale_every: Duration::from_secs(u64::from(p.pool_scale_every_secs)),
        scale_down_after: Duration::from_secs(u64::from(p.pool_scale_down_after_secs)),
        max_queue_wait: Duration::from_millis(u64::from(p.pool_max_queue_wait_ms)),
    }
}

/// How many helper tasks an agent may ask for.
fn helpers(p: &ProjectSection) -> HelperLimits {
    HelperLimits {
        enabled: p.helper_tasks,
        max_children_per_task: p.max_children_per_task,
        max_open_children_per_task: p.max_open_children_per_task,
        max_helper_depth: p.max_helper_depth,
        max_helper_tasks_per_run: p.max_helper_tasks_per_run,
    }
}
