//! What is ready lands together unless it conflicts.

use super::*;
use crate::run::gate::select::tests::{NOW, gate, no_set, picks_for, ready_attempt, ready_entry, task, worker};
use crate::run::gate::select::workers::WorkerView;
use crate::run::gate::select::{SelectionInput, choose_next, rank_waiting, select_entries};
use andaime_store::{LeaseMode, TaskState};
use std::collections::HashSet;

/// The gate ids of the batch picked from `tasks`, which are ready in this order, as 1, 2, ...
fn batch_of(tasks: &[&TaskRow], max: usize, policy: LeasePolicy) -> Vec<i64> {
    let ready: Vec<ReadyEntry> = (1..).zip(tasks).map(|(id, task)| ready_entry(id, task)).collect();
    select_batch(&ready, max, policy).into_iter().map(|i| ready[i].entry.id).collect()
}

#[test]
fn a_batch_takes_whatever_is_ready_and_has_no_hard_conflict() {
    let t1 = task("T-001", TaskState::Gate, &["src/a.rs"], "normal");
    let t2 = task("T-002", TaskState::Gate, &["docs/b.md"], "normal");
    let same = task("T-003", TaskState::Gate, &["src/a.rs"], "normal");
    let any = task("T-004", TaskState::Gate, &[], "normal");
    let legacy = LeasePolicy::Legacy;
    assert_eq!(batch_of(&[], 8, legacy), Vec::<i64>::new());
    assert_eq!(batch_of(&[&t1], 8, legacy), [1], "one is a batch too");
    assert_eq!(batch_of(&[&t2, &t1], 8, legacy), [1, 2], "in the order they are given");
    assert_eq!(batch_of(&[&t1, &t2], 1, legacy), [1], "it stops at max");
    // The legacy policy knows no optimistic writes: what overlaps goes one after the other.
    assert_eq!(batch_of(&[&t1, &same, &t2], 8, legacy), [1, 3]);
    assert_eq!(batch_of(&[&any, &t1], 8, legacy), [1], "a task without declared files may change any");
    assert_eq!(batch_of(&[&t1, &any], 8, legacy), [1]);

    let optimistic = |t: &TaskRow| {
        let mut t = t.clone();
        t.data.lease_mode = LeaseMode::Optimistic;
        t
    };
    let [t1, t2, same, any] = [&t1, &t2, &same, &any].map(optimistic);
    let all = [&t1, &t2, &same, &any];
    assert_eq!(batch_of(&all, 8, LeasePolicy::Optimistic), [1, 2, 3, 4], "git and the checks decide");
    let mut db = [t1.clone(), t2.clone()];
    for t in &mut db {
        t.data.exclusive = vec!["resource:db".into()];
    }
    assert_eq!(batch_of(&[&db[0], &db[1], &same], 8, LeasePolicy::Optimistic), [1, 3], "one user of it at a time");
}

/// What passes stays passed when main moves, so two attempts that overlap lose nothing.
#[test]
fn overlap_keeps_attempts_apart_only_where_the_second_would_lose_its_checks() {
    let on = |id: &str, files: &[&str]| {
        let mut t = task(id, TaskState::Gate, files, "normal");
        t.data.lease_mode = LeaseMode::Optimistic;
        t
    };
    // T-009 is being checked; T-001 overlaps it, and T-002 overlaps T-001.
    let mut tasks = [on("T-009", &["src/a.rs"]), on("T-001", &["src/**"]), on("T-002", &["src/b.rs"])];
    let picked = |tasks: &[TaskRow], pooled: bool| {
        let entries = [gate(1, "T-001", NOW), gate(2, "T-002", NOW)];
        let policy = LeasePolicy::Optimistic;
        let ranked = rank_waiting(&entries, tasks, &HashSet::new(), NOW, false, policy);
        let input = SelectionInput {
            ranked: &ranked,
            tasks,
            paused_agents: &no_set(),
            working: &no_set(),
            policy,
            workers: &[worker("w-01", 4, 0), worker("w-02", 4, 0)],
            free_slots: &[0, 1],
            reserve: 0,
            serial: false,
            retry_blocked: &HashSet::new(),
            pooled,
        };
        let picks = select_entries(&input, |_| 1).picks;
        picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>()
    };
    assert_eq!(picked(&tasks, false), [2]);
    assert_eq!(picked(&tasks, true), [1, 2]);
    for t in &mut tasks[..2] {
        t.data.exclusive = vec!["resource:db".into()];
    }
    assert_eq!(picked(&tasks, true), [2], "a hard conflict still does");
}

#[test]
fn ready_attempts_land_by_losses_then_priority_then_how_long_they_are_ready() {
    let normal = task("T-001", TaskState::Gate, &["src/a.rs"], "normal");
    let path = task("T-002", TaskState::Gate, &["src/b.rs"], "path");
    let ready = |gate_id: i64, moves: u32, external: u32, at: i64| {
        let mut a = ready_attempt(gate_id, "T-001", AttemptState::Ready);
        (a.moves, a.external_moves, a.ready_at) = (moves, external, Some(at));
        a
    };
    let mut order = [
        (ready(1, 0, 0, 10), &path),
        (ready(2, 1, 0, 40), &normal),
        (ready(3, 3, 3, 5), &normal),
        (ready(4, 3, 1, 50), &normal),
        (ready(5, 0, 0, 3), &normal),
        (ready(6, 0, 0, 3), &normal),
    ];
    order.sort_by_key(|(a, t)| landing_order(a, t));
    // Only losses to this run's own landings count: an external move says nothing about whose
    // turn it is.
    assert_eq!(order.map(|(a, _)| a.gate_id), [4, 2, 1, 5, 6, 3]);
}

