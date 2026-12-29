use super::*;
use andaime_store::TaskData;
use serde_json::json;

fn task(id: &str, state: TaskState, files: &[&str]) -> TaskRow {
    TaskRow {
        id: id.into(),
        run_id: 1,
        seq: 1,
        cluster: "build".into(),
        title: id.into(),
        kind: "build".into(),
        priority: "normal".into(),
        state,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: TaskData { files: files.iter().map(|f| (*f).to_owned()).collect(), ..TaskData::default() },
    }
}

fn agent(id: &str, state: AgentState) -> AgentRow {
    AgentRow {
        id: id.into(),
        run_id: 1,
        cluster: "build".into(),
        role: "builder".into(),
        state,
        updated_at: 0,
        worker_id: None,
        task_id: None,
        doing: String::new(),
        turns: 0,
        session: 0,
        paused_reason: String::new(),
        data: json!({}),
        origin: andaime_store::AgentOrigin::Configured,
    }
}

fn set(items: &[&str]) -> HashSet<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn occupancy_follows_state_owner_and_live_sessions() {
    let mut running = task("T-001", TaskState::Running, &["src/**"]);
    running.owner = Some("builder-01".into());
    let ready = task("T-002", TaskState::Ready, &["src/a.rs"]);
    let active = agent("builder-01", AgentState::Idle);
    let paused = agent("builder-01", AgentState::Paused);
    let working = set(&[]);
    let policy = LeasePolicy::Legacy;
    let tasks = [running.clone(), ready.clone()];
    let active_agents = [active.clone()];
    let paused_agents = [paused.clone()];

    let occ = Occupancy::of(&tasks, &active_agents, &working, policy);
    assert!(occ.holds(&running) && occ.occupies(&running));
    assert!(occ.conflict(&ready).is_some());
    let occ = Occupancy::of(&tasks, &paused_agents, &working, policy);
    assert!(!occ.holds(&running) && !occ.occupies(&running));
    assert!(occ.conflict(&ready).is_none(), "a paused owner's running task holds nothing");
    let live = set(&["T-001"]);
    let occ = Occupancy::of(&tasks, &paused_agents, &live, policy);
    assert!(!occ.holds(&running) && occ.occupies(&running), "a live session still works on it");
    assert!(occ.conflict(&ready).is_some());
    // Gate and sent-back work always holds.
    for state in [TaskState::Gate, TaskState::SentBack] {
        let held = task("T-003", state, &["src/**"]);
        let held_tasks = [held.clone(), ready.clone()];
        let occ = Occupancy::of(&held_tasks, &active_agents, &working, policy);
        assert!(occ.holds(&held) && occ.conflict(&ready).is_some());
    }
    // Read-only research never holds or waits.
    let mut research = task("T-004", TaskState::Running, &[]);
    research.kind = "research".into();
    let active_work = set(&["T-004"]);
    let agents = [active];
    let tasks = [research.clone(), ready.clone()];
    let occ = Occupancy::of(&tasks, &agents, &active_work, policy);
    assert!(!occ.holds(&research) && !occ.occupies(&research) && occ.conflict(&ready).is_none());
    assert!(occ.blockers(&research).is_empty());
}

#[test]
fn optimistic_overlaps_are_merge_risks_not_blockers() {
    let mut holder = task("T-001", TaskState::Running, &["src/**"]);
    holder.data.lease_mode = andaime_store::LeaseMode::Optimistic;
    holder.owner = Some("builder-01".into());
    let mut ready = task("T-002", TaskState::Ready, &["src/a.rs"]);
    ready.data.lease_mode = andaime_store::LeaseMode::Optimistic;
    let agents = [agent("builder-01", AgentState::Idle)];
    let none = set(&[]);
    let tasks = [holder, ready.clone()];
    let occ = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Optimistic);
    assert!(occ.blockers(&ready).is_empty());
    assert!(occ.merge_risks(&ready).len() == 1);
    // Under Legacy the same rows are serial and hard-conflict.
    let mut holder = task("T-001", TaskState::Running, &["src/**"]);
    holder.data.lease_mode = andaime_store::LeaseMode::Optimistic;
    holder.owner = Some("builder-01".into());
    let mut ready = task("T-002", TaskState::Ready, &["src/a.rs"]);
    ready.data.lease_mode = andaime_store::LeaseMode::Optimistic;
    let tasks = [holder, ready.clone()];
    let occ = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Legacy);
    assert!(occ.merge_risks(&ready).is_empty());
    assert!(occ.conflict(&ready).is_some());
}

