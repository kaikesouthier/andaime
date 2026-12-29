//! Which entries are checked together, and in what order they come.

use super::*;
use andaime_store::{AttemptState, GateAttemptRow, GateState, LeaseMode, TaskData};

pub(super) const NOW: i64 = 10_000_000;

pub(in crate::run::gate) fn task(id: &str, state: TaskState, files: &[&str], priority: &str) -> TaskRow {
    TaskRow {
        id: id.into(),
        run_id: 1,
        seq: 1,
        cluster: "build".into(),
        title: id.into(),
        kind: "build".into(),
        priority: priority.into(),
        state,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: TaskData { files: files.iter().map(|f| (*f).to_owned()).collect(), ..TaskData::default() },
    }
}

pub(super) fn gate(id: i64, task_id: &str, entered_at: i64) -> GateRow {
    GateRow {
        id,
        run_id: 1,
        task_id: task_id.into(),
        entered_at,
        started_at: None,
        done_at: None,
        state: GateState::Queued,
        checks: Vec::new(),
        reason: String::new(),
        commit_sha: None,
        checks_commit_sha: None,
        checks_tree_sha: None,
    }
}

pub(super) fn worker(id: &str, capacity: u32, busy: u32) -> WorkerView {
    let id = id.into();
    WorkerView { id, capacity, busy, pressure: 0, attempts: 0, groups: 0, max_attempts: 1, cleanup: true }
}

pub(super) fn no_set() -> HashSet<String> {
    HashSet::new()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn picks_for<'a>(
    ranked: &'a [RankedEntry],
    tasks: &'a [TaskRow],
    workers: &'a [WorkerView],
    free_slots: &'a [u32],
    reserve: u32,
    serial: bool,
    retry_blocked: &'a HashSet<i64>,
    width: u32,
) -> (SelectionOutcome, HashSet<String>, HashSet<String>) {
    let (paused, working) = (no_set(), no_set());
    let input = SelectionInput {
        ranked,
        tasks,
        paused_agents: &paused,
        working: &working,
        policy: LeasePolicy::Legacy,
        workers,
        free_slots,
        reserve,
        serial,
        retry_blocked,
        pooled: false,
    };
    (select_entries(&input, |_| width), paused, working)
}

