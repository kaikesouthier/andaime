//! Who gets what, and who has to wait.

use super::*;
use crate::run::dispatch::blockers::{Blocker, BlockerSummary, analyze_blockers, analyze_blockers_with_limits};
use crate::run::dispatch::tests::{agent, optimistic, set, task};
use crate::run::lease::lease_conflict;

/// Eight of nine builders worked on one of three equal workers, and the next task went there
/// too, since its idle builder had the first name.
#[test]
fn new_work_goes_to_the_least_busy_worker_for_its_size() {
    let working = |id: &str, worker: &str| AgentRow {
        state: AgentState::Tool,
        task_id: Some(format!("T-{id}")),
        ..agent(id, worker)
    };
    let order_short = |mut agents: Vec<AgentRow>, slots: &[(&str, u32)], short: &[&str]| -> Vec<String> {
        let slots = slots.iter().map(|(w, n)| ((*w).to_owned(), *n)).collect();
        least_busy_first(&mut agents, &slots, &set(short));
        agents.into_iter().filter(|a| a.task_id.is_none()).map(|a| a.id).collect()
    };
    let order = |agents, slots| order_short(agents, slots, &[]);
    let agents = || {
        vec![
            agent("b-1", "w-1"),
            working("b-2", "w-1"),
            working("b-3", "w-1"),
            agent("b-4", "w-2"),
            agent("b-5", "w-2"),
            agent("b-6", "w-3"),
            working("b-7", "w-3"),
        ]
    };
    let equal = [("w-1", 16), ("w-2", 16), ("w-3", 16)];
    assert_eq!(order(agents(), &equal), ["b-4", "b-5", "b-6", "b-1"], "the second on w-2 comes after its first");
    let sized = [("w-1", 32), ("w-2", 4), ("w-3", 16)];
    assert_eq!(order(agents(), &sized), ["b-4", "b-1", "b-6", "b-5"], "a large worker carries more");
    assert_eq!(order(agents(), &[]), ["b-4", "b-5", "b-6", "b-1"], "by number while nothing is known of them");
    let short = order_short(agents(), &equal, &["w-2"]);
    assert_eq!(short, ["b-6", "b-1", "b-4", "b-5"], "a worker whose disk is nearly full comes last");
}

#[test]
fn a_task_whose_lease_overlaps_running_work_waits() {
    let tasks = vec![
        task("T-001", 1, "normal", TaskState::Running, &["src/links/**"]),
        task("T-002", 2, "normal", TaskState::Ready, &["src/links/store.py"]),
        task("T-003", 3, "normal", TaskState::Ready, &["src/plans/**"]),
        task("T-004", 4, "normal", TaskState::Ready, &["src/plans/picker.py"]),
    ];
    let agents = vec![agent("builder-01", "w-1"), agent("builder-02", "w-1"), agent("builder-03", "w-1")];
    let picks = assign(&tasks, &agents, &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy);
    let given: Vec<&str> = picks.iter().map(|p| p.task.as_str()).collect();
    assert_eq!(given, ["T-003"], "T-002 overlaps a running task, T-004 overlaps T-003 given in the same pass");
}

#[test]
fn tasks_go_by_priority_then_age_to_idle_agents_on_online_workers() {
    let tasks = vec![
        task("T-001", 1, "improve", TaskState::Ready, &["a/**"]),
        task("T-002", 2, "normal", TaskState::Ready, &["b/**"]),
        task("T-003", 3, "path", TaskState::Ready, &["c/**"]),
        task("T-004", 4, "normal", TaskState::Ready, &["d/**"]),
        task("T-005", 5, "control", TaskState::Waiting, &["e/**"]),
    ];
    let mut busy_agent = agent("builder-04", "w-1");
    busy_agent.task_id = Some("T-009".into());
    let agents = vec![
        agent("builder-01", "w-1"),
        agent("builder-02", "w-2"),
        agent("builder-03", "w-off"),
        busy_agent,
        agent("builder-05", "w-1"),
    ];
    let picks = assign(&tasks, &agents, &set(&["w-1", "w-2"]), &set(&["builder-05"]), &set(&[]), LeasePolicy::Legacy);
    let given: Vec<(&str, &str)> = picks.iter().map(|p| (p.task.as_str(), p.agent.as_str())).collect();
    assert_eq!(given, [("T-003", "builder-01"), ("T-002", "builder-02")]);
}

