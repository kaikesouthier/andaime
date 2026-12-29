//! The first in the line keeps its turn, but does not hold up what has nothing to do with it.

use super::tests::{NOW, gate, no_set, picks_for, task, worker};
use super::*;

#[test]
fn skipped_any_lease_does_not_head_of_line_block_later_entries() {
    // The any-file entry conflicts hard with the running serial holder and is skipped in
    // flight; it must not become a universal head-of-line blocker for disjoint later work.
    let mut holder = task("T-009", TaskState::Running, &["docs/a.md"], "normal");
    holder.owner = Some("builder-01".into());
    let tasks = vec![
        holder,
        task("T-001", TaskState::Gate, &[], "normal"),
        task("T-002", TaskState::Gate, &["site/x"], "normal"),
    ];
    let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0)];
    let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0, 1], 0, false, &HashSet::new(), 1);
    assert_eq!(out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>(), [2]);
    assert_eq!(out.skips.iter().find(|(id, _)| *id == 1).map(|(_, r)| *r), Some(SkipReason::LeaseOverlapInFlight));
    assert!(!out.skips.iter().any(|(id, r)| *id == 2 || *r == SkipReason::HeadOfLine), "{:?}", out.skips);
}

#[test]
fn head_of_line_does_not_chain_through_head_of_line_skips() {
    // Capacity 2 with reserve 1: the head needs 3 (width 2) and waits for headroom; a
    // lower disjoint width-1 entry needs 2 and fits. B overlaps the head and is HeadOfLine;
    // C overlaps B by wildcard prefix but not the head, and must still be considered (the
    // HoL-skipped B never becomes a blocker itself).
    let mut head = task("T-001", TaskState::Gate, &["src/a/x.rs"], "normal");
    head.data.done_test = "cargo test".into();
    let b = task("T-002", TaskState::Gate, &["src/"], "normal");
    let c = task("T-003", TaskState::Gate, &["src/b/"], "normal");
    let d = task("T-004", TaskState::Gate, &["src/a/"], "normal");
    let tasks = vec![head, b, c, d];
    let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0), gate(3, "T-003", 0), gate(4, "T-004", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    let workers = vec![worker("w-01", 2, 0)];
    let paused = no_set();
    let working = no_set();
    let input = SelectionInput {
        ranked: &ranked,
        tasks: &tasks,
        paused_agents: &paused,
        working: &working,
        policy: LeasePolicy::Legacy,
        workers: &workers,
        free_slots: &[0, 1],
        reserve: 1,
        serial: false,
        retry_blocked: &HashSet::new(),
        pooled: false,
    };
    let width = |task: &TaskRow| if task.id == "T-001" { 2 } else { 1 };
    let out = select_entries(&input, width);
    assert_eq!(out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>(), [3]);
    let reason = |id: i64| out.skips.iter().find(|(gate_id, _)| *gate_id == id).map(|(_, r)| *r);
    assert_eq!(reason(1), Some(SkipReason::WorkerHeadroom));
    assert_eq!(reason(2), Some(SkipReason::HeadOfLine), "B waits behind the head");
    assert_eq!(reason(4), Some(SkipReason::HeadOfLine), "D overlaps the head directly");
    assert!(!out.skips.iter().any(|(id, _)| *id == 3), "C is picked, not chained behind B");
}

#[test]
fn head_that_fits_no_worker_does_not_block_disjoint_lower_entry() {
    let mut head = task("T-001", TaskState::Gate, &["src/a.rs"], "normal");
    head.data.done_test = "cargo test".into();
    let lower = task("T-002", TaskState::Gate, &["docs/b.md"], "normal");
    let overlapping = task("T-003", TaskState::Gate, &["src/"], "normal");
    let tasks = vec![head, lower, overlapping];
    let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0), gate(3, "T-003", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    let workers = vec![worker("w-01", 2, 0)];
    let paused = no_set();
    let working = no_set();
    let input = SelectionInput {
        ranked: &ranked,
        tasks: &tasks,
        paused_agents: &paused,
        working: &working,
        policy: LeasePolicy::Legacy,
        workers: &workers,
        free_slots: &[0, 1],
        reserve: 1,
        serial: false,
        retry_blocked: &HashSet::new(),
        pooled: false,
    };
    let width = |task: &TaskRow| if task.id == "T-001" { 2 } else { 1 };
    let out = select_entries(&input, width);
    assert_eq!(out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>(), [2]);
    let reason = |id: i64| out.skips.iter().find(|(gate_id, _)| *gate_id == id).map(|(_, r)| *r);
    assert_eq!(reason(1), Some(SkipReason::WorkerHeadroom), "head does not fit reserve + width 2");
    assert_eq!(reason(3), Some(SkipReason::HeadOfLine), "overlapping lower entry keeps its turn behind the head");

    // An unsatisfiable width on every eligible worker still admits lower work, even when it
    // overlaps the head's lease (the head can never run on this pool, so it cannot hold the
    // queue), and records a deterministic skip for the head (no hold, no silent queue freeze).
    let workers = vec![worker("w-01", 1, 0), worker("w-02", 1, 0)];
    let input = SelectionInput {
        ranked: &ranked,
        tasks: &tasks,
        paused_agents: &paused,
        working: &working,
        policy: LeasePolicy::Legacy,
        workers: &workers,
        free_slots: &[0, 1],
        reserve: 0,
        serial: false,
        retry_blocked: &HashSet::new(),
        pooled: false,
    };
    let out = select_entries(&input, width);
    assert_eq!(out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>(), [2, 3]);
    assert_eq!(out.skips.iter().find(|(id, _)| *id == 1).map(|(_, r)| *r), Some(SkipReason::WorkerCapacity));
}

