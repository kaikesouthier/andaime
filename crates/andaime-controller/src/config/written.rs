//! A project's settings written back as a file.

use super::ConfigError;
use super::gate::{CheckSection, GateSection, cache_mode_str};
use super::project::{PagesSection, ProjectConfig, ProjectSection};
use super::roles::{ModelRef, RoleSection, RolesSection};
use super::team::ClusterConfig;
use serde::Serialize;
use std::path::PathBuf;
use toml::Value;

/// Settings by their keys, in the order they are written.
type Settings = Vec<(&'static str, Value)>;

/// Serializes a project configuration as the `project.toml` written under
/// `<data_dir>/projects/<id>/` and read back by [`Config::load_project_config`].
///
/// # Errors
/// The configuration cannot be encoded as TOML.
pub fn project_config_toml(p: &ProjectConfig) -> Result<String, ConfigError> {
    let mut file = vec![("project", project(&p.project))];
    if !p.clusters.is_empty() {
        file.push(("clusters", Value::Array(p.clusters.iter().map(cluster).collect())));
    }
    if let Some(own) = &p.roles {
        file.push(("roles", roles(own)));
    }
    toml::to_string(&table(file))
        .map_err(|e| ConfigError::Parse { path: PathBuf::from("project.toml"), message: e.to_string() })
}

fn table(settings: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Table(settings.into_iter().map(|(key, value)| (key.to_owned(), value)).collect())
}

fn text(said: &str) -> Value {
    Value::String(said.to_owned())
}

fn list(all: &[String]) -> Value {
    Value::Array(all.iter().cloned().map(Value::String).collect())
}

fn number(n: impl Into<i64>) -> Value {
    Value::Integer(n.into())
}

fn count(n: usize) -> Value {
    number(i64::try_from(n).unwrap_or(i64::MAX))
}

/// How a file spells one of several kinds.
fn spelled(kind: impl Serialize) -> Option<String> {
    serde_json::to_value(kind).ok().and_then(|v| v.as_str().map(str::to_owned))
}

/// `[project]`.
fn project(p: &ProjectSection) -> Value {
    let parts = [
        what_is_built(p),
        checks_and_workers(p),
        pace(p),
        helpers(p),
        pool(p),
        gate_room(p),
        planning(p),
        patience(p),
        only_if_unusual(p),
        vec![("gate", gate(&p.gate))],
    ];
    table(parts.into_iter().flatten())
}

fn what_is_built(p: &ProjectSection) -> Settings {
    let mut what = vec![
        ("name", text(&p.name)),
        ("description", text(&p.description)),
        ("phases", list(&p.phases)),
        ("goal", text(&p.goal)),
    ];
    if !p.standards.is_empty() {
        what.push(("standards", text(&p.standards)));
    }
    if p.pages != PagesSection::default() {
        let pages = [
            ("look", Value::Boolean(p.pages.look)),
            ("files", list(&p.pages.files)),
            ("ignore", list(&p.pages.ignore)),
        ];
        what.push(("pages", table(pages)));
    }
    if let Some(done) = &p.done_test {
        what.push(("done_test", text(done)));
    }
    what
}

fn checks_and_workers(p: &ProjectSection) -> Settings {
    vec![
        ("checks", Value::Array(p.checks.iter().map(check).collect())),
        ("exclude_workers", list(&p.exclude_workers)),
        ("weight", Value::Float(p.weight)),
    ]
}

/// One of `[[project.checks]]`.
fn check(c: &CheckSection) -> Value {
    let mut said =
        vec![("name", text(&c.name)), ("command", text(&c.command)), ("timeout_secs", number(c.timeout_secs))];
    if c.pre_gate {
        said.push(("pre_gate", Value::Boolean(true)));
    }
    if !c.gate {
        said.push(("gate", Value::Boolean(false)));
    }
    if !c.ignore.is_empty() {
        said.push(("ignore", list(&c.ignore)));
    }
    if let Some(cache) = c.cache {
        said.push(("cache", text(cache_mode_str(cache))));
    }
    table(said)
}

/// How long an agent goes on with a task, and how often somebody looks at it.
fn pace(p: &ProjectSection) -> Settings {
    vec![
        ("max_send_backs", number(p.max_send_backs)),
        ("lease_model", text(p.lease_model.as_str())),
        ("max_conflict_send_backs", number(p.max_conflict_send_backs)),
        ("review_every_mins", number(p.review_every_mins)),
        ("max_turns", number(p.max_turns)),
        ("compact_at_pct", number(p.compact_at_pct)),
        ("rebalance_agents", Value::Boolean(p.rebalance_agents)),
        ("rebalance_every_secs", number(p.rebalance_every_secs)),
    ]
}

fn helpers(p: &ProjectSection) -> Settings {
    vec![
        ("helper_tasks", Value::Boolean(p.helper_tasks)),
        ("max_children_per_task", number(p.max_children_per_task)),
        ("max_open_children_per_task", number(p.max_open_children_per_task)),
        ("max_helper_depth", number(p.max_helper_depth)),
        ("max_helper_tasks_per_run", number(p.max_helper_tasks_per_run)),
    ]
}

/// How far the team grows and shrinks by itself.
fn pool(p: &ProjectSection) -> Settings {
    vec![
        ("pool_autoscale", Value::Boolean(p.pool_autoscale)),
        ("pool_max_extra", number(p.pool_max_extra)),
        ("pool_max_extra_per_cluster", number(p.pool_max_extra_per_cluster)),
        ("pool_scale_step", number(p.pool_scale_step)),
        ("pool_scale_every_secs", number(p.pool_scale_every_secs)),
        ("pool_scale_down_after_secs", number(p.pool_scale_down_after_secs)),
        ("pool_max_queue_wait_ms", number(p.pool_max_queue_wait_ms)),
    ]
}

/// How much the merge gate checks at once, and how much work may be open before it.
fn gate_room(p: &ProjectSection) -> Settings {
    vec![
        ("gate_parallelism", number(p.gate_parallelism)),
        ("gate_batch_size", number(p.gate_batch_size)),
        ("gate_per_worker", number(p.gate_per_worker)),
        ("gate_queue_limit", number(p.gate_queue_limit)),
        ("gate_wip_limit", number(p.gate_wip_limit)),
        ("repair_headroom", number(p.repair_headroom)),
        ("cluster_wip_per_agent", number(p.cluster_wip_per_agent)),
    ]
}

fn planning(p: &ProjectSection) -> Settings {
    vec![
        ("plan_fill_max_tasks", count(p.plan_fill_max_tasks)),
        ("plan_fill_non_improve", count(p.plan_fill_non_improve)),
        ("plan_fill_cooldown_ms", number(p.plan_fill_cooldown_ms)),
        ("plan_fill_max_cooldown_ms", number(p.plan_fill_max_cooldown_ms)),
        ("plan_fill_requests_per_hour", number(p.plan_fill_requests_per_hour)),
        ("plan_queue_max", count(p.plan_queue_max)),
        ("plan_max_planners", count(p.plan_max_planners)),
        ("plan_max_turns", number(p.plan_max_turns)),
        ("plan_fill_expires_ms", number(p.plan_fill_expires_ms)),
    ]
}

/// How long work may stand still before somebody sees to it, and how large the first wave is.
fn patience(p: &ProjectSection) -> Settings {
    vec![
        ("gate_stall_ms", number(p.gate_stall_ms)),
        ("target_gate_wait_ms", number(p.target_gate_wait_ms)),
        ("max_reissues_per_lineage", number(p.max_reissues_per_lineage)),
        ("paused_repair_after_ms", number(p.paused_repair_after_ms)),
        ("wave_tasks", number(p.wave_tasks)),
    ]
}

/// What is only written where a project has it otherwise than most.
fn only_if_unusual(p: &ProjectSection) -> Settings {
    let mut unusual = Settings::new();
    // An older controller does not know it, and refuses a file that has it.
    if !p.second_opinion {
        unusual.push(("second_opinion", Value::Boolean(false)));
    }
    for (key, named) in [("sites", &p.sites), ("ai_only", &p.ai_only), ("fills_in", &p.fills_in)] {
        if !named.is_empty() {
            unusual.push((key, list(named)));
        }
    }
    if !p.reviewer {
        unusual.push(("reviewer", Value::Boolean(false)));
    }
    if !p.critic {
        unusual.push(("critic", Value::Boolean(false)));
    }
    if p.as_written {
        unusual.push(("as_written", Value::Boolean(true)));
    }
    unusual
}

/// `[project.gate]`.
fn gate(g: &GateSection) -> Value {
    let mut said = vec![
        ("pre_gate", Value::Boolean(g.pre_gate)),
        ("pre_gate_done_test", Value::Boolean(g.pre_gate_done_test)),
        ("pre_gate_timeout_secs", number(g.pre_gate_timeout_secs)),
        ("cache", text(cache_mode_str(g.cache))),
    ];
    if let Some(probe) = &g.toolchain_probe {
        said.push(("toolchain_probe", text(probe)));
    }
    if let Some(network) = &g.network_profile {
        said.push(("network_profile", text(network)));
    }
    if !g.owned.is_empty() {
        said.push(("owned", list(&g.owned)));
    }
    table(said)
}

/// One of `[[clusters]]`.
fn cluster(c: &ClusterConfig) -> Value {
    let mut said = vec![
        ("id", text(&c.id)),
        ("name", text(&c.name)),
        ("master", Value::String(spelled(c.master).unwrap_or_else(|| "build".to_owned()))),
        ("network_profile", text(&c.network_profile)),
        ("playbook", text(&c.playbook)),
    ];
    if let Some(role) = c.role.and_then(spelled) {
        said.push(("role", Value::String(role)));
    }
    said.push(("agents", number(c.agents)));
    table(said)
}

/// `[roles]`: those the project sets itself.
fn roles(own: &RolesSection) -> Value {
    let named = [
        ("overseer", &own.overseer),
        ("desk", &own.desk),
        ("master", &own.master),
        ("planner", &own.planner),
        ("audit", &own.audit),
        ("watchdog", &own.watchdog),
        ("worker", &own.worker),
    ];
    table(named.into_iter().filter_map(|(name, section)| Some((name, role(section.as_ref()?)))))
}

fn role(r: &RoleSection) -> Value {
    let models = |routes: &[ModelRef]| Value::Array(routes.iter().map(model).collect());
    let mut said = vec![("provider", text(&r.provider)), ("model", text(&r.model))];
    if let Some(fallback) = &r.fallback {
        said.push(("fallback", model(fallback)));
    }
    if let Some(rescue) = &r.rescue {
        said.push(("rescue", model(rescue)));
    }
    if !r.pool.is_empty() {
        said.push(("pool", models(&r.pool)));
    }
    if !r.choices.is_empty() {
        said.push(("choices", models(&r.choices)));
    }
    if r.allow_budgeted {
        said.push(("allow_budgeted", Value::Boolean(true)));
    }
    table(said)
}

fn model(m: &ModelRef) -> Value {
    table([("provider", text(&m.provider)), ("model", text(&m.model))])
}