#[test]
fn work_that_was_held_goes_to_an_agent_that_does_not_know_it_if_there_is_one() {
    let mut held = task("T-001", 1, "normal", TaskState::Ready, &["src/**"]);
    held.data.worked_by = vec!["builder-01".into()];
    let agents = [agent("builder-01", "w-1"), agent("builder-02", "w-1")];
    let given = |agents: &[AgentRow]| {
        let tasks = std::slice::from_ref(&held);
        assign(tasks, agents, &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy).remove(0).agent
    };
    assert_eq!(given(&agents), "builder-02");
    assert_eq!(given(&agents[..1]), "builder-01", "it does not wait for another one");
}

#[test]
fn sent_back_work_waits_for_its_owner_and_research_never_conflicts() {
    let mut back = task("T-001", 1, "normal", TaskState::SentBack, &["src/**"]);
    back.owner = Some("builder-02".into());
    let mut research = task("T-002", 2, "normal", TaskState::Ready, &[]);
    research.kind = "research".into();
    let blocked = task("T-003", 3, "normal", TaskState::Ready, &["src/x.py"]);
    let agents = vec![agent("builder-01", "w-1"), agent("builder-02", "w-1")];
    let picks = assign(&[back, research, blocked], &agents, &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy);
    let given: Vec<(&str, &str)> = picks.iter().map(|p| (p.task.as_str(), p.agent.as_str())).collect();
    assert_eq!(given, [("T-001", "builder-02"), ("T-002", "builder-01")]);
}

#[test]
fn sent_back_work_goes_to_another_agent_when_its_owner_does_not_come_for_it() {
    let now = andaime_store::now_ms();
    let mut back = task("T-001", 1, "normal", TaskState::SentBack, &["src/**"]);
    back.owner = Some("builder-01".into());
    let mut paused = agent("builder-01", "w-1");
    paused.state = AgentState::Paused;
    let mut busy = agent("builder-01", "w-1");
    busy.task_id = Some("T-009".into());
    let mut far = agent("builder-03", "w-1");
    far.cluster = "research".into();
    let other = agent("builder-02", "w-1");
    let given = |waited: i64, owner: Option<&AgentRow>| -> (Vec<String>, BlockerSummary) {
        let tasks = [TaskRow { updated_at: now - waited, ..back.clone() }];
        let agents: Vec<AgentRow> = [far.clone(), other.clone()].into_iter().chain(owner.cloned()).collect();
        let (online, none) = (set(&["w-1"]), set(&[]));
        let picks = assign(&tasks, &agents, &online, &none, &none, LeasePolicy::Legacy);
        let summary = analyze_blockers(&tasks, &agents, &online, &none, &none, LeasePolicy::Legacy);
        assert_eq!(picks.len(), summary.runnable, "the analysis says what a pass does");
        (picks.into_iter().map(|p| p.agent).collect(), summary)
    };
    for owner in [Some(&paused), Some(&busy), None] {
        assert!(given(OWNER_WAIT_MS - 60_000, owner).0.is_empty(), "it waits first: {owner:?}");
        assert_eq!(given(OWNER_WAIT_MS, owner).0, ["builder-02"], "{owner:?}");
    }
    let blocked = given(OWNER_WAIT_MS - 60_000, Some(&paused)).1;
    assert!(matches!(blocked.tasks[0].blocker, Blocker::PausedOwner { .. }), "{blocked:?}");
    let idle = agent("builder-01", "w-1");
    assert_eq!(given(OWNER_WAIT_MS, Some(&idle)).0, ["builder-01"], "an owner that is idle goes first");
}