#[test]
fn universal_head_lease_that_cannot_fit_does_not_freeze_the_queue() {
    // A head with an empty (any-file) lease that cannot fit the one-slot worker would overlap
    // every later entry; it must not become the head waiter.
    let mut head = task("T-001", TaskState::Gate, &[], "normal");
    head.data.done_test = "cargo test".into();
    let lower = task("T-002", TaskState::Gate, &["site/x"], "normal");
    let tasks = vec![head, lower];
    let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    let workers = vec![worker("w-01", 1, 0)];
    let paused = no_set();
    let working = no_set();
    let input = SelectionInput {
        ranked: &ranked,
        tasks: &tasks,
        paused_agents: &paused,
        working: &working,
        policy: LeasePolicy::Legacy,
        workers: &workers,
        free_slots: &[0],
        reserve: 0,
        serial: false,
        retry_blocked: &HashSet::new(),
        pooled: false,
    };
    let width = |task: &TaskRow| if task.id == "T-001" { 2 } else { 1 };
    let out = select_entries(&input, width);
    assert_eq!(out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>(), [2]);
    assert_eq!(out.skips.iter().find(|(id, _)| *id == 1).map(|(_, r)| *r), Some(SkipReason::WorkerCapacity));
}

#[test]
fn select_entries_head_of_line_worker_admission_and_least_loaded_choice() {
    let tasks = vec![
        task("T-001", TaskState::Gate, &["src/a.rs"], "normal"),
        task("T-002", TaskState::Gate, &["src/b.rs"], "normal"),
        task("T-003", TaskState::Gate, &["src/b.rs"], "normal"),
    ];
    let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0), gate(3, "T-003", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    // One worker, two slots: T-001 takes the worker; T-002 cannot get another worker; T-003
    // overlaps the earlier unselected T-002, so head-of-line blocks it.
    let workers = vec![worker("w-01", 4, 0)];
    let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0, 1], 0, false, &HashSet::new(), 1);
    assert_eq!(out.picks.len(), 1);
    assert_eq!(ranked[out.picks[0].entry_index].entry.id, 1);
    assert!(out.skips.iter().any(|(id, r)| *id == 2 && *r == SkipReason::NoWorker), "{:?}", out.skips);
    assert!(out.skips.iter().any(|(id, r)| *id == 3 && *r == SkipReason::HeadOfLine), "{:?}", out.skips);

    // The head's reserve + width do not fit this worker; lower entries share the same reserve
    // and width here, so none of them fits either (no spin, deterministic skip reasons).
    let workers = vec![worker("w-01", 1, 0)];
    let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0], 1, false, &HashSet::new(), 1);
    assert!(out.picks.is_empty());
    assert!(out.skips.iter().any(|(id, r)| *id == 1 && *r == SkipReason::WorkerHeadroom), "{:?}", out.skips);
    let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0], 0, false, &HashSet::new(), 2);
    assert!(out.picks.is_empty());
    assert!(out.skips.iter().any(|(id, r)| *id == 1 && *r == SkipReason::WorkerCapacity), "{:?}", out.skips);

    // One attempt per worker (`gate_per_worker` is 1 here), and the least-loaded worker wins ties by id.
    let workers = vec![worker("w-02", 4, 2), worker("w-01", 4, 2), worker("w-03", 4, 1)];
    let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0], 0, false, &HashSet::new(), 1);
    assert_eq!(out.picks[0].worker, "w-03");
    let mut busy = workers;
    busy[0].attempts = 1;
    busy[1].attempts = 1;
    busy[2].attempts = 1;
    let (out, _, _) = picks_for(&ranked, &tasks, &busy, &[0], 0, false, &HashSet::new(), 1);
    assert!(out.picks.is_empty());
    assert_eq!(out.skips[0].1, SkipReason::WorkersFull);
}