#[test]
fn rank_waiting_orders_promotion_priority_blocked_and_age() {
    let tasks = vec![
        task("T-001", TaskState::Gate, &["docs/a.md"], "normal"),
        task("T-002", TaskState::Gate, &["docs/guides/README.md"], "normal"),
        task("T-003", TaskState::Gate, &["src/x.rs"], "path"),
        task("T-004", TaskState::Ready, &["docs/guides/README.md"], "normal"),
    ];
    let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0), gate(3, "T-003", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    assert_eq!(ranked.iter().map(|r| r.entry.id).collect::<Vec<_>>(), [3, 2, 1], "priority, blocked, id");
    assert_eq!(ranked[1].blocked, 1, "T-002 blocks the ready task");

    // A promoted entry goes first; an old Improve entry gains one band, not more.
    let promoted: HashSet<i64> = [1].into();
    let ranked = rank_waiting(&entries, &tasks, &promoted, NOW, false, LeasePolicy::Legacy);
    assert_eq!(ranked[0].entry.id, 1, "sibling-loss promotion comes first");
    let pair = vec![
        task("T-001", TaskState::Gate, &["docs/a.md"], "improve"),
        task("T-002", TaskState::Gate, &["docs/b.md"], "normal"),
    ];
    let old = vec![gate(10, "T-001", NOW - AGE_PROMOTE_MS - 1), gate(11, "T-002", NOW)];
    let serial = rank_waiting(&old, &pair, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    assert_eq!(serial[0].entry.id, 11, "without aging, normal beats improve");
    let aged = rank_waiting(&old, &pair, &HashSet::new(), NOW, true, LeasePolicy::Legacy);
    assert_eq!(aged.iter().map(|r| r.entry.id).collect::<Vec<_>>(), [10, 11], "aged improve ties normal, id breaks it");
    let control = vec![task("T-003", TaskState::Gate, &["src/x.rs"], "control")];
    let entries = vec![gate(1, "T-003", NOW - AGE_PROMOTE_MS - 1)];
    let ranked = rank_waiting(&entries, &control, &HashSet::new(), NOW, true, LeasePolicy::Legacy);
    assert_eq!(ranked[0].entry.id, 1, "control stays control");
}

#[test]
fn select_entries_picks_pairwise_disjoint_non_empty_leases_only() {
    let tasks = vec![
        task("T-001", TaskState::Gate, &["src/a.rs"], "normal"),
        task("T-002", TaskState::Gate, &["docs/b.md"], "normal"),
        task("T-003", TaskState::Gate, &["src/**"], "normal"),
        task("T-004", TaskState::Gate, &[], "normal"),
    ];
    let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0), gate(3, "T-003", 0), gate(4, "T-004", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0)];
    let free = [0, 1, 2];
    let blocked = HashSet::new();
    let (out, _, _) = picks_for(&ranked, &tasks, &workers, &free, 0, false, &blocked, 1);
    assert_eq!(out.picks.len(), 2, "two workers take two disjoint attempts");
    assert_eq!(out.picks.iter().map(|p| p.worker.as_str()).collect::<Vec<_>>(), ["w-01", "w-02"]);
    assert_eq!(out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>(), [1, 2]);
    assert!(out.skips.iter().any(|(id, reason)| *id == 3 && *reason == SkipReason::OverlapSelected));
    assert_eq!(
        out.skips.iter().find(|(id, _)| *id == 4).map(|(_, reason)| *reason),
        Some(SkipReason::EmptyLease),
        "{:?}",
        out.skips
    );

    // An empty/any-file lease runs alone even with a free slot and another worker.
    let only_tasks = vec![tasks[1].clone(), tasks[3].clone()];
    let only_empty = vec![gate(1, "T-004", 0), gate(2, "T-002", 0)];
    let ranked = rank_waiting(&only_empty, &only_tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    let (out, _, _) = picks_for(&ranked, &only_tasks, &workers, &[0, 1], 0, false, &blocked, 1);
    assert_eq!(out.picks.len(), 1);
    assert_eq!(ranked[out.picks[0].entry_index].entry.id, 1);
    assert!(out.skips.iter().any(|(id, reason)| *id == 2 && *reason == SkipReason::EmptyLease));
}

#[test]
fn select_entries_serializes_exclusive_resources_and_optimistic_overlaps() {
    let mut t1 = task("T-001", TaskState::Gate, &["src/a.rs"], "normal");
    t1.data.exclusive = vec!["resource:db".into()];
    let mut t2 = task("T-002", TaskState::Gate, &["src/b.rs"], "normal");
    t2.data.exclusive = vec!["resource:db".into()];
    let tasks = vec![t1, t2];
    let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0)];
    let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0, 1], 0, false, &HashSet::new(), 1);
    assert_eq!(out.picks.len(), 1, "exclusive resources are hard conflicts: {:?}", out.skips);

    let mut o1 = task("T-001", TaskState::Gate, &["src/**"], "normal");
    o1.data.lease_mode = LeaseMode::Optimistic;
    let mut o2 = task("T-002", TaskState::Gate, &["src/a.rs"], "normal");
    o2.data.lease_mode = LeaseMode::Optimistic;
    let tasks = vec![o1, o2];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Optimistic);
    let paused = no_set();
    let working = no_set();
    let input = SelectionInput {
        ranked: &ranked,
        tasks: &tasks,
        paused_agents: &paused,
        working: &working,
        policy: LeasePolicy::Optimistic,
        workers: &workers,
        free_slots: &[0, 1],
        reserve: 0,
        serial: false,
        retry_blocked: &HashSet::new(),
        pooled: false,
    };
    let out = select_entries(&input, |_| 1);
    assert_eq!(out.picks.len(), 1, "optimistic overlapping writes are never checked in parallel");
}