#[test]
fn sent_back_owner_must_fit_the_cluster_and_not_by() {
    let now = andaime_store::now_ms();
    let mut back = task("T-001", 1, "normal", TaskState::SentBack, &["src/**"]);
    back.owner = Some("builder-01".into());
    let owner = agent("builder-01", "w-1");
    let other = agent("builder-02", "w-1");
    let (online, none) = (set(&["w-1"]), set(&[]));
    let given = |task: &TaskRow, agents: &[AgentRow], updated_at: i64| -> Vec<String> {
        let tasks = [TaskRow { updated_at, ..task.clone() }];
        let picks = assign(&tasks, agents, &online, &none, &none, LeasePolicy::Legacy);
        let summary = analyze_blockers(&tasks, agents, &online, &none, &none, LeasePolicy::Legacy);
        assert_eq!(picks.len(), summary.runnable, "the analysis says what a pass does");
        picks.into_iter().map(|p| p.agent).collect()
    };
    // Normal fast path: the owner that fits its cluster and is not in not_by goes first at once.
    let fitting = [owner.clone(), other.clone()];
    assert_eq!(given(&back, &fitting, now), ["builder-01"]);

    // An owner that moved to another cluster cannot take the work, nor keep it fresh.
    let away = AgentRow { cluster: "web".into(), ..owner.clone() };
    let agents = [away, other.clone()];
    assert!(given(&back, &agents, now).is_empty(), "the wrong-cluster owner must not take it");
    assert_eq!(given(&back, &agents, now - OWNER_WAIT_MS), ["builder-02"], "a fitting agent goes once aged");

    // An owner of the cluster in not_by cannot take it either.
    let mut excluded = back.clone();
    excluded.data.not_by = vec!["builder-01".into()];
    let agents = [owner, other];
    assert!(given(&excluded, &agents, now).is_empty(), "the not_by owner must not take it");
    assert_eq!(given(&excluded, &agents, now - OWNER_WAIT_MS), ["builder-02"], "a fitting agent goes once aged");
}

#[test]
fn sent_back_work_on_the_path_does_not_wait_for_an_owner_at_work_elsewhere() {
    let now = andaime_store::now_ms();
    let mut other = task("T-009", 9, "normal", TaskState::Running, &["docs/**"]);
    other.owner = Some("builder-01".into());
    let mut busy = agent("builder-01", "w-1");
    busy.state = AgentState::Tool;
    busy.task_id = Some("T-009".into());
    let agents = [busy, agent("builder-02", "w-1")];
    let given = |priority: &str, running: bool| -> Vec<String> {
        let mut back = task("T-001", 1, priority, TaskState::SentBack, &["src/**"]);
        back.owner = Some("builder-01".into());
        back.updated_at = now;
        let tasks: Vec<TaskRow> = [back].into_iter().chain(running.then(|| other.clone())).collect();
        let (online, none) = (set(&["w-1"]), set(&[]));
        let picks = assign(&tasks, &agents, &online, &none, &none, LeasePolicy::Legacy);
        let summary = analyze_blockers(&tasks, &agents, &online, &none, &none, LeasePolicy::Legacy);
        assert_eq!(picks.len(), summary.runnable, "the analysis says what a pass does");
        picks.into_iter().map(|p| p.agent).collect()
    };
    assert_eq!(given("path", true), ["builder-02"]);
    assert!(given("path", false).is_empty(), "an owner that is not on another task may come at once");
    assert!(given("normal", true).is_empty(), "other work waits for the agent that knows it");
}

#[test]
fn a_task_goes_to_nobody_who_must_not_have_it() {
    let agents = [agent("builder-01", "w-1"), agent("builder-02", "w-1")];
    let given = |not_by: &[&str]| -> Vec<String> {
        let mut one = task("T-001", 1, "path", TaskState::Ready, &["src/**"]);
        one.data.not_by = not_by.iter().map(|a| (*a).to_owned()).collect();
        let (online, none) = (set(&["w-1"]), set(&[]));
        let picks = assign(&[one.clone()], &agents, &online, &none, &none, LeasePolicy::Legacy);
        let summary = analyze_blockers(&[one], &agents, &online, &none, &none, LeasePolicy::Legacy);
        assert_eq!(picks.len(), summary.runnable, "the analysis says what a pass does");
        picks.into_iter().map(|p| p.agent).collect()
    };
    assert_eq!(given(&[]), ["builder-01"]);
    assert_eq!(given(&["builder-01"]), ["builder-02"]);
    assert!(given(&["builder-01", "builder-02"]).is_empty());
}

#[test]
fn a_task_a_live_session_still_works_on_is_not_given_again_and_holds_its_lease() {
    // T-001 was taken from its agent by its row alone: its session has not ended yet.
    let tasks = vec![
        task("T-001", 1, "normal", TaskState::Ready, &["src/links/**"]),
        task("T-002", 2, "normal", TaskState::Ready, &["src/links/store.py"]),
        task("T-003", 3, "normal", TaskState::Ready, &["src/plans/**"]),
    ];
    let agents = vec![agent("builder-02", "w-1"), agent("builder-03", "w-1")];
    let picks = assign(&tasks, &agents, &set(&["w-1"]), &set(&["builder-01"]), &set(&["T-001"]), LeasePolicy::Legacy);
    let given: Vec<&str> = picks.iter().map(|p| p.task.as_str()).collect();
    assert_eq!(given, ["T-003"]);
}