#[test]
fn select_entries_serial_and_backoff_keep_the_head_only() {
    let tasks = vec![
        task("T-001", TaskState::Gate, &["src/a.rs"], "normal"),
        task("T-002", TaskState::Gate, &["docs/b.md"], "normal"),
    ];
    let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0)];
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0)];
    let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0, 1], 0, true, &HashSet::new(), 1);
    assert_eq!(out.picks.len(), 1, "serial mode tries only the head");
    assert_eq!(out.picks[0].entry_index, 0);
    let retry: HashSet<i64> = [1].into();
    let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0, 1], 0, true, &retry, 1);
    assert!(out.picks.is_empty(), "a backed-off head is not skipped in serial mode");
    assert_eq!(out.skips[0], (1, SkipReason::RetryBackoff));
    let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0, 1], 0, false, &retry, 1);
    assert_eq!(out.picks.len(), 1);
    assert_eq!(ranked[out.picks[0].entry_index].entry.id, 2, "parallel fills other slots past a backed-off entry");
    let (out, _, _) = picks_for(&ranked, &tasks, &[], &[0], 0, true, &HashSet::new(), 1);
    assert!(out.picks.is_empty());
    assert_eq!(out.skips[0].1, SkipReason::NoWorker);

    // Serial admission honors reserve and call width like the parallel branch (P1-2).
    let one = vec![worker("w-01", 1, 0)];
    let (out, _, _) = picks_for(&ranked, &tasks, &one, &[0], 1, true, &HashSet::new(), 1);
    assert!(out.picks.is_empty(), "reserve + width 2 does not fit one slot: {:?}", out.skips);
    assert_eq!(out.skips[0], (1, SkipReason::WorkerHeadroom));
    let (out, _, _) = picks_for(&ranked, &tasks, &one, &[0], 0, true, &HashSet::new(), 2);
    assert!(out.picks.is_empty(), "call width 2 does not fit one slot: {:?}", out.skips);
    assert_eq!(out.skips[0], (1, SkipReason::WorkerCapacity));
    let two = vec![worker("w-01", 2, 0)];
    let (out, _, _) = picks_for(&ranked, &tasks, &two, &[0], 1, true, &HashSet::new(), 1);
    assert_eq!(out.picks.len(), 1, "serial head fits once reserve + width <= capacity");
    assert_eq!(out.picks[0].worker, "w-01");
    let mut busy = two;
    busy[0].attempts = 1;
    let (out, _, _) = picks_for(&ranked, &tasks, &busy, &[0], 0, true, &HashSet::new(), 1);
    assert!(out.picks.is_empty());
    assert_eq!(out.skips[0].1, SkipReason::WorkersFull);
}

#[test]
fn an_entry_passed_over_for_long_keeps_its_turn() {
    // T-009 is being checked. T-001 overlaps it and waits; T-002 overlaps T-001 only.
    let tasks = [
        task("T-009", TaskState::Gate, &["tests/unit/test_a.py"], "normal"),
        task("T-001", TaskState::Gate, &["tests/**/*.py"], "normal"),
        task("T-002", TaskState::Gate, &["tests/web/test_b.py"], "normal"),
        task("T-003", TaskState::Gate, &["docs/a.md"], "normal"),
    ];
    let workers = [worker("w-01", 4, 0), worker("w-02", 4, 0)];
    let picked = |entered_at: i64, tasks: &[TaskRow]| {
        let entries = [gate(1, "T-001", entered_at), gate(2, "T-002", NOW), gate(3, "T-003", NOW)];
        let ranked = rank_waiting(&entries, tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        let (out, _, _) = picks_for(&ranked, tasks, &workers, &[0, 1], 0, false, &HashSet::new(), 1);
        out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>()
    };
    assert_eq!(picked(NOW, &tasks), [2, 3], "a fresh entry lets others go meanwhile");
    assert_eq!(picked(NOW - PASSED_OVER_MS, &tasks), [3], "then nothing that overlaps it starts before it");
    // However broad: with an any-file lease the gate empties, and then it runs.
    let mut any = tasks.clone();
    any[1].data.files.clear();
    assert_eq!(picked(NOW, &any), [2, 3]);
    assert_eq!(picked(NOW - PASSED_OVER_MS, &any), Vec::<i64>::new());
    let mut urgent = tasks.clone();
    urgent[1].data.mends = 1;
    assert_eq!(picked(NOW, &urgent), [3], "what is urgent does not let others go first");
    // An agent's running task may hold its files for hours: the queue does not wait for that.
    let mut held = tasks;
    held[0].state = TaskState::Running;
    assert_eq!(picked(NOW - PASSED_OVER_MS, &held), [2, 3]);
}
