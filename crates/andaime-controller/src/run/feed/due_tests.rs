//! Who is fed, with how much, and how often.

use super::*;
use crate::run::feed::ask::{for_what_is_there, unblock_request};
use crate::run::feed::testkit::{SEC, agent, config, empty_limits, idle_agents, snapshot_with, task};
use andaime_store::{AgentState, TaskRow, TaskState};
use std::collections::HashSet;

/// One open task used to keep twenty idle agents from being fed at all.
#[test]
fn idle_agents_are_fed_when_the_open_work_does_not_reach_them() {
    let limits = empty_limits();
    let agents = idle_agents("build", "builder", 20);
    let configured = [config("build", "builder", 20)];
    for state in [TaskState::Gate, TaskState::SentBack, TaskState::Waiting, TaskState::Running, TaskState::Paused] {
        let tasks = vec![task("T-1", 1, state, "build", "build", &["src/a.rs"])];
        let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
        let mut mem = Memory::default();
        assert!(due(&s, &limits, false, &mut mem, 0).is_empty(), "{state:?}: hungry for thirty seconds first");
        let actions = due(&s, &limits, false, &mut mem, 30 * SEC);
        assert!(matches!(actions.as_slice(), [Action::Fill { ask: 8, .. }]), "{state:?}: {actions:?}");
    }
}

#[test]
fn a_refill_waits_until_the_ready_work_is_under_half_of_what_can_be_taken() {
    let limits = FlowLimits { plan_fill_max_tasks: 64, ..empty_limits() };
    let configured = [config("build", "builder", 20)];
    let ready = |n: i64| -> Vec<TaskRow> {
        (1..=n)
            .map(|i| task(&format!("T-{i}"), i, TaskState::Ready, "build", "build", &[&format!("src/{i}.rs")]))
            .collect()
    };
    let ask = |tasks: &[TaskRow], idle: usize, limits: &FlowLimits| {
        let agents = idle_agents("build", "builder", idle);
        let s = snapshot_with(tasks, &agents, &configured, limits, &HashSet::new(), &[]);
        refill(&s, &s.clusters["build"])
    };
    assert_eq!(ask(&ready(5), 10, &limits), None, "half of the idle agents have work");
    assert_eq!(ask(&ready(4), 10, &limits), Some(6));
    assert_eq!(ask(&ready(1), 1, &limits), None);
    assert_eq!(ask(&[], 1, &limits), Some(1));
    assert_eq!(ask(&ready(1), 0, &limits), None, "nobody is idle");
    // The gate takes six at once: beside the two ready ones there is room for four.
    let gate = FlowLimits { gate_wip_limit: 6, ..limits };
    assert_eq!(ask(&ready(2), 10, &gate), Some(4));
    assert_eq!(ask(&ready(3), 10, &gate), None, "half of what the gate takes is ready");
    assert_eq!(ask(&ready(8), 10, &gate), None);
}

#[test]
fn with_outcomes_nobody_looks_for_work_for_idle_agents() {
    let cluster = || "build".to_owned();
    let all = vec![
        Action::Fill { cluster: cluster(), ask: 8, non_improve: 2 },
        Action::Throttled { cluster: cluster(), reason: String::new() },
        Action::UnblockLease { cluster: cluster(), holders: Vec::new() },
        Action::Escalate { cluster: cluster(), kind: "gate_blocked" },
    ];
    let left = for_what_is_there(all);
    assert!(matches!(left.as_slice(), [Action::UnblockLease { .. }, Action::Escalate { .. }]), "{left:?}");
}