#[test]
fn blockers_note_quotes_and_caps_scopes_and_holders() {
    let mut holder = task("T-001", TaskState::Running, &["src/**", "docs/**"]);
    holder.owner = Some("builder-01".into());
    let ready = task("T-002", TaskState::Ready, &["src/a.rs"]);
    let agents = [agent("builder-01", AgentState::Idle)];
    let none = set(&[]);
    let tasks = [holder, ready.clone()];
    let occ = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Legacy);
    assert_eq!(blockers_note(&occ, &ready), "; blocked by T-001 on \"src/**\"");
    let mut any = task("T-009", TaskState::Gate, &[]);
    any.owner = None;
    let waiting = task("T-010", TaskState::Ready, &["src/a.rs"]);
    let tasks = [any, waiting.clone()];
    let occ = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Legacy);
    assert_eq!(blockers_note(&occ, &waiting), "; blocked by T-009 on any file");
}

#[test]
fn hold_kind_distinguishes_executing_work_from_gate_and_sent_back_reservations() {
    let none = set(&[]);
    let policy = LeasePolicy::Legacy;
    let paused_refs: HashSet<&str> = ["builder-01"].into_iter().collect();
    let ready = task("T-002", TaskState::Ready, &["src/a.rs"]);
    let mut running = task("T-001", TaskState::Running, &["src/**"]);
    running.owner = Some("builder-01".into());
    let tasks = [running.clone(), ready.clone()];
    let active = [agent("builder-01", AgentState::Idle)];
    let paused = [agent("builder-01", AgentState::Paused)];
    let stopped = [agent("builder-01", AgentState::Stopped)];

    // Running with a working owner is executing.
    let occ = Occupancy::of(&tasks, &active, &none, policy);
    assert_eq!(occ.hold_kind(&running), Some(HoldKind::Executing));
    assert!(occ.executing(&running) && !occ.reserved(&running));
    // A paused or stopped owner without a live session holds nothing.
    for agents in [&paused[..], &stopped[..]] {
        let occ = Occupancy::of(&tasks, agents, &none, policy);
        assert_eq!(occ.hold_kind(&running), None);
        assert!(!occ.executing(&running) && !occ.occupies(&running));
        assert!(occ.blockers(&ready).is_empty());
        assert!(!executes_lease(&running, &paused_refs, &none, policy));
    }
    // A live session still working on it holds as executing, even with a paused owner.
    let live = set(&["T-001"]);
    let occ = Occupancy::of_paused(&tasks, paused_refs.clone(), &live, policy);
    assert_eq!(occ.hold_kind(&running), Some(HoldKind::Executing));
    assert!(occ.conflict(&ready).is_some());
    assert!(executes_lease(&running, &paused_refs, &live, policy));

    // Gate and sent-back rows are reservations: they block dispatch hard conflicts but are
    // not executing, whatever the owner's state, and a live session turns them executing.
    for state in [TaskState::Gate, TaskState::SentBack] {
        let mut held = task("T-003", state, &["src/**"]);
        held.owner = Some("builder-01".into());
        let tasks = [held.clone(), ready.clone()];
        let occ = Occupancy::of_paused(&tasks, paused_refs.clone(), &none, policy);
        assert_eq!(occ.hold_kind(&held), Some(HoldKind::Reserved));
        assert!(occ.holds(&held) && occ.occupies(&held));
        assert!(!occ.executing(&held) && occ.reserved(&held));
        assert!(occ.conflict(&ready).is_some(), "a reservation still blocks dispatch");
        assert!(holds_lease(&held, &paused_refs, policy));
        assert!(occupies(&held, &paused_refs, &none, policy));
        assert!(!executes_lease(&held, &paused_refs, &none, policy));
        let work = set(&["T-003"]);
        let live = Occupancy::of_paused(&tasks, paused_refs.clone(), &work, policy);
        assert_eq!(live.hold_kind(&held), Some(HoldKind::Executing));
        assert!(executes_lease(&held, &paused_refs, &work, policy));
    }
}

