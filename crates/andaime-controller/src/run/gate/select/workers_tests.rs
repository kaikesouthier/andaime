//! A busy worker gets nothing more, and one with room gets several.

use super::*;
use crate::run::gate::select::rank_waiting;
use crate::run::gate::select::tests::{NOW, gate, picks_for, task, worker};
use andaime_store::GateRow;

#[test]
fn a_busy_worker_gets_no_new_check_and_one_that_just_got_one_waits_until_it_shows() {
    let left = |pressures: [u32; 3], running: &[(&str, i64)]| {
        let mut workers: Vec<WorkerView> = ["w-1", "w-2", "w-3"]
            .into_iter()
            .zip(pressures)
            .map(|(id, pressure)| WorkerView { pressure, ..worker(id, 16, 0) })
            .collect();
        let waits = leave_busy(&mut workers, running);
        (workers.into_iter().map(|w| w.id).collect::<Vec<_>>().join(" "), waits)
    };
    let all = "w-1 w-2 w-3".to_owned();
    assert_eq!(left([150, 0, 90], &[]), (all.clone(), false));
    assert_eq!(left([151, 0, 90], &[]), ("w-2 w-3".into(), true));
    assert_eq!(left([90, 49, 90], &[("w-1", 60_000), ("w-2", 60_000), ("w-3", 95_000)]), ("w-2 w-3".into(), true));
    assert_eq!(left([300, 300, 160], &[("w-1", 600_000)]), (String::new(), true), "one of its own runs");
    assert_eq!(left([300, 300, 160], &[]), (all, false), "others keep them busy");

    let mut both = [40, 60].map(|pressure| WorkerView { pressure, attempts: 1, max_attempts: 3, ..worker("w", 16, 0) });
    let mut views = both.to_vec();
    assert!(!leave_busy(&mut views, &[]));
    both[1].max_attempts = 2;
    assert_eq!(views, both, "one at once where there is something to do");
}

#[test]
fn a_group_takes_half_a_worker_and_goes_where_no_other_is() {
    let at = |id, attempts, busy| WorkerView { attempts, max_attempts: 3, ..worker(id, 16, busy) };
    let mut workers = [at("w-02", 1, 1), at("w-03", 2, 2), at("w-04", 2, 9)];
    let mut hosts = Vec::new();
    while let Some(at) = group_host(&workers, 2, None).map(|w| w.id.clone()) {
        workers.iter_mut().find(|w| w.id == at).unwrap().seat_group();
        hosts.push(at);
    }
    assert_eq!(hosts, ["w-02", "w-03", "w-04"], "one each, and a fourth waits");
    assert!(workers.iter().all(|w| w.full() && !w.takes_group()), "nothing starts beside it and two checks");
    assert_eq!(group_host(&[at("w-02", 0, 0), at("w-03", 2, 2)], 2, Some("w-02")).unwrap().id, "w-03");
    assert_eq!(group_host(&[at("w-02", 3, 1), at("w-03", 1, 15)], 2, None), None);

    // Beside a group alone goes one check of a change. Where two attempts may run, two groups may.
    let seated = |max_attempts, groups| {
        let mut w = WorkerView { max_attempts, ..worker("w-02", 16, 0) };
        (0..groups).for_each(|_| w.seat_group());
        (w.attempts, w.full(), w.takes_group())
    };
    assert_eq!((seated(3, 1), seated(1, 1)), ((2, false, false), (1, true, false)));
    assert_eq!((seated(2, 1), seated(2, 2)), ((1, false, true), (2, true, false)));
}