#[test]
fn a_paused_or_stopped_owners_running_task_does_not_hold_its_lease() {
    let ready = || task("T-002", 2, "normal", TaskState::Ready, &["site/app/chrome/__init__.py"]);
    let mut stuck = task("T-001", 1, "normal", TaskState::Running, &["site/app/chrome/**"]);
    stuck.owner = Some("builder-01".into());
    let mut paused = agent("builder-01", "w-1");
    paused.state = AgentState::Paused;
    paused.task_id = Some("T-001".into());
    let mut stopped = paused.clone();
    stopped.state = AgentState::Stopped;
    let other = agent("builder-02", "w-1");

    let given = |owner: &AgentRow| -> Vec<String> {
        assign(
            &[stuck.clone(), ready()],
            &[owner.clone(), other.clone()],
            &set(&["w-1"]),
            &set(&[]),
            &set(&[]),
            LeasePolicy::Legacy,
        )
        .into_iter()
        .map(|p| p.task)
        .collect()
    };
    assert_eq!(given(&paused), ["T-002"], "a paused owner's running task blocks nothing");
    assert_eq!(given(&stopped), ["T-002"], "a stopped owner's running task blocks nothing");
    let mut active = paused.clone();
    active.state = AgentState::Idle;
    assert!(given(&active).is_empty(), "a running task with a working owner holds its lease");
    // A task a live session still works on holds its lease even with its owner paused.
    let working = set(&["T-001"]);
    let picks = assign(
        &[stuck.clone(), ready()],
        &[paused.clone(), other.clone()],
        &set(&["w-1"]),
        &set(&[]),
        &working,
        LeasePolicy::Legacy,
    );
    assert!(picks.is_empty(), "the session has not ended yet: {picks:?}");
    // Work the gate sent back keeps its lease whatever its owner's state.
    let mut back = task("T-003", 3, "normal", TaskState::SentBack, &["site/app/chrome/**"]);
    back.owner = Some("builder-01".into());
    back.updated_at = andaime_store::now_ms();
    let picks =
        assign(&[back, ready()], &[paused.clone(), other], &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy);
    assert!(picks.is_empty(), "sent-back work still holds its lease: {picks:?}");
}

#[test]
fn research_tasks_ignore_leases_and_any_file_lease_blocks_all_writes() {
    let mut research = task("T-002", 2, "normal", TaskState::Ready, &[]);
    research.kind = "research".into();
    let tasks = vec![
        task("T-001", 1, "normal", TaskState::Running, &["docs/**"]),
        research,
        task("T-003", 3, "normal", TaskState::Ready, &["docs/x.md"]),
    ];
    let agents = vec![agent("builder-01", "w-1"), agent("builder-02", "w-1")];
    let summary = analyze_blockers(&tasks, &agents, &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy);
    assert_eq!(summary.runnable, 1, "the research task runs: {}", summary.compact());
    assert_eq!(summary.lease_blocked, 1);
    let empty = analyze_blockers(
        &[
            task("T-001", 1, "normal", TaskState::Gate, &[]),
            task("T-002", 2, "normal", TaskState::Ready, &["src/a.rs"]),
        ],
        &agents[..1],
        &set(&["w-1"]),
        &set(&[]),
        &set(&[]),
        LeasePolicy::Legacy,
    );
    assert_eq!(empty.lease_blocked, 1, "an empty lease names any file");
    assert!(empty.holders[0].leases.is_empty());
}