#[test]
fn select_entries_is_policy_aware_for_paused_owners_live_sessions_and_read_only_work() {
    let mut running = task("T-009", TaskState::Running, &["docs/a.md"], "normal");
    running.owner = Some("builder-01".into());
    let candidate = task("T-001", TaskState::Gate, &["docs/a.md"], "normal");
    let tasks = vec![running.clone(), candidate.clone()];
    let entries = vec![gate(1, "T-001", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    let workers = vec![worker("w-01", 4, 0)];
    let paused: HashSet<String> = ["builder-01".to_owned()].into();
    let none = HashSet::new();
    let mut input = SelectionInput {
        ranked: &ranked,
        tasks: &tasks,
        paused_agents: &paused,
        working: &none,
        policy: LeasePolicy::Legacy,
        workers: &workers,
        free_slots: &[0],
        reserve: 0,
        serial: false,
        retry_blocked: &HashSet::new(),
        pooled: false,
    };
    let out = select_entries(&input, |_| 1);
    assert_eq!(out.picks.len(), 1, "a paused owner's running task holds nothing");
    let live: HashSet<String> = ["T-009".to_owned()].into();
    input.working = &live;
    let out = select_entries(&input, |_| 1);
    assert!(out.picks.is_empty(), "a live session still occupies the lease");
    assert_eq!(out.skips[0].1, SkipReason::LeaseOverlapInFlight);

    let mut research = task("T-010", TaskState::Running, &[], "normal");
    research.kind = "research".into();
    research.owner = Some("builder-02".into());
    let candidate = task("T-001", TaskState::Gate, &["docs/a.md"], "normal");
    let tasks = vec![research, candidate];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    let out = picks_for(&ranked, &tasks, &workers, &[0], 0, false, &HashSet::new(), 1);
    assert_eq!(out.0.picks.len(), 1, "read-only research never blocks");
}

fn optimistic_task(id: &str, state: TaskState, files: &[&str]) -> TaskRow {
    let mut t = task(id, state, files, "normal");
    t.data.lease_mode = LeaseMode::Optimistic;
    t
}

#[test]
fn optimistic_running_writer_does_not_block_gate_entry_but_hard_conflicts_do() {
    // A running optimistic writer overlaps `tests/`; the gate entry must still be admitted.
    let mut writer = optimistic_task("T-009", TaskState::Running, &["tests/test_core_lint.py"]);
    writer.owner = Some("builder-01".into());
    let tasks = vec![
        writer.clone(),
        optimistic_task("T-001", TaskState::Gate, &["tests/**"]),
        optimistic_task("T-002", TaskState::Gate, &["tests/foo.py"]),
        optimistic_task("T-003", TaskState::Gate, &["site/x"]),
    ];
    let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0), gate(3, "T-003", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Optimistic);
    let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0), worker("w-03", 4, 0)];
    let paused = no_set();
    let working = no_set();
    let input = SelectionInput {
        ranked: &ranked,
        tasks: &tasks,
        paused_agents: &paused,
        working: &working,
        policy: LeasePolicy::Optimistic,
        workers: &workers,
        free_slots: &[0, 1, 2],
        reserve: 0,
        serial: false,
        retry_blocked: &HashSet::new(),
        pooled: false,
    };
    let out = select_entries(&input, |_| 1);
    let picked: Vec<i64> = out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect();
    assert_eq!(picked, [1, 3], "T-001 overlaps the writer only in optimistic merge risk; T-002 overlaps T-001");
    assert!(
        !out.skips
            .iter()
            .any(|(_, r)| matches!(r, SkipReason::LeaseOverlapInFlight | SkipReason::LeaseOverlapInFlightMergeRisk)),
        "the running writer never blocks in flight: {:?}",
        out.skips
    );
    assert_eq!(
        out.skips.iter().find(|(id, _)| *id == 2).map(|(_, r)| *r),
        Some(SkipReason::OverlapSelected),
        "the gate entry overlapping another selected gate entry waits for it: {:?}",
        out.skips
    );

    // Hard conflict with a non-gate occupant (exclusive resource) still blocks.
    let mut holder = optimistic_task("T-009", TaskState::Running, &["tests/test_core_lint.py"]);
    holder.owner = Some("builder-01".into());
    holder.data.exclusive = vec!["resource:db".into()];
    let mut candidate = optimistic_task("T-001", TaskState::Gate, &["tests/foo.py"]);
    candidate.data.exclusive = vec!["resource:db".into()];
    let tasks = vec![holder, candidate];
    let entries = vec![gate(1, "T-001", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Optimistic);
    let out = select_entries(
        &SelectionInput {
            ranked: &ranked,
            tasks: &tasks,
            paused_agents: &paused,
            working: &working,
            policy: LeasePolicy::Optimistic,
            workers: &workers,
            free_slots: &[0],
            reserve: 0,
            serial: false,
            retry_blocked: &HashSet::new(),
            pooled: false,
        },
        |_| 1,
    );
    assert!(out.picks.is_empty());
    assert_eq!(out.skips[0].1, SkipReason::LeaseOverlapInFlight, "exclusive is hard in every policy");
}