#[test]
fn terminal_working_entries_are_stale_and_do_not_hold_the_lease() {
    let policy = LeasePolicy::Legacy;
    let paused: HashSet<&str> = HashSet::new();
    let ready = task("T-002", TaskState::Ready, &["src/a.rs"]);
    for state in [TaskState::Merged, TaskState::Replaced] {
        let terminal = task("T-001", state, &["src/**"]);
        let work = set(&["T-001"]);
        let tasks = [terminal.clone(), ready.clone()];
        let occ = Occupancy::of_paused(&tasks, paused.clone(), &work, policy);
        assert_eq!(occ.hold_kind(&terminal), None, "{state}");
        assert!(!occ.occupies(&terminal), "{state}");
        assert!(occ.blockers(&ready).is_empty(), "{state}");
        assert!(!occupies(&terminal, &paused, &work, policy), "{state}");
        assert!(!executes_lease(&terminal, &paused, &work, policy), "{state}");
    }
    // A non-terminal working entry (even Ready or Paused) still holds its lease.
    let ready_work = set(&["T-002"]);
    assert!(occupies(&ready, &paused, &ready_work, policy));
    let mut paused_row = task("T-003", TaskState::Paused, &["src/**"]);
    paused_row.owner = Some("builder-01".into());
    let paused_work = set(&["T-003"]);
    let pair = [paused_row.clone(), ready.clone()];
    let occ = Occupancy::of_paused(&pair, paused.clone(), &paused_work, policy);
    assert_eq!(occ.hold_kind(&paused_row), Some(HoldKind::Executing));
    assert!(occ.conflict(&ready).is_some(), "a winding-down session still writes");
}

#[test]
fn optimistic_research_with_files_is_read_only_while_legacy_and_exclusive_research_still_hold() {
    let none = set(&[]);
    let mut research = task("T-001", TaskState::Running, &["docs/**"]);
    research.kind = "research".into();
    research.owner = Some("builder-01".into());
    let mut build = task("T-002", TaskState::Ready, &["docs/a.md"]);
    build.data.lease_mode = andaime_store::LeaseMode::Optimistic;
    let agents = [agent("builder-01", AgentState::Idle)];
    let tasks = [research.clone(), build.clone()];

    let occ = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Optimistic);
    assert!(!occ.holds(&research) && !occ.occupies(&research));
    assert!(occ.blockers(&build).is_empty() && occ.merge_risks(&build).is_empty());
    let legacy = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Legacy);
    assert!(legacy.holds(&research) && legacy.executing(&research));
    assert!(legacy.conflict(&build).is_some(), "Legacy keeps research files hard");

    // An explicit exclusive scope stays hard under the optimistic policy.
    let mut exclusive = research.clone();
    exclusive.data.exclusive = vec!["resource:db".into()];
    build.data.exclusive = vec!["resource:db".into()];
    let pair = [exclusive.clone(), build.clone()];
    let occ = Occupancy::of(&pair, &agents, &none, LeasePolicy::Optimistic);
    assert!(occ.holds(&exclusive) && occ.executing(&exclusive));
    assert!(occ.conflict(&build).is_some());
}

#[test]
fn merge_risks_use_refined_write_overlap_for_disjoint_optimistic_globs() {
    let none = set(&[]);
    let mut holder = task("T-001", TaskState::Running, &["src/*.py"]);
    holder.data.lease_mode = andaime_store::LeaseMode::Optimistic;
    holder.owner = Some("builder-01".into());
    let mut disjoint = task("T-002", TaskState::Ready, &["src/*.rs"]);
    disjoint.data.lease_mode = andaime_store::LeaseMode::Optimistic;
    let mut overlap = task("T-003", TaskState::Ready, &["src/**"]);
    overlap.data.lease_mode = andaime_store::LeaseMode::Optimistic;
    let agents = [agent("builder-01", AgentState::Idle)];
    let tasks = [holder.clone(), disjoint.clone(), overlap.clone()];
    let occ = Occupancy::of(&tasks, &agents, &none, LeasePolicy::Optimistic);
    assert!(occ.merge_risks(&disjoint).is_empty(), "disjoint suffixes are not merge risk");
    let risks = occ.merge_risks(&overlap);
    assert_eq!(risks.len(), 1);
    assert_eq!(risks[0].scopes, ["src/*.py"]);
    assert!(occ.blockers(&overlap).is_empty(), "soft overlap is not a hard blocker");
}