#[test]
fn fill_ask_is_bounded_by_idle_max_tasks_wip_and_gate_headroom_never_twice_idle() {
    let configured = [config("build", "builder", 20)];
    let agents = idle_agents("build", "builder", 20);
    // Wide gate WIP, 20 idle, max 8 -> ask 8.
    let wide = empty_limits();
    let s = snapshot_with(&[], &agents, &configured, &wide, &HashSet::new(), &[]);
    let mut mem = Memory::default();
    assert!(due(&s, &wide, false, &mut mem, 0).is_empty());
    let actions = due(&s, &wide, false, &mut mem, 30 * SEC);
    assert!(
        matches!(actions.as_slice(), [Action::Fill { cluster, ask: 8, non_improve: 2 }] if cluster == "build"),
        "{actions:?}"
    );

    // One idle agent asks for one task, never two.
    let one = idle_agents("build", "builder", 1);
    let s = snapshot_with(&[], &one, &[config("build", "builder", 4)], &wide, &HashSet::new(), &[]);
    let mut mem = Memory::default();
    due(&s, &wide, false, &mut mem, 0);
    let actions = due(&s, &wide, false, &mut mem, 30 * SEC);
    assert!(matches!(actions.as_slice(), [Action::Fill { ask: 1, non_improve: 1, .. }]), "{actions:?}");

    // Cluster WIP cap: 1 configured agent * 2 = 2 -> ask 2.
    let capped = [config("build", "builder", 1)];
    let s = snapshot_with(&[], &agents, &capped, &wide, &HashSet::new(), &[]);
    let mut mem = Memory::default();
    due(&s, &wide, false, &mut mem, 0);
    let actions = due(&s, &wide, false, &mut mem, 30 * SEC);
    assert!(matches!(actions.as_slice(), [Action::Fill { ask: 2, .. }]), "{actions:?}");

    // Gate headroom: default limits (wip limit 3) bound the ask to 3 even with 20 idle.
    let default = FlowLimits::default();
    let s = snapshot_with(&[], &agents, &configured, &default, &HashSet::new(), &[]);
    let mut mem = Memory::default();
    due(&s, &default, false, &mut mem, 0);
    let actions = due(&s, &default, false, &mut mem, 30 * SEC);
    assert!(matches!(actions.as_slice(), [Action::Fill { ask: 3, .. }]), "{actions:?}");
    assert_eq!(s.gate.wip_headroom, 3);

    // Research is not bounded by the build gate's headroom.
    let research_agents = idle_agents("research", "researcher", 20);
    let research_config = [config("research", "researcher", 20)];
    let s = snapshot_with(&[], &research_agents, &research_config, &default, &HashSet::new(), &[]);
    let mut mem = Memory::default();
    due(&s, &default, false, &mut mem, 0);
    let actions = due(&s, &default, false, &mut mem, 30 * SEC);
    assert!(matches!(actions.as_slice(), [Action::Fill { ask: 20, .. }]), "{actions:?}");
    let many = idle_agents("research", "researcher", 60);
    let s = snapshot_with(&[], &many, &[config("research", "researcher", 60)], &default, &HashSet::new(), &[]);
    let mut mem = Memory::default();
    due(&s, &default, false, &mut mem, 0);
    let actions = due(&s, &default, false, &mut mem, 30 * SEC);
    assert!(matches!(actions.as_slice(), [Action::Fill { ask: RESEARCH_FILL_MAX, .. }]), "{actions:?}");
}

#[test]
fn cluster_cooldown_is_not_reset_by_task_adds_elsewhere_or_here_but_progress_resets_it() {
    let limits = empty_limits();
    let configured = [config("research", "researcher", 2), config("build", "builder", 20)];
    let agents = idle_agents("build", "builder", 20);
    let mut mem = Memory::default();
    let s = snapshot_with(&[], &agents, &configured, &limits, &HashSet::new(), &[]);
    assert!(due(&s, &limits, false, &mut mem, 0).is_empty());
    let first = due(&s, &limits, false, &mut mem, 30 * SEC);
    assert!(matches!(first.as_slice(), [Action::Fill { cluster, ask: 8, .. }] if cluster == "build"), "{first:?}");
    assert_eq!(mem.clusters["build"].cooldown_ms, 300 * SEC);

    // Tasks added to another cluster (ready/running) do not touch build's progress key.
    let tasks = vec![
        task("T-1", 1, TaskState::Ready, "build", "research", &["r/a.rs"]),
        task("T-2", 2, TaskState::Running, "build", "research", &["r/b.rs"]),
    ];
    let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
    assert!(due(&s, &limits, false, &mut mem, 120 * SEC).is_empty(), "cooling down");
    assert!(due(&s, &limits, false, &mut mem, 329 * SEC).is_empty(), "still cooling down");

    // After the base cooldown with no build progress: backoff doubles, no ask.
    assert!(due(&s, &limits, false, &mut mem, 330 * SEC).is_empty(), "no-op backoff");
    assert_eq!(mem.clusters["build"].cooldown_ms, 600 * SEC);

    // Build progress (a task merged) resets the backoff to base, and the next ask waits the
    // base cooldown from the last (no-op) ask at 330s.
    let mut tasks = tasks;
    tasks.push(task("T-3", 3, TaskState::Merged, "build", "build", &["src/a.rs"]));
    let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
    assert!(due(&s, &limits, false, &mut mem, 400 * SEC).is_empty(), "backoff reset, still cooling");
    assert_eq!(mem.clusters["build"].cooldown_ms, 300 * SEC);
    assert!(due(&s, &limits, false, &mut mem, 629 * SEC).is_empty(), "base cooldown from the last ask");
    let again = due(&s, &limits, false, &mut mem, 630 * SEC);
    assert!(matches!(again.as_slice(), [Action::Fill { cluster, .. }] if cluster == "build"), "{again:?}");

    // Planner-added ready tasks in the cluster itself do not reset the cooldown either.
    for i in 4..14 {
        tasks.push(task(&format!("T-{i}"), i, TaskState::Ready, "build", "build", &[&format!("src/{i}.rs")]));
    }
    let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
    assert_eq!(mem.clusters["build"].cooldown_ms, 300 * SEC);
    assert!(
        due(&s, &limits, false, &mut mem, 931 * SEC).is_empty(),
        "no Fill while half of the idle agents have ready work"
    );
    assert_eq!(mem.clusters["build"].cooldown_ms, 300 * SEC, "cooldown not reset by a task add");
}