/// With room for more than one attempt on a worker, the workers fill evenly: each gets one
/// before any gets a second, and none gets more than it may or more than its slots carry.
#[test]
fn a_worker_with_room_checks_more_than_one_attempt() {
    let names = ["T-001", "T-002", "T-003", "T-004", "T-005"];
    let files = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"];
    let tasks: Vec<TaskRow> =
        names.iter().zip(files).map(|(id, file)| task(id, TaskState::Gate, &[file], "normal")).collect();
    let entries: Vec<GateRow> = names.iter().zip(1..).map(|(id, n)| gate(n, id, 0)).collect();
    let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
    let two_each = |capacity: u32, busy: u32| -> Vec<WorkerView> {
        ["w-01", "w-02"].map(|id| WorkerView { max_attempts: 2, ..worker(id, capacity, busy) }).to_vec()
    };
    let slots = [0, 1, 2, 3, 4];
    let (out, _, _) = picks_for(&ranked, &tasks, &two_each(8, 0), &slots, 0, false, &HashSet::new(), 1);
    let on: Vec<&str> = out.picks.iter().map(|p| p.worker.as_str()).collect();
    assert_eq!(on, ["w-01", "w-02", "w-01", "w-02"], "one each, then a second each; the fifth waits");

    let mut workers = two_each(8, 0);
    workers[0].attempts = 1;
    let (out, _, _) = picks_for(&ranked, &tasks, &workers, &slots, 0, false, &HashSet::new(), 1);
    let on: Vec<&str> = out.picks.iter().map(|p| p.worker.as_str()).collect();
    assert_eq!(on, ["w-02", "w-01", "w-02"], "the one that runs already counts");

    // What the first pick takes is gone for the second.
    let (out, _, _) = picks_for(&ranked, &tasks, &two_each(3, 1), &slots, 0, false, &HashSet::new(), 2);
    assert_eq!(out.picks.len(), 2, "two free slots carry one attempt of width 2 each: {:?}", out.picks);
}

fn agent_row(id: &str, state: AgentState, cluster: &str, worker: Option<&str>) -> AgentRow {
    AgentRow {
        id: id.into(),
        run_id: 1,
        cluster: cluster.into(),
        role: "builder".into(),
        state,
        updated_at: 0,
        worker_id: worker.map(str::to_owned),
        task_id: None,
        doing: String::new(),
        turns: 0,
        session: 0,
        paused_reason: String::new(),
        data: serde_json::json!({}),
        origin: andaime_store::AgentOrigin::Configured,
    }
}

#[test]
fn call_width_and_reserve_are_helpers() {
    let mut t = task("T-001", TaskState::Gate, &["src/a.rs"], "normal");
    t.data.done_test = "cargo test".into();
    assert_eq!(call_width_for(Some("pytest -q"), &t), 2);
    assert_eq!(call_width_for(Some("cargo test"), &t), 1);
    assert_eq!(call_width_for(None, &t), 1);
    assert_eq!(call_width_for(Some("  "), &t), 1);
    let ready = task("T-002", TaskState::Ready, &["docs/a"], "normal");
    let sent = task("T-003", TaskState::SentBack, &["docs/b"], "normal");
    let online: HashSet<String> = ["w-1".to_owned()].into();
    let working = HashSet::new();
    let idle = agent_row("builder-01", AgentState::Idle, "build", Some("w-1"));
    let one_agent = [idle.clone()];
    assert_eq!(reserve_for(std::slice::from_ref(&t), &one_agent, &working, &online, LeasePolicy::Legacy), 0);
    assert_eq!(
        reserve_for(&[t.clone(), ready.clone(), sent.clone()], &one_agent, &working, &online, LeasePolicy::Legacy),
        1
    );
    // No idle assignable agent (or not on an online worker) -> nothing reserved.
    let ready_one = std::slice::from_ref(&ready);
    assert_eq!(reserve_for(ready_one, &[], &working, &online, LeasePolicy::Legacy), 0);
    let off = [agent_row("builder-01", AgentState::Idle, "build", Some("w-off"))];
    assert_eq!(reserve_for(ready_one, &off, &working, &online, LeasePolicy::Legacy), 0);
    let busy = [agent_row("builder-01", AgentState::Thinking, "build", Some("w-1"))];
    assert_eq!(reserve_for(ready_one, &busy, &working, &online, LeasePolicy::Legacy), 0);
    // A ready task hard-blocked by a gate holder is not runnable: no reserve (1-slot deadlock).
    let holder = task("T-009", TaskState::Gate, &["docs/a"], "normal");
    assert_eq!(reserve_for(&[holder, ready.clone()], &one_agent, &working, &online, LeasePolicy::Legacy), 0);
    // A task a live session works on is not runnable either.
    let live: HashSet<String> = ["T-002".to_owned()].into();
    assert_eq!(reserve_for(&[ready], &one_agent, &live, &online, LeasePolicy::Legacy), 0);
}