#[test]
fn a_research_task_with_an_explicit_lease_waits_and_blocks_like_any_other() {
    let mut research = task("T-002", 2, "normal", TaskState::Ready, &["docs/x.md"]);
    research.kind = "research".into();
    let running = task("T-001", 1, "normal", TaskState::Running, &["docs/**"]);
    let tasks = vec![running, research.clone()];
    let none: HashSet<&str> = HashSet::new();
    let no_work = set(&[]);
    assert_eq!(lease_conflict(&research, &tasks, &none, &no_work, LeasePolicy::Legacy).as_deref(), Some("T-001"));
    let agents = vec![agent("researcher-01", "w-1"), agent("builder-01", "w-1")];
    let summary = analyze_blockers(&tasks, &agents, &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy);
    let row = summary.tasks.iter().find(|b| b.task == "T-002").unwrap();
    assert!(matches!(row.blocker, Blocker::Lease { .. }), "{}", summary.compact());
    let waiting = task("T-003", 3, "normal", TaskState::Ready, &["docs/x.md"]);
    let mut holder = task("T-004", 4, "normal", TaskState::Gate, &[]);
    holder.data.files = vec!["docs/**".into()];
    assert_eq!(
        lease_conflict(&waiting, &[holder, waiting.clone()], &none, &no_work, LeasePolicy::Legacy).as_deref(),
        Some("T-004")
    );
    let mut held_research = research;
    held_research.state = TaskState::Gate;
    let tasks = vec![held_research, waiting];
    let summary = analyze_blockers(&tasks, &agents, &set(&["w-1"]), &set(&[]), &set(&[]), LeasePolicy::Legacy);
    assert_eq!(summary.lease_blocked, 1, "an explicit research lease blocks a ready task: {}", summary.compact());
}