#[test]
fn unblock_is_only_for_actionable_running_holder_leases() {
    let limits = empty_limits();
    let agents = idle_agents("build", "builder", 2);
    let mut holder = task("T-1", 1, TaskState::Running, "build", "build", &["src/**"]);
    holder.owner = Some("builder-01".into());
    let mut holder_mem = agents[0].clone();
    holder_mem.state = AgentState::Tool;
    holder_mem.task_id = Some("T-1".into());
    let blocked = task("T-2", 2, TaskState::Ready, "build", "build", &["src/a.rs"]);
    let configured = [config("build", "builder", 2)];
    let s = snapshot_with(
        &[holder.clone(), blocked.clone()],
        &[holder_mem.clone(), agents[1].clone()],
        &configured,
        &limits,
        &HashSet::new(),
        &[],
    );
    let mut mem = Memory::default();
    assert!(due(&s, &limits, false, &mut mem, 0).is_empty());
    let actions = due(&s, &limits, false, &mut mem, 30 * SEC);
    assert!(
        matches!(actions.as_slice(), [Action::UnblockLease { cluster, holders }] if cluster == "build" && holders == &["T-1".to_owned()]),
        "{actions:?}"
    );
    let req = unblock_request("build", &s.clusters["build"], &["T-1".into()]);
    assert!(req.contains("has 1 idle builder agents and 1 ready task(s) that cannot start"), "{req}");
    assert!(req.contains("lease overlap with running work: 1"), "{req}");
    assert!(req.contains("T-1 (running, owner builder-01, lease_rev 0"), "{req}");
    assert!(req.contains("Do not add new tasks for this cluster"), "{req}");
    assert!(req.contains("unblock, consolidate or narrow existing tasks"), "{req}");
    assert!(req.contains("Do not duplicate existing tasks"), "{req}");

    // Gate/SentBack holders are immutable to the planner: no Unblock, one escalation.
    for state in [TaskState::Gate, TaskState::SentBack] {
        let holder = task("T-1", 1, state, "build", "build", &["src/**"]);
        let s = snapshot_with(&[holder, blocked.clone()], &agents, &configured, &limits, &HashSet::new(), &[]);
        let mut mem = Memory::default();
        let actions = due(&s, &limits, false, &mut mem, 0);
        assert!(
            matches!(actions.as_slice(), [Action::Escalate { cluster, kind: "gate_blocked" }] if cluster == "build"),
            "{state:?}: {actions:?}"
        );
        assert!(due(&s, &limits, false, &mut mem, 10 * SEC).is_empty(), "one escalation per episode");
        assert!(due(&s, &limits, false, &mut mem, 300 * SEC).is_empty(), "never a planner request");
    }

    // A paused holder holding through a live session escalates to the owner instead.
    let mut paused = task("T-1", 1, TaskState::Paused, "build", "build", &["src/**"]);
    paused.owner = Some("builder-01".into());
    let working: HashSet<String> = ["T-1".to_owned()].into_iter().collect();
    let s = snapshot_with(&[paused, blocked.clone()], &agents, &configured, &limits, &working, &[]);
    let mut mem = Memory::default();
    let actions = due(&s, &limits, false, &mut mem, 0);
    assert!(matches!(actions.as_slice(), [Action::Escalate { kind: "paused_blocked", .. }]), "{actions:?}");

    // A lease blocked by a Ready task a live session still works on is not actionable either.
    let working_holder = task("T-1", 1, TaskState::Ready, "build", "build", &["src/**"]);
    let working: HashSet<String> = ["T-1".to_owned()].into_iter().collect();
    let s = snapshot_with(&[working_holder, blocked.clone()], &agents, &configured, &limits, &working, &[]);
    let mut mem = Memory::default();
    let actions = due(&s, &limits, false, &mut mem, 0);
    assert!(matches!(actions.as_slice(), [Action::Escalate { kind: "holder_unactionable", .. }]), "{actions:?}");
}