/// Seen live: the repair of what broke for five outcomes stood behind 47 others for three hours.
#[test]
fn what_is_urgent_goes_before_all_others() {
    let mut tasks = [
        task("T-001", TaskState::Gate, &["a.py"], "control"),
        task("T-002", TaskState::Gate, &["b.py"], "normal"),
        task("T-003", TaskState::Gate, &["c.py"], "path"),
        task("T-009", TaskState::Gate, &["b.py"], "path"),
    ];
    (tasks[1].data.mends, tasks[2].data.mends) = (4, 1);
    let entries = [gate(1, "T-001", 0), gate(2, "T-002", NOW), gate(3, "T-003", NOW)];
    let promoted = HashSet::from([1]);
    let ranked = rank_waiting(&entries, &tasks, &promoted, NOW, true, LeasePolicy::Optimistic);
    assert_eq!(ranked.iter().map(|r| r.entry.id).collect::<Vec<_>>(), [2, 3, 1], "the more wait for it, the sooner");
    assert_eq!(choose_next(entries.to_vec(), &tasks, LeasePolicy::Optimistic).unwrap().id, 2);

    // It takes the place that is kept free for an agent, and no other does.
    let picked = |tasks: &[TaskRow], workers: &[WorkerView]| {
        let (out, _, _) = picks_for(&ranked, tasks, workers, &[0, 1, 2], 1, false, &HashSet::new(), 1);
        out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>()
    };
    let one = |id| worker(id, 1, 0);
    assert_eq!(picked(&tasks[..3], &[one("w-01"), one("w-02"), one("w-03")]), [2, 3]);

    let ready = |gate_id: i64, moves: u32| GateAttemptRow { moves, ..ready_entry(gate_id, &tasks[0]).attempt };
    let mut order = [(ready(1, 5), &tasks[0]), (ready(2, 0), &tasks[1]), (ready(3, 0), &tasks[2])];
    order.sort_by_key(|(a, t)| landing_order(a, t));
    assert_eq!(order.map(|(a, _)| a.gate_id), [2, 3, 1]);
}

#[test]
fn carry_for_next_keeps_only_consecutive_streaks() {
    let mut row = ready_attempt(1, "T-001", AttemptState::Superseded);
    row.cause = "infra".into();
    row.failures = 4;
    row.no_verdicts = 1;
    row.moves = 3;
    row.audits = 2;
    let carry = carry_for_next(Some(&row));
    assert_eq!((carry.failures, carry.no_verdicts, carry.moves, carry.audits), (4, 1, 3, 2));

    // A non-infra terminal attempt breaks the infra failure streak; move/audit totals stay.
    row.cause = "main_moved_sibling".into();
    let carry = carry_for_next(Some(&row));
    assert_eq!((carry.failures, carry.no_verdicts, carry.moves, carry.audits), (0, 1, 3, 2));

    // Every bounded non-task fault carries its streak; task faults, state changes and
    // baseline_red_main (which waits on main and is never held) reset it.
    for cause in [
        "infra",
        "env_command_not_found",
        "env_missing_module",
        "env_toolchain",
        "env_changed",
        "worker_fault",
        "worker_lost_checkout",
        "worker_gone",
        "audit_unavailable",
        "everybodys_tests",
    ] {
        row.state = AttemptState::Superseded;
        row.cause = cause.into();
        row.failures = 4;
        assert_eq!(carry_for_next(Some(&row)).failures, 4, "{cause}");
    }
    for cause in ["baseline_red_main", "check", "plan_changed", "task_branch_changed", "conflict"] {
        row.state = AttemptState::Superseded;
        row.cause = cause.into();
        row.failures = 4;
        assert_eq!(carry_for_next(Some(&row)).failures, 0, "{cause}");
    }
    row.state = AttemptState::Merged;
    row.cause = "infra".into();
    assert_eq!(carry_for_next(Some(&row)).failures, 0, "a healthy attempt resets the streak");
    row.state = AttemptState::Superseded;
    row.cause = "infra".into();
    row.failures = 4;

    // An audit verdict breaks the no-verdict streak.
    row.cause = "infra".into();
    row.checks = vec![andaime_store::GateCheck { name: "audit".into(), state: "pass".into(), ..Default::default() }];
    let carry = carry_for_next(Some(&row));
    assert_eq!((carry.failures, carry.no_verdicts), (4, 0));
    // A hold caused by audits ending without a verdict is not a verdict.
    row.state = AttemptState::Held;
    row.cause = "audit_no_verdict".into();
    row.no_verdicts = 2;
    row.checks = vec![andaime_store::GateCheck { name: "audit".into(), state: "fail".into(), ..Default::default() }];
    let carry = carry_for_next(Some(&row));
    assert_eq!((carry.failures, carry.no_verdicts), (0, 2));
    assert_eq!(carry_for_next(None), AttemptCarry::default());
}