#[test]
fn optimistic_broad_holder_leaves_narrow_tasks_runnable() {
    let mut holder = optimistic(task("T-001", 1, "normal", TaskState::Running, &["docs/**"]));
    holder.owner = Some("builder-01".into());
    let mut tasks = vec![holder];
    for i in 2..=9 {
        tasks.push(optimistic(task(&format!("T-00{i}"), i, "normal", TaskState::Ready, &["docs/topic.md"])));
    }
    let mut agents = vec![agent("builder-01", "w-1")];
    agents[0].state = AgentState::Tool;
    agents[0].task_id = Some("T-001".into());
    for i in 2..=9 {
        agents.push(agent(&format!("builder-{i:02}"), "w-1"));
    }
    let online = set(&["w-1"]);
    // Lease behavior only: lift the gate WIP cap so every task can be considered.
    let wide = FlowLimits { gate_wip_limit: 100, ..FlowLimits::default() };
    let picks = assign_with_limits(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Optimistic, &wide);
    assert_eq!(picks.len(), 8, "every narrow optimistic task runs beside the broad writer");
    let picks = assign_with_limits(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy, &wide);
    assert!(picks.is_empty(), "under legacy the broad lease blocks every overlapping task");

    // A serial holder still blocks optimistic narrow tasks.
    let mut serial = task("T-001", 1, "normal", TaskState::Running, &["docs/**"]);
    serial.owner = Some("builder-01".into());
    let mut serial_tasks = vec![serial];
    for i in 2..=9 {
        serial_tasks.push(optimistic(task(&format!("T-00{i}"), i, "normal", TaskState::Ready, &["docs/topic.md"])));
    }
    assert!(
        assign_with_limits(&serial_tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Optimistic, &wide)
            .is_empty()
    );

    // Read-only research never waits on a serial holder.
    let mut research = task("T-001", 1, "normal", TaskState::Running, &[]);
    research.kind = "research".into();
    let ready = task("T-002", 2, "normal", TaskState::Ready, &["docs/a.md"]);
    let agents = vec![agent("builder-01", "w-1"), agent("builder-02", "w-1")];
    let picks = assign(&[research, ready], &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
    assert_eq!(picks.len(), 1, "research is read-only and blocks nothing");

    // An exclusive resource blocks an overlapping writer even in optimistic mode.
    let mut exclusive = optimistic(task("T-001", 1, "normal", TaskState::Running, &["src/a.rs"]));
    exclusive.data.exclusive = vec!["resource:db".into()];
    exclusive.owner = Some("builder-01".into());
    let mut writer = optimistic(task("T-002", 2, "normal", TaskState::Ready, &["src/b.rs"]));
    writer.data.exclusive = vec!["resource:db".into()];
    let picks = assign(&[exclusive, writer], &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Optimistic);
    assert!(picks.is_empty(), "the shared resource serializes them");
}

#[test]
fn equal_priority_disjoint_tasks_are_preferred_over_overlapping_ones() {
    let mut holder = optimistic(task("T-001", 1, "normal", TaskState::Running, &["docs/**"]));
    holder.owner = Some("builder-99".into());
    let overlapping = optimistic(task("T-002", 2, "normal", TaskState::Ready, &["docs/a.md"]));
    let disjoint = optimistic(task("T-003", 3, "normal", TaskState::Ready, &["src/a.rs"]));
    let tasks = vec![holder, overlapping, disjoint];
    let one = vec![agent("builder-01", "w-1")];
    let online = set(&["w-1"]);
    let picks = assign(&tasks, &one, &online, &set(&[]), &set(&[]), LeasePolicy::Optimistic);
    assert_eq!(picks.iter().map(|p| p.task.as_str()).collect::<Vec<_>>(), ["T-003"]);
    let mut two = one.clone();
    two.push(agent("builder-02", "w-1"));
    let picks = assign(&tasks, &two, &online, &set(&[]), &set(&[]), LeasePolicy::Optimistic);
    assert_eq!(picks.iter().map(|p| p.task.as_str()).collect::<Vec<_>>(), ["T-003", "T-002"]);
    // Under legacy the overlapping task is blocked, not merely ordered later.
    let picks = assign(&tasks, &two, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
    assert_eq!(picks.iter().map(|p| p.task.as_str()).collect::<Vec<_>>(), ["T-003"]);
}

#[test]
fn priorities_are_read_by_name() {
    assert_eq!(priority_of("PATH"), Priority::Path);
    assert_eq!(priority_of("p0"), Priority::Control);
    assert_eq!(priority_of("whatever"), Priority::Normal);
    assert_eq!(priority_of("improve"), Priority::Improve);
}

#[test]
fn gate_wip_limit_defers_ready_build_tasks_but_not_research_or_sent_back() {
    // One Running build task and one Gate build task already fill 2 of the 3 WIP slots.
    let mut running = task("T-001", 1, "normal", TaskState::Running, &["a/**"]);
    running.owner = Some("builder-99".into());
    let gate = task("T-002", 2, "normal", TaskState::Gate, &["b/**"]);
    let ready1 = task("T-003", 3, "normal", TaskState::Ready, &["c/**"]);
    let ready2 = task("T-004", 4, "normal", TaskState::Ready, &["d/**"]);
    let ready3 = task("T-005", 5, "normal", TaskState::Ready, &["e/**"]);
    let mut research = task("T-006", 6, "normal", TaskState::Ready, &[]);
    research.kind = "research".into();
    research.cluster = "research".into();
    let mut back = task("T-007", 7, "normal", TaskState::SentBack, &["f/**"]);
    back.owner = Some("builder-06".into());
    let mut agents: Vec<AgentRow> = (1..=6).map(|i| agent(&format!("builder-{i:02}"), "w-1")).collect();
    let researcher = agent("research-01", "w-1");
    let mut researcher = researcher;
    researcher.cluster = "research".into();
    researcher.role = "researcher".into();
    agents.push(researcher);
    let online = set(&["w-1"]);
    let tasks = vec![running, gate, ready1, ready2, ready3, research, back];
    // Running + Gate + SentBack are already 3 build tasks in WIP; lift the cap to 4 so one
    // new Ready build task fits while the next two are deferred.
    let limits = FlowLimits { gate_wip_limit: 4, ..FlowLimits::default() };
    let picks = assign_with_limits(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy, &limits);
    let given: Vec<&str> = picks.iter().map(|p| p.task.as_str()).collect();
    assert_eq!(
        given,
        ["T-003", "T-006", "T-007"],
        "one ready build fits (wip 3 -> 4), research is exempt, sent-back proceeds: {picks:?}"
    );
    assert_eq!(initial_gate_wip(&tasks), 3);
    let summary =
        analyze_blockers_with_limits(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy, &limits);
    assert_eq!(summary.gate_wip, 2, "T-004 and T-005 are deferred: {}", summary.compact());
    assert!(summary.compact().contains("gate wip 2"), "{}", summary.compact());
    assert_eq!(summary.runnable, 3, "T-003, T-006 and T-007 run: {}", summary.compact());
    let deferred: Vec<&str> = summary
        .tasks
        .iter()
        .filter(|b| matches!(b.blocker, Blocker::GateWip { .. }))
        .map(|b| b.task.as_str())
        .collect();
    assert_eq!(deferred, ["T-004", "T-005"]);
    assert!(matches!(
        summary.tasks.iter().find(|b| b.task == "T-004").map(|b| &b.blocker),
        Some(Blocker::GateWip { wip: 4, limit: 4 })
    ));
    // The default limit (3) defers every new ready build task because WIP is already 3/3.
    let defaults = assign(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
    let given: Vec<&str> = defaults.iter().map(|p| p.task.as_str()).collect();
    assert_eq!(given, ["T-006", "T-007"], "research and sent-back still run at the gate WIP cap: {defaults:?}");
    // A larger explicit limit restores the old behavior.
    let wide = FlowLimits { gate_wip_limit: 10, ..FlowLimits::default() };
    let picks = assign_with_limits(&tasks, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy, &wide);
    assert_eq!(picks.len(), 5, "{picks:?}");
    // What is urgent waits for nobody's work in the gate, and is given away first.
    let mut urgent = tasks;
    urgent[4].data.mends = 1;
    let picks = assign(&urgent, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
    let given: Vec<&str> = picks.iter().map(|p| p.task.as_str()).collect();
    assert_eq!(given, ["T-005", "T-006", "T-007"], "{picks:?}");
    let summary = analyze_blockers(&urgent, &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
    assert_eq!((summary.runnable, summary.gate_wip), (3, 2), "{}", summary.compact());
}

#[test]
fn what_a_goal_waits_for_begins_although_small_work_fills_the_gate() {
    let mut tasks: Vec<TaskRow> =
        (1..=8).map(|i| task(&format!("T-{i:03}"), i, "improve", TaskState::Gate, &[&format!("g{i}/**")])).collect();
    let ready = |id: &str, seq: i64, priority: &str| task(id, seq, priority, TaskState::Ready, &[&format!("{id}/**")]);
    tasks.extend([ready("T-101", 101, "improve"), ready("T-102", 102, "normal")]);
    tasks.extend([ready("T-103", 103, "path"), ready("T-104", 104, "path"), ready("T-105", 105, "path")]);
    let agents: Vec<AgentRow> = (1..=6).map(|i| agent(&format!("builder-{i:02}"), "w-1")).collect();
    let (online, none) = (set(&["w-1"]), set(&[]));
    let limits = FlowLimits { gate_wip_limit: 8, ..FlowLimits::default() };
    let picks = assign_with_limits(&tasks, &agents, &online, &none, &none, LeasePolicy::Legacy, &limits);
    let given: Vec<&str> = picks.iter().map(|p| p.task.as_str()).collect();
    assert_eq!(given, ["T-103", "T-104"], "a quarter of eight, and nothing else: {picks:?}");
    let summary = analyze_blockers_with_limits(&tasks, &agents, &online, &none, &none, LeasePolicy::Legacy, &limits);
    assert_eq!((summary.runnable, summary.gate_wip), (2, 3), "{}", summary.compact());
    let of = |id: &str| summary.tasks.iter().find(|b| b.task == id).map(|b| &b.blocker);
    assert!(matches!(of("T-105"), Some(Blocker::GateWip { wip: 10, limit: 10 })), "{}", summary.compact());
    assert!(matches!(of("T-101"), Some(Blocker::GateWip { limit: 8, .. })), "{}", summary.compact());
}

#[test]
fn repair_pending_tasks_are_held_out_of_dispatch_and_reported() {
    let ready = task("T-001", 1, "normal", TaskState::Ready, &["a/**"]);
    let mut pending = task("T-002", 2, "normal", TaskState::Ready, &["b/**"]);
    pending.data.repair_pending = true;
    let agents = vec![agent("builder-01", "w-1"), agent("builder-02", "w-1")];
    let online = set(&["w-1"]);
    let picks = assign(&[ready.clone(), pending.clone()], &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
    assert_eq!(picks.iter().map(|p| p.task.as_str()).collect::<Vec<_>>(), ["T-001"]);
    let summary = analyze_blockers(&[ready, pending], &agents, &online, &set(&[]), &set(&[]), LeasePolicy::Legacy);
    assert_eq!((summary.runnable, summary.blocked, summary.repair_pending), (1, 1, 1));
    assert!(matches!(
        summary.tasks.iter().find(|b| b.task == "T-002").map(|b| &b.blocker),
        Some(Blocker::RepairPending)
    ));
    assert!(summary.compact().contains("repair pending 1"), "{}", summary.compact());
}
