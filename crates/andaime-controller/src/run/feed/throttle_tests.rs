//! A full gate or a spent budget is told once, and asks for nothing.

use super::memory::HOUR_MS;
use super::*;
use crate::run::feed::testkit::{SEC, agent, config, empty_limits, idle_agents, snapshot_with, task};
use andaime_store::{AgentState, GateRow, GateState, TaskRow, TaskState};
use std::collections::HashSet;

#[test]
fn a_gate_saturated_cluster_with_its_own_work_in_the_gate_logs_one_throttle_and_never_feeds() {
    let limits = empty_limits();
    let tasks = vec![
        task("T-1", 1, TaskState::Gate, "build", "build", &["src/a.rs"]),
        task("T-2", 2, TaskState::Gate, "build", "build", &["src/b.rs"]),
    ];
    let agents = idle_agents("build", "builder", 5);
    let configured = [config("build", "builder", 5)];
    let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
    assert!(s.gate.saturated);
    let mut mem = Memory::default();
    let first = due(&s, &limits, false, &mut mem, 0);
    assert!(
        matches!(first.as_slice(), [Action::Throttled { cluster, reason }] if cluster == "build" && reason.contains("gate queue 2/2")),
        "{first:?}"
    );
    assert!(due(&s, &limits, false, &mut mem, 10 * SEC).is_empty(), "one note per episode");
    assert!(due(&s, &limits, false, &mut mem, 1_000 * SEC).is_empty(), "no Fill while the gate holds the work");
}