#[test]
fn active_gate_attempt_merge_risk_still_serializes_and_is_distinguished() {
    let holder = optimistic_task("T-009", TaskState::Gate, &["tests/**"]);
    let candidate = optimistic_task("T-001", TaskState::Gate, &["tests/foo.py"]);
    let tasks = vec![holder, candidate];
    let entries = vec![gate(1, "T-001", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Optimistic);
    let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0)];
    let paused = no_set();
    let working = no_set();
    let input = SelectionInput {
        ranked: &ranked,
        tasks: &tasks,
        paused_agents: &paused,
        working: &working,
        policy: LeasePolicy::Optimistic,
        workers: &workers,
        free_slots: &[0, 1],
        reserve: 0,
        serial: false,
        retry_blocked: &HashSet::new(),
        pooled: false,
    };
    let out = select_entries(&input, |_| 1);
    assert!(out.picks.is_empty(), "two gate attempts never check overlapping optimistic leases in parallel");
    assert_eq!(out.skips[0].1, SkipReason::LeaseOverlapInFlightMergeRisk);

    // Same gate-attempt overlap via an exclusive resource is a hard in-flight skip.
    let mut holder = optimistic_task("T-009", TaskState::Gate, &["docs/a.md"]);
    holder.data.exclusive = vec!["resource:db".into()];
    let mut candidate = optimistic_task("T-001", TaskState::Gate, &["tests/foo.py"]);
    candidate.data.exclusive = vec!["resource:db".into()];
    let tasks = vec![holder, candidate];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Optimistic);
    let out = select_entries(
        &SelectionInput {
            ranked: &ranked,
            tasks: &tasks,
            paused_agents: &paused,
            working: &working,
            policy: LeasePolicy::Optimistic,
            workers: &workers,
            free_slots: &[0, 1],
            reserve: 0,
            serial: false,
            retry_blocked: &HashSet::new(),
            pooled: false,
        },
        |_| 1,
    );
    assert!(out.picks.is_empty());
    assert_eq!(out.skips[0].1, SkipReason::LeaseOverlapInFlight);
}

pub(super) fn ready_attempt(gate_id: i64, task_id: &str, state: AttemptState) -> GateAttemptRow {
    GateAttemptRow {
        id: gate_id * 10,
        gate_id,
        run_id: 1,
        task_id: task_id.into(),
        attempt_no: 0,
        slot: 0,
        worker_id: Some("w-01".into()),
        checkout_dir: format!("gate-attempts/demo/{gate_id}.0.x"),
        gate_branch: format!("gate/{task_id}.{gate_id}.0.x"),
        base_sha: Some("main".into()),
        task_head_sha: Some("head".into()),
        merged_sha: Some("merged".into()),
        tree_sha: Some("tree".into()),
        plan_fp: "fp".into(),
        env_tag: String::new(),
        state,
        checks: Vec::new(),
        task_tests: None,
        sample: None,
        main_test: None,
        audits: 0,
        no_verdicts: 0,
        failures: 0,
        moves: 0,
        external_moves: 0,
        cause: String::new(),
        reason: String::new(),
        timings: andaime_store::AttemptTimings::default(),
        dir_clean: false,
        created_at: 0,
        started_at: None,
        ready_at: None,
        ended_at: None,
    }
}

/// The task `task_id` with a ready attempt, which has ten times the entry's id.
pub(in crate::run::gate) fn ready_entry(gate_id: i64, task: &TaskRow) -> ReadyEntry {
    let mut entry = gate(gate_id, &task.id, 0);
    entry.state = GateState::Checking;
    ReadyEntry { attempt: ready_attempt(gate_id, &task.id, AttemptState::Ready), entry, task: task.clone() }
}
