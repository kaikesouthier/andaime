//! Agents, tasks and a run as it stands, for the tests of this folder.

use crate::run::flow::{FlowClusterConfig, FlowLimits, FlowSnapshot};
use andaime_store::{AgentOrigin, AgentRow, AgentState, GateRow, LeasePolicy, TaskData, TaskRow, TaskState};
use serde_json::json;
use std::collections::HashSet;

pub(super) const SEC: i64 = 1_000;

pub(super) fn config(id: &str, role: &str, agents: u32) -> FlowClusterConfig {
    FlowClusterConfig { id: id.into(), role: role.into(), agents }
}

pub(super) fn agent(id: &str, cluster: &str, role: &str) -> AgentRow {
    AgentRow {
        id: id.into(),
        run_id: 1,
        cluster: cluster.into(),
        role: role.into(),
        state: AgentState::Idle,
        updated_at: 0,
        worker_id: Some("w-1".into()),
        task_id: None,
        doing: String::new(),
        turns: 0,
        session: 0,
        paused_reason: String::new(),
        data: json!({}),
        origin: AgentOrigin::Configured,
    }
}

pub(super) fn idle_agents(cluster: &str, role: &str, n: usize) -> Vec<AgentRow> {
    (1..=n).map(|i| agent(&format!("{role}-{i:02}"), cluster, role)).collect()
}

pub(super) fn task(id: &str, seq: i64, state: TaskState, kind: &str, cluster: &str, files: &[&str]) -> TaskRow {
    TaskRow {
        id: id.into(),
        run_id: 1,
        seq,
        cluster: cluster.into(),
        title: id.into(),
        kind: kind.into(),
        priority: "normal".into(),
        state,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: TaskData {
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            done_test: if kind == "build" { "true".into() } else { String::new() },
            ..TaskData::default()
        },
    }
}

pub(super) fn snapshot_with(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    configured: &[FlowClusterConfig],
    limits: &FlowLimits,
    working: &HashSet<String>,
    gate_rows: &[GateRow],
) -> FlowSnapshot {
    FlowSnapshot::snapshot(
        tasks,
        agents,
        working,
        &HashSet::new(),
        LeasePolicy::Legacy,
        limits,
        gate_rows,
        configured,
        1_000_000,
    )
}

pub(super) fn empty_limits() -> FlowLimits {
    FlowLimits {
        gate_wip_limit: 100,
        plan_fill_cooldown_ms: 300 * SEC,
        plan_fill_max_cooldown_ms: 1800 * SEC,
        ..FlowLimits::default()
    }
}