#[test]
fn gate_saturation_throttles_once_per_episode_and_clears_when_the_gate_drains() {
    let limits = empty_limits();
    // Two gate tasks fill the default queue limit (2 entries / parallelism 1), saturating the gate.
    let tasks = vec![
        task("T-1", 1, TaskState::Gate, "build", "build", &["src/a.rs"]),
        task("T-2", 2, TaskState::Gate, "build", "build", &["src/b.rs"]),
    ];
    let agents = idle_agents("other", "builder", 2);
    let configured = [config("build", "builder", 2), config("other", "builder", 2)];
    let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
    assert!(s.gate.saturated, "{:?}", s.gate);
    let mut mem = Memory::default();
    let first = due(&s, &limits, false, &mut mem, 0);
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(
        matches!(&first[0], Action::Throttled { cluster, reason } if cluster == "other" && reason.contains("gate queue 2/2")),
        "{first:?}"
    );
    assert!(due(&s, &limits, false, &mut mem, 10 * SEC).is_empty(), "same episode: one event only");
    assert!(due(&s, &limits, false, &mut mem, 500 * SEC).is_empty(), "still cooling/one episode");
    // Drain the gate: the episode clears, and once hungry the empty cluster is fed.
    let empty_tasks: Vec<TaskRow> = Vec::new();
    let s = snapshot_with(&empty_tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
    assert!(!s.gate.saturated);
    assert!(due(&s, &limits, false, &mut mem, 510 * SEC).is_empty(), "hungry clock starts over");
    assert!(due(&s, &limits, false, &mut mem, 530 * SEC).is_empty(), "not thirty seconds yet");
    let fed = due(&s, &limits, false, &mut mem, 541 * SEC);
    assert!(
        matches!(fed.as_slice(), [Action::Fill { cluster, ask, .. }] if cluster == "other" && *ask == 2),
        "{fed:?}"
    );
}

#[test]
fn masters_moved_gate_headroom_and_fill_budget_throttle_with_one_episode_event() {
    let limits = FlowLimits { plan_fill_requests_per_hour: 2, ..empty_limits() };
    let agents = idle_agents("build", "builder", 20);
    let configured = [config("build", "builder", 20)];
    let s = snapshot_with(&[], &agents, &configured, &limits, &HashSet::new(), &[]);

    let mut mem = Memory::default();
    let actions = due(&s, &limits, true, &mut mem, 0);
    assert!(
        matches!(actions.as_slice(), [Action::Throttled { cluster, reason }] if cluster == "build" && reason.contains("control provider capped")),
        "{actions:?}"
    );
    assert!(due(&s, &limits, true, &mut mem, 10 * SEC).is_empty(), "one episode event");

    // Budget: two Fill requests allowed per rolling hour.
    let mut mem = Memory::default();
    due(&s, &limits, false, &mut mem, 0);
    assert!(matches!(due(&s, &limits, false, &mut mem, 30 * SEC).as_slice(), [Action::Fill { .. }]));
    let reset = |mem: &mut Memory| {
        let m = mem.clusters.get_mut("build").unwrap();
        m.last_action_at = None;
        m.last_action_key = None;
        m.hungry_since = Some(0);
    };
    reset(&mut mem);
    assert!(matches!(due(&s, &limits, false, &mut mem, 40 * SEC).as_slice(), [Action::Fill { .. }]));
    reset(&mut mem);
    let throttled = due(&s, &limits, false, &mut mem, 50 * SEC);
    assert!(
        matches!(throttled.as_slice(), [Action::Throttled { reason, .. }] if reason.contains("budget")),
        "{throttled:?}"
    );
    assert!(due(&s, &limits, false, &mut mem, 60 * SEC).is_empty(), "one event for the budget episode");
    // The window rolls: an hour after the first request the budget returns.
    let later = 30 * SEC + HOUR_MS;
    assert!(due(&s, &limits, false, &mut mem, later).is_empty(), "hungry clock starts again");
    assert!(
        matches!(due(&s, &limits, false, &mut mem, later + 30 * SEC).as_slice(), [Action::Fill { .. }]),
        "budget rolled"
    );
}

#[test]
fn gate_saturation_does_not_suppress_research_fills() {
    let limits = empty_limits();
    // Gate saturated by two build tasks while a researcher cluster is empty with idle agents.
    let tasks = vec![
        task("T-1", 1, TaskState::Gate, "build", "build", &["src/a.rs"]),
        task("T-2", 2, TaskState::Gate, "build", "build", &["src/b.rs"]),
    ];
    let agents = idle_agents("research", "researcher", 4);
    let configured = [config("build", "builder", 2), config("research", "researcher", 4)];
    let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
    assert!(s.gate.saturated);
    let mut mem = Memory::default();
    assert!(due(&s, &limits, false, &mut mem, 0).is_empty());
    let actions = due(&s, &limits, false, &mut mem, 30 * SEC);
    assert!(
        matches!(actions.as_slice(), [Action::Fill { cluster, ask: 4, .. }] if cluster == "research"),
        "{actions:?}"
    );
}

#[test]
fn gate_saturation_does_not_suppress_an_actionable_lease_unblock() {
    let limits = FlowLimits { gate_wip_limit: 2, ..empty_limits() };
    // The gate is saturated by two build tasks in another cluster while a running build
    // holder blocks the ready task in `build`.
    let gate1 = task("G-1", 1, TaskState::Gate, "build", "other", &["o/a.rs"]);
    let gate2 = task("G-2", 2, TaskState::Gate, "build", "other", &["o/b.rs"]);
    let mut holder = task("T-1", 3, TaskState::Running, "build", "build", &["src/**"]);
    holder.owner = Some("builder-01".into());
    let blocked = task("T-2", 4, TaskState::Ready, "build", "build", &["src/a.rs"]);
    let mut holder_agent = agent("builder-01", "build", "builder");
    holder_agent.state = AgentState::Tool;
    holder_agent.task_id = Some("T-1".into());
    let idle = agent("builder-02", "build", "builder");
    let configured = [config("build", "builder", 2), config("other", "builder", 2)];
    let s = snapshot_with(
        &[gate1, gate2, holder, blocked],
        &[holder_agent, idle],
        &configured,
        &limits,
        &HashSet::new(),
        &[],
    );
    assert!(s.gate.saturated);
    let mut mem = Memory::default();
    assert!(due(&s, &limits, false, &mut mem, 0).is_empty());
    let actions = due(&s, &limits, false, &mut mem, 30 * SEC);
    assert!(
        matches!(actions.as_slice(), [Action::UnblockLease { cluster, holders }] if cluster == "build" && holders == &["T-1".to_owned()]),
        "{actions:?}"
    );
}

#[test]
fn gate_rows_and_gate_pressure_flow_into_the_throttle_reason() {
    let limits = FlowLimits::default();
    let rows = vec![GateRow {
        id: 1,
        run_id: 1,
        task_id: "T-1".into(),
        entered_at: 500_000,
        started_at: None,
        done_at: None,
        state: GateState::Queued,
        checks: Vec::new(),
        reason: String::new(),
        commit_sha: None,
        checks_commit_sha: None,
        checks_tree_sha: None,
    }];
    let agents = idle_agents("build", "builder", 2);
    let configured = [config("build", "builder", 2)];
    // One queued entry (queue 1/2) is not saturated by queue, but gate WIP 0; add tasks in Gate
    // so the WIP itself saturates: two build tasks in Running/Gate.
    let tasks = vec![
        task("T-2", 2, TaskState::Running, "build", "other", &["o/a.rs"]),
        task("T-3", 3, TaskState::Gate, "build", "other", &["o/b.rs"]),
        task("T-4", 4, TaskState::Gate, "build", "other", &["o/c.rs"]),
    ];
    let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &rows);
    // 3 build tasks running/gate/sent-back = wip limit 3 -> saturated by WIP.
    assert_eq!(s.gate.wip, 3);
    assert!(s.gate.saturated);
    let mut mem = Memory::default();
    let actions = due(&s, &limits, false, &mut mem, 1_000_000);
    assert!(
        matches!(actions.as_slice(), [Action::Throttled { reason, .. }] if reason.contains("gate WIP 3/3")),
        "{actions:?}"
    );
}
