//! A task that waits says what for.

use super::*;
use crate::run::dispatch::tests::{agent, optimistic, set, task};
use crate::run::lease::lease_conflict;

#[test]
fn a_lease_conflict_names_the_task_holding_the_overlapping_lease() {
    let mut stuck = task("T-001", 1, "normal", TaskState::Running, &["site/app/chrome/**"]);
    stuck.owner = Some("builder-01".into());
    let mut other = task("T-002", 2, "normal", TaskState::Running, &["site/app/chrome/x.py"]);
    other.owner = Some("builder-02".into());
    let tasks = vec![stuck.clone(), other.clone()];
    let no_paused = HashSet::new();
    assert_eq!(
        lease_conflict(&stuck, &tasks, &no_paused, &HashSet::new(), LeasePolicy::Legacy).as_deref(),
        Some("T-002")
    );
    let paused: HashSet<&str> = ["builder-02"].into_iter().collect();
    assert_eq!(
        lease_conflict(&stuck, &tasks, &paused, &HashSet::new(), LeasePolicy::Legacy),
        None,
        "T-002's owner is paused"
    );
    let working: HashSet<String> = ["T-002".to_owned()].into_iter().collect();
    assert_eq!(
        lease_conflict(&stuck, &tasks, &paused, &working, LeasePolicy::Legacy).as_deref(),
        Some("T-002"),
        "a live session still works on T-002"
    );
    let disjoint = task("T-003", 3, "normal", TaskState::Running, &["site/other/**"]);
    assert_eq!(
        lease_conflict(&stuck, &[stuck.clone(), disjoint.clone()], &no_paused, &HashSet::new(), LeasePolicy::Legacy),
        None
    );
}

#[test]
fn blockers_classify_lease_capacity_worker_and_owner_reasons() {
    // T-001 (gate) holds src/**, blocking T-004.
    // T-005 is ready and disjoint, but the fitting builders are busy.
    // T-006 is ready; its cluster only has an idle agent on an offline worker.
    // T-007 is sent back to a paused owner.
    // T-008 is ready while a live session still works on it.
    let mut holder = task("T-001", 1, "normal", TaskState::Gate, &["src/**"]);
    holder.owner = Some("builder-01".into());
    let mut sent_back = task("T-007", 7, "normal", TaskState::SentBack, &["docs/x.md"]);
    sent_back.updated_at = andaime_store::now_ms();
    sent_back.owner = Some("builder-02".into());

    let mut builder_owner = agent("builder-01", "w-1");
    builder_owner.state = AgentState::Tool;
    builder_owner.task_id = Some("T-001".into());
    let mut builder_busy = agent("builder-03", "w-1");
    builder_busy.state = AgentState::Thinking;
    builder_busy.task_id = Some("T-009".into());
    let mut builder_paused = agent("builder-02", "w-1");
    builder_paused.state = AgentState::Paused;
    builder_paused.task_id = Some("T-007".into());
    let mut other_cluster = agent("tester-01", "w-off");
    other_cluster.cluster = "other".into();
    let mut other_task = task("T-006", 6, "normal", TaskState::Ready, &["other/x.rs"]);
    other_task.cluster = "other".into();
    let mut working = task("T-008", 8, "normal", TaskState::Ready, &["lib/**"]);
    working.updated_at = 1_000;
    let tasks = vec![
        holder,
        task("T-004", 4, "normal", TaskState::Ready, &["src/a.rs"]),
        task("T-005", 5, "normal", TaskState::Ready, &["tests/**"]),
        other_task,
        sent_back,
        working,
    ];
    let agents = vec![builder_owner, builder_busy, builder_paused, other_cluster];
    let online = set(&["w-1"]);
    let working_set = set(&["T-008"]);
    let summary = analyze_blockers(&tasks, &agents, &online, &set(&[]), &working_set, LeasePolicy::Legacy);
    assert_eq!(summary.queue, 5);
    assert_eq!(summary.runnable, 0, "{}", summary.compact());
    assert_eq!(summary.blocked, 5, "{}", summary.compact());
    assert_eq!(
        (
            summary.lease_blocked,
            summary.no_idle_agent,
            summary.worker_unavailable,
            summary.paused_owner,
            summary.working
        ),
        (1, 1, 1, 1, 1),
        "{}",
        summary.compact()
    );
    let blocker = |id: &str| summary.tasks.iter().find(|b| b.task == id).map(|b| &b.blocker);
    assert_eq!(
        blocker("T-004"),
        Some(&Blocker::Lease {
            task: "T-001".into(),
            state: TaskState::Gate,
            owner: Some("builder-01".into()),
            leases: vec!["src/**".into()],
        })
    );
    assert_eq!(blocker("T-005"), Some(&Blocker::NoIdleAgent));
    assert_eq!(blocker("T-006"), Some(&Blocker::WorkerUnavailable { workers: vec!["w-off".into()] }));
    assert_eq!(blocker("T-007"), Some(&Blocker::PausedOwner { agent: "builder-02".into(), state: AgentState::Paused }));
    assert_eq!(blocker("T-008"), Some(&Blocker::Working));
    assert_eq!(summary.holders.len(), 1);
    assert_eq!(summary.holders[0].task, "T-001");
    assert_eq!((summary.holders[0].blocked, summary.holders[0].leases.as_slice()), (1, &["src/**".to_owned()][..]));
    assert!(summary.compact().contains("0 of 5 ready runnable; blocked 5 (lease 1"));
}