#[test]
fn a_cluster_that_spent_its_fill_budget_leaves_the_others_theirs() {
    let limits = FlowLimits { plan_fill_requests_per_hour: 1, ..empty_limits() };
    let mut agents = idle_agents("build", "builder", 4);
    agents.extend(idle_agents("study", "researcher", 4));
    let configured = [config("build", "builder", 4), config("study", "researcher", 4)];
    let s = snapshot_with(&[], &agents, &configured, &limits, &HashSet::new(), &[]);
    let mut mem = Memory::default();
    due(&s, &limits, false, &mut mem, 0);
    let study = mem.clusters.get_mut("study").unwrap();
    study.fills = vec![0];
    study.hungry_since = Some(0);
    let actions = due(&s, &limits, false, &mut mem, 30 * SEC);
    assert!(
        matches!(actions.as_slice(), [Action::Fill { cluster: a, .. }, Action::Throttled { cluster: b, .. }]
            if a == "build" && b == "study"),
        "{actions:?}"
    );
    // A request that was not queued costs nothing.
    mem.forget_action("build", true);
    assert!(mem.clusters["build"].fills.is_empty() && mem.clusters["study"].fills == [0]);
}

#[test]
fn live_idle_excludes_unplaced_and_busy_agents_and_blocked_mix_is_not_hungry() {
    let limits = empty_limits();
    let configured = [config("build", "builder", 2)];
    // Unplaced agent: not live idle, so never fed.
    let mut unplaced = agent("builder-01", "build", "builder");
    unplaced.worker_id = None;
    let s = snapshot_with(&[], &[unplaced], &configured, &limits, &HashSet::new(), &[]);
    assert_eq!(s.clusters["build"].idle, 0);
    let mut mem = Memory::default();
    assert!(due(&s, &limits, false, &mut mem, 30 * SEC).is_empty());

    // A cluster with one runnable task and one lease-blocked task is not hungry.
    let agents = idle_agents("build", "builder", 2);
    let mut holder = task("T-1", 1, TaskState::Running, "build", "build", &["src/a.rs"]);
    holder.owner = Some("builder-01".into());
    let blocked_ready = task("T-2", 2, TaskState::Ready, "build", "build", &["src/a.rs"]);
    let runnable = task("T-3", 3, TaskState::Ready, "build", "build", &["src/b.rs"]);
    let s = snapshot_with(&[holder, blocked_ready, runnable], &agents, &configured, &limits, &HashSet::new(), &[]);
    assert_eq!((s.clusters["build"].runnable, s.clusters["build"].blocked_lease), (1, 1));
    let mut mem = Memory::default();
    assert!(due(&s, &limits, false, &mut mem, 0).is_empty());
    assert!(due(&s, &limits, false, &mut mem, 300 * SEC).is_empty());
}

#[test]
fn a_holder_lease_narrowing_resets_unblock_backoff() {
    let limits = empty_limits();
    let agents = idle_agents("build", "builder", 2);
    let mut holder = task("T-1", 1, TaskState::Running, "build", "build", &["src/**"]);
    holder.owner = Some("builder-01".into());
    holder.data.lease_rev = 1;
    let blocked = task("T-2", 2, TaskState::Ready, "build", "build", &["src/a.rs"]);
    let mut holder_mem = agents[0].clone();
    holder_mem.state = AgentState::Tool;
    holder_mem.task_id = Some("T-1".into());
    let configured = [config("build", "builder", 2)];
    let s = snapshot_with(
        &[holder.clone(), blocked.clone()],
        &[holder_mem.clone(), agents[1].clone()],
        &configured,
        &limits,
        &HashSet::new(),
        &[],
    );
    let mut mem = Memory::default();
    due(&s, &limits, false, &mut mem, 0);
    assert!(matches!(due(&s, &limits, false, &mut mem, 30 * SEC).as_slice(), [Action::UnblockLease { .. }]));
    // Another cluster's work does not reset; the holder's lease revision changing does.
    let s_same = snapshot_with(
        &[holder.clone(), blocked.clone()],
        &[holder_mem.clone(), agents[1].clone()],
        &configured,
        &limits,
        &HashSet::new(),
        &[],
    );
    assert!(due(&s_same, &limits, false, &mut mem, 200 * SEC).is_empty());
    let mut changed = holder;
    changed.data.lease_rev = 2;
    let s_changed = snapshot_with(
        &[changed, blocked],
        &[holder_mem, agents[1].clone()],
        &configured,
        &limits,
        &HashSet::new(),
        &[],
    );
    assert!(
        due(&s_changed, &limits, false, &mut mem, 201 * SEC).is_empty(),
        "cooldown still measured from the last ask"
    );
    assert_eq!(mem.clusters["build"].cooldown_ms, 300 * SEC);
    assert!(matches!(due(&s_changed, &limits, false, &mut mem, 330 * SEC).as_slice(), [Action::UnblockLease { .. }]));
}