#[test]
fn blockers_count_capacity_and_sort_holders_by_blocked_count() {
    // Two disjoint ready tasks and one idle online agent: one runs, the other has no idle agent.
    // Two gate holders block more and fewer ready tasks; the top holder comes first.
    let holder_small = task("T-001", 1, "normal", TaskState::Running, &["docs/a.md"]);
    let holder_big = task("T-002", 2, "normal", TaskState::Gate, &["docs/**"]);
    let tasks = vec![
        holder_small,
        holder_big,
        task("T-003", 3, "normal", TaskState::Ready, &["docs/guides/README.md"]),
        task("T-004", 4, "normal", TaskState::Ready, &["docs/a.md"]),
        task("T-005", 5, "normal", TaskState::Ready, &["src/a.rs"]),
        task("T-006", 6, "normal", TaskState::Ready, &["docs/d.md"]),
        task("T-007", 7, "normal", TaskState::Ready, &["tests/a.rs"]),
    ];
    let agents = vec![agent("builder-01", "w-1")];
    let online = set(&["w-1"]);
    // Keep the capacity scenario separate from the gate WIP cap (2 build holders already
    // occupy 2 of the default 3 WIP slots).
    let wide = FlowLimits { gate_wip_limit: 100, ..FlowLimits::default() };
    let summary =
        analyze_blockers_with_limits(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy, &wide);
    let ids: Vec<&str> = summary.holders.iter().map(|h| h.task.as_str()).collect();
    assert_eq!(ids, ["T-002", "T-001"], "most-blocking holder first: {:?}", summary.holders);
    assert_eq!(
        (summary.holders[0].blocked, summary.holders[1].blocked),
        (3, 1),
        "T-002 blocks T-003, T-004 and T-006 (docs/**), T-001 blocks T-004 (docs/a.md)"
    );
    assert_eq!(summary.lease_blocked, 3, "{}", summary.compact());
    assert_eq!(summary.runnable, 1, "one disjoint task gets the one idle agent: {}", summary.compact());
    assert_eq!(summary.no_idle_agent, 1, "the other disjoint task has no idle agent: {}", summary.compact());
    let no_idle = summary.tasks.iter().find(|b| b.blocker == Blocker::NoIdleAgent).unwrap();
    assert_eq!(no_idle.task, "T-007", "tasks are dispatched by priority then age");
}

#[test]
fn scheduler_reports_merge_risk_without_counting_it_blocked() {
    let mut holder = optimistic(task("T-001", 1, "normal", TaskState::Running, &["docs/**"]));
    holder.owner = Some("builder-01".into());
    let mut ready = optimistic(task("T-002", 2, "normal", TaskState::Ready, &["docs/a.md"]));
    ready.data.lease_mode = andaime_store::LeaseMode::Optimistic;
    let mut owner = agent("builder-01", "w-1");
    owner.state = AgentState::Tool;
    owner.task_id = Some("T-001".into());
    let idle = agent("builder-02", "w-1");
    let online = set(&["w-1"]);
    let summary = analyze_blockers(
        &[holder.clone(), ready.clone()],
        &[owner.clone(), idle.clone()],
        &online,
        &set(&[]),
        &set(&[]),
        LeasePolicy::Optimistic,
    );
    assert_eq!(
        (summary.queue, summary.runnable, summary.blocked, summary.merge_risk),
        (1, 1, 0, 1),
        "{}",
        summary.compact()
    );
    assert_eq!(summary.risks.len(), 1);
    assert_eq!(
        (summary.risks[0].task.as_str(), summary.risks[0].holder.as_str(), summary.risks[0].state),
        ("T-002", "T-001", TaskState::Running)
    );
    assert_eq!(summary.risks[0].scopes, ["docs/**"]);
    assert!(summary.compact().ends_with(", merge risk 1)"), "{}", summary.compact());
    // Legacy reports the same snapshot as a hard block with no merge risk.
    let legacy = analyze_blockers(&[holder, ready], &[owner, idle], &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
    assert_eq!((legacy.blocked, legacy.merge_risk, legacy.risks.len()), (1, 0, 0));
    assert!(!legacy.compact().contains("merge risk"), "{}", legacy.compact());
}
