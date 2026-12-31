//! How many checks a worker gets, and what becomes of them when it is full, broken or gone.

use crate::worker::{WorkerCfg, worker_cfg};
use crate::world::{spawn_scheduler, wait_until, world, world_batch, world_with};
use andaime_controller::run::{Check, RunCtx, RunEvent, RunSettings, repo};
use andaime_store::{AttemptCarry, AttemptState, GateState, TaskState};
use std::sync::Arc;
use std::time::Duration;

/// On a worker with 78 things to run on 16 processors, three of five whole checks ran out of time,
/// and a task was sent back for it, while two other workers had room.
#[tokio::test]
async fn a_worker_with_too_much_to_run_gets_no_check_unless_all_have() {
    let strained = |id: &str| WorkerCfg { strained: true, ..worker_cfg(id, 8, true) };
    let w = world(4, vec![strained("w-01"), worker_cfg("w-02", 8, true)]).await;
    let mut gates = Vec::new();
    for name in ["a", "b"] {
        let file = format!("{name}.txt");
        gates.push(w.add_task(name, &[file.as_str()], &file, "x\n", "").await);
    }
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    for (id, ..) in &gates {
        wait_until("every task merges", || async { w.task_state(id).await == TaskState::Merged }).await;
    }
    for (_, _, gate) in &gates {
        for attempt in w.ctx.store.gate_attempts(*gate).await.unwrap() {
            assert_eq!(attempt.worker_id.as_deref(), Some("w-02"));
        }
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    let w = world(4, vec![strained("w-01")]).await;
    let (id, ..) = w.add_task("a", &["a.txt"], "a.txt", "x\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the only worker takes it", || async { w.task_state(&id).await == TaskState::Merged }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// An update takes w-01 out of service soon: what it checks goes on to its end there, and what
/// comes after that starts on another worker.
#[tokio::test]
async fn a_worker_about_to_be_updated_ends_its_check_and_gets_no_other() {
    let w = world(4, vec![worker_cfg("w-01", 8, true)]).await;
    let (first, _, first_gate) = w.add_task("a", &["a.txt"], "a.txt", "x\n", "sh a.sh").await;
    let hold = w.fake.set_hold("sh a.sh", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the check runs", || async { w.fake.hold_waiting() >= 1 }).await;
    *w.fake.workers.lock().unwrap() =
        vec![WorkerCfg { leaves: true, ..worker_cfg("w-01", 8, true) }, worker_cfg("w-02", 8, true)];
    let (second, _, second_gate) = w.add_task("b", &["b.txt"], "b.txt", "x\n", "").await;
    w.ctx.emit(RunEvent::Gate);
    let on = async |gate: i64| {
        let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
        attempts.into_iter().map(|a| a.worker_id.unwrap()).collect::<Vec<_>>()
    };
    wait_until("the second one is checked too", || async { !on(second_gate).await.is_empty() }).await;
    assert_eq!(on(second_gate).await, ["w-02"]);
    w.fake.clear_hold();
    hold.permits.add_permits(8);
    for id in [&first, &second] {
        wait_until("both merge", || async { w.task_state(id).await == TaskState::Merged }).await;
    }
    // Where the second one landed first, the first is checked once more on the new main.
    let tries = w.ctx.store.gate_attempts(first_gate).await.unwrap();
    let begun = tries.iter().find(|a| a.attempt_no == 0).unwrap();
    assert_eq!(begun.worker_id.as_deref(), Some("w-01"));
    assert!(begun.ready_at.is_some(), "it went on to the end: {tries:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// One worker alone checks as many attempts at once as `gate_per_worker` says, no more, each in its
/// own checkout, and they land together.
#[tokio::test]
async fn one_worker_checks_as_many_attempts_at_once_as_it_may() {
    let checks =
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }];
    let w = world_batch(4, 4, checks, None, vec![worker_cfg("w-01", 8, true)]).await;
    let settings = RunSettings { gate_per_worker: 2, ..(*w.ctx.settings).clone() };
    let ctx = RunCtx { settings: Arc::new(settings), ..w.ctx.clone() };
    let mut tasks = Vec::new();
    for name in ["a", "b", "c"] {
        let file = format!("{name}.txt");
        tasks.push(w.add_task(name, &[file.as_str()], &file, "x\n", "").await);
    }
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx, None, None, None);
    wait_until("two checks run on the one worker", || async { w.fake.hold_waiting() >= 2 }).await;
    let running = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(running.len(), 2, "the third waits for room: {running:?}");
    assert!(running.iter().all(|a| a.worker_id.as_deref() == Some("w-01")));
    assert_ne!(running[0].checkout_dir, running[1].checkout_dir);
    w.fake.clear_hold();
    hold.permits.add_permits(8);
    for (id, commit, _) in &tasks {
        wait_until("every task merges", || async { w.task_state(id).await == TaskState::Merged }).await;
        assert!(w.bare.contains(commit, &w.main()));
    }
    assert!(w.fake.max_in_check() <= 2, "never more than two at once on it: {}", w.fake.max_in_check());
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: a project had four places, changes waited three quarters of an hour for one of them, and two of six
/// workers were half idle. Now one more is checked, and the next when what that costs has shown.
#[tokio::test]
async fn a_worker_with_room_checks_one_more_than_the_settings_say() {
    let checks =
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }];
    let with = |id: &str, pressure| WorkerCfg { pressure, ..worker_cfg(id, 8, true) };
    let w = world_with(2, checks, None, vec![with("w-01", 90), with("w-02", 90)]).await;
    let settings = RunSettings { gate_per_worker: 3, ..(*w.ctx.settings).clone() };
    let ctx = RunCtx { settings: Arc::new(settings), ..w.ctx.clone() };
    let mut tasks = Vec::new();
    for name in ["a", "b", "c", "d"] {
        let file = format!("{name}.txt");
        tasks.push(w.add_task(name, &[file.as_str()], &file, "x\n", "").await);
    }
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx, None, None, None);
    wait_until("two run, as the settings say", || async { w.fake.hold_waiting() >= 2 }).await;
    w.ctx.emit(RunEvent::Gate);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(w.fake.hold_waiting(), 2, "both workers have enough to do");

    w.fake.workers.lock().unwrap()[1].pressure = 30;
    w.ctx.emit(RunEvent::Gate);
    wait_until("one more runs", || async { w.fake.hold_waiting() >= 3 }).await;
    w.ctx.emit(RunEvent::Gate);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let running = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(running.len(), 3, "and not all at once: {running:?}");
    w.fake.clear_hold();
    hold.permits.add_permits(8);
    for (id, ..) in &tasks {
        wait_until("every task merges", || async { w.task_state(id).await == TaskState::Merged }).await;
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Ten long checks shared six workers: each took three times as long, tests in them ran out of their
/// time, and the checks ran again. A check goes where processors are free, one at a time.
#[tokio::test]
async fn a_check_waits_for_free_processors() {
    let checks =
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }];
    let with = |id: &str, pressure| WorkerCfg { pressure, ..worker_cfg(id, 8, true) };
    let w = world_with(8, checks, None, vec![with("w-01", 160), with("w-02", 60)]).await;
    let settings = RunSettings { gate_per_worker: 3, ..(*w.ctx.settings).clone() };
    let ctx = RunCtx { settings: Arc::new(settings), ..w.ctx.clone() };
    let mut tasks = Vec::new();
    for name in ["a", "b", "c"] {
        let file = format!("{name}.txt");
        tasks.push(w.add_task(name, &[file.as_str()], &file, "x\n", "").await);
    }
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx, None, None, None);
    wait_until("a check runs", || async { w.fake.hold_waiting() >= 1 }).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let running = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(running.len(), 1, "what it takes does not show yet: {running:?}");
    // It turned out to need little, and the others are looked at again without an event.
    w.fake.workers.lock().unwrap()[1].pressure = 20;
    wait_until("all run on the free worker", || async { w.fake.hold_waiting() >= 3 }).await;
    let running = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert!(running.iter().all(|a| a.worker_id.as_deref() == Some("w-02")), "{running:?}");
    w.fake.clear_hold();
    hold.permits.add_permits(8);
    for (id, ..) in &tasks {
        wait_until("every task merges", || async { w.task_state(id).await == TaskState::Merged }).await;
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_worker_revoke_or_disconnect_is_worker_gone_not_send_back() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    w.fake.set_error_on_removed(true);
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the check runs on w-01", || async { w.fake.hold_waiting() >= 1 }).await;
    let active = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].worker_id.as_deref(), Some("w-01"));
    // The worker goes away mid-check and its erred result is classified as WorkerGone.
    w.fake.remove_worker("w-01");
    w.fake.clear_hold();
    hold.permits.add_permits(1);
    wait_until("the entry merges on the remaining worker", || async { w.task_state(&task).await == TaskState::Merged })
        .await;
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    let first = attempts.iter().find(|a| a.attempt_no == 0).unwrap();
    assert_eq!((first.state, first.cause.as_str(), first.failures), (AttemptState::Superseded, "worker_gone", 1));
    let second = attempts.iter().find(|a| a.attempt_no == 1).unwrap();
    assert_eq!(second.state, AttemptState::Merged);
    assert_eq!(second.worker_id.as_deref(), Some("w-02"));
    assert_ne!(
        (first.checkout_dir.clone(), first.gate_branch.clone()),
        (second.checkout_dir.clone(), second.gate_branch.clone())
    );
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!((task_row.state, task_row.data.send_backs), (TaskState::Merged, 0), "never sent back");
    assert!(
        w.fake
            .abandoned
            .lock()
            .unwrap()
            .iter()
            .any(|(worker, prefix)| worker == "w-01" && prefix.starts_with(&format!("gate.{task}.{gate}.0.")))
    );
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_worker_headroom_caps_and_backpressures_admission() {
    // Capacity 2, project done-test differs (call width 2) and ready work reserves one slot:
    // needed = 3 > 2, so the gate admits nothing and never sends the task back.
    let w = world_with(
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 2, true)],
    )
    .await;
    let (task, commit, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "cargo test").await;
    let ready = w.add_ready_task("ready", &["r.txt"]).await;
    w.add_idle_agent("builder-01", "build", "w-01").await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    // Wait for the scheduler to actually run a selection pass and record the headroom skip
    // instead of sleeping: the assertion cannot pass vacuously under load.
    wait_until("the headroom skip is recorded", || async {
        metrics.snapshot(&andaime_controller::run::gate::SlotTable::default()).skips.headroom >= 1
    })
    .await;
    assert!(
        w.ctx.store.active_gate_attempts(w.run_id).await.unwrap().is_empty(),
        "reserve + call width do not fit the worker"
    );
    let t = w.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!((t.state, t.data.send_backs), (TaskState::Gate, 0), "waiting does not send a task back");
    w.ctx.store.set_task_state(&ready, TaskState::Merged, None).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("the entry runs once the ready work is gone", || async {
        w.task_state(&task).await == TaskState::Merged
    })
    .await;
    assert!(w.bare.contains(&commit, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // Capacity 1 with width 1 and ready work: nothing admits until the ready task finishes.
    let w = world_with(
        1,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 1, true)],
    )
    .await;
    let (task, commit, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "pytest -q").await;
    let ready = w.add_ready_task("ready", &["r.txt"]).await;
    w.add_idle_agent("builder-01", "build", "w-01").await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the serial headroom skip is recorded", || async {
        metrics.snapshot(&andaime_controller::run::gate::SlotTable::default()).skips.headroom >= 1
    })
    .await;
    assert!(w.ctx.store.active_gate_attempts(w.run_id).await.unwrap().is_empty());
    assert_eq!(w.task_state(&task).await, TaskState::Gate);
    w.ctx.store.set_task_state(&ready, TaskState::Merged, None).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("the entry runs once the ready work is gone", || async {
        w.task_state(&task).await == TaskState::Merged
    })
    .await;
    assert!(w.bare.contains(&commit, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_ready_task_blocked_by_gate_lease_does_not_deadlock_a_one_slot_worker() {
    let w = world_with(1, Vec::new(), None, vec![worker_cfg("w-01", 1, true)]).await;
    let (task, commit, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    // The ready task overlaps the gate entry's lease, so dispatch cannot run it until the entry
    // merges; reserving a slot for it would deadlock a one-slot worker forever.
    let ready = w.add_ready_task("blocked", &["a.txt"]).await;
    w.add_idle_agent("builder-01", "build", "w-01").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the gate entry merges", || async { w.task_state(&task).await == TaskState::Merged }).await;
    assert_eq!(w.task_state(&ready).await, TaskState::Ready, "the overlapping ready task waits for the lease");
    assert!(w.bare.contains(&commit, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_worker_rejection_or_enospc_is_infra_not_send_back() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let env_tag = w.env_tag("w-01");
    // Four earlier non-task failures were carried by the previous attempt: this one reaches
    // HOLD_AFTER, so the entry is held with the reason and no send-back is charged.
    let old = w
        .ctx
        .store
        .claim_gate_attempt(
            gate,
            0,
            0,
            "w-01",
            "gate-attempts/demo/old",
            "gate/T-001.old",
            &fp,
            &env_tag,
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(w.ctx.store.attempt_supersede(old.id, "infra", "old", 0, 0, 4).await.unwrap().is_some());
    let before = w.main();
    w.fake.set_disk_error(true);
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the entry is held after HOLD_AFTER infrastructure failures", || async {
        w.ctx.store.gate_row(gate).await.unwrap().unwrap().state == GateState::SentBack
    })
    .await;
    let entry = w.ctx.store.gate_row(gate).await.unwrap().unwrap();
    assert!(entry.reason.contains("No space left"), "the reason names the fault: {}", entry.reason);
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!((task_row.state, task_row.data.send_backs), (TaskState::Paused, 0), "infra is never charged");
    assert_eq!(w.main(), before, "the merge never landed");
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    let last = attempts.iter().find(|a| a.attempt_no == 1).expect("the retried attempt");
    assert_eq!((last.state, last.cause.as_str(), last.failures), (AttemptState::Superseded, "infra", 5));
    assert!(last.reason.contains("No space left"), "{}", last.reason);
    // The event and the count come after the entry's end is written.
    wait_until("the hold is told", || async {
        w.ctx.store.recent_events(50).await.unwrap().iter().any(|e| e.title.contains("held by the gate"))
    })
    .await;
    let held = || metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    wait_until("the hold is counted", || async { held().failures_by_class.get("worker_infra").copied() == Some(1) })
        .await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// An environment fault in a check is not the task's: it counts toward the entry's bound,
/// nothing is charged to the task's send-backs, and after `HOLD_AFTER` in a row the entry is
/// held for the overseer.
#[tokio::test]
async fn parallel_environment_fault_is_bounded_and_held_without_charging_the_task() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let env_tag = w.env_tag("w-01");
    let old = w
        .ctx
        .store
        .claim_gate_attempt(
            gate,
            0,
            0,
            "w-01",
            "gate-attempts/demo/old",
            "gate/T-001.old",
            &fp,
            &env_tag,
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(w.ctx.store.attempt_supersede(old.id, "env_command_not_found", "old", 0, 0, 4).await.unwrap().is_some());
    w.fake.failing.lock().unwrap().insert("cargo build".into());
    *w.fake.failure.lock().unwrap() = "sh: 1: cargo: not found".into();
    let before = w.main();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the entry is held after HOLD_AFTER environment faults", || async {
        w.ctx.store.gate_row(gate).await.unwrap().unwrap().state == GateState::SentBack
    })
    .await;
    let entry = w.ctx.store.gate_row(gate).await.unwrap().unwrap();
    assert!(entry.reason.contains("could not check T-001 5 times in a row"), "{}", entry.reason);
    assert!(entry.reason.contains("not found"), "{}", entry.reason);
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!(
        (task_row.state, task_row.data.send_backs),
        (TaskState::Paused, 0),
        "environment faults never charge the task"
    );
    assert_eq!(w.main(), before, "the merge never landed");
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    assert_eq!(attempts.len(), 2, "one seeded and one retried attempt: the retries are bounded");
    let last = attempts.iter().find(|a| a.attempt_no == 1).expect("the retried attempt");
    assert_eq!((last.cause.as_str(), last.failures), ("env_command_not_found", 5));
    wait_until("the hold is told", || async {
        w.ctx.store.recent_events(50).await.unwrap().iter().any(|e| e.title.contains("held by the gate"))
    })
    .await;
    let events = w.ctx.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title == "gate.environment_fault"), "{events:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A worker that keeps saying it is gone while still listed does not spin the scheduler: each
/// failure counts toward the entry's bound and at `HOLD_AFTER` the entry is held without
/// charging the task.
#[tokio::test]
async fn parallel_worker_gone_is_bounded_and_held_without_charging_the_task() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let env_tag = w.env_tag("w-01");
    let old = w
        .ctx
        .store
        .claim_gate_attempt(
            gate,
            0,
            0,
            "w-01",
            "gate-attempts/demo/old",
            "gate/T-001.old",
            &fp,
            &env_tag,
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(w.ctx.store.attempt_supersede(old.id, "worker_gone", "old", 0, 0, 4).await.unwrap().is_some());
    w.fake.set_gone_calls(1);
    let before = w.main();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the entry is held after HOLD_AFTER worker-gone faults", || async {
        w.ctx.store.gate_row(gate).await.unwrap().unwrap().state == GateState::SentBack
    })
    .await;
    let entry = w.ctx.store.gate_row(gate).await.unwrap().unwrap();
    assert!(entry.reason.contains("could not check T-001 5 times in a row"), "{}", entry.reason);
    assert!(entry.reason.contains("cannot host the gate"), "{}", entry.reason);
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!(
        (task_row.state, task_row.data.send_backs),
        (TaskState::Paused, 0),
        "worker_gone never charges the task"
    );
    assert_eq!(w.main(), before, "the merge never landed");
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    assert_eq!(attempts.len(), 2, "one seeded and one retried attempt: the retries are bounded");
    let last = attempts.iter().find(|a| a.attempt_no == 1).expect("the retried attempt");
    assert_eq!((last.cause.as_str(), last.failures), ("worker_gone", 5));
    assert!(
        w.fake
            .abandoned
            .lock()
            .unwrap()
            .iter()
            .any(|(worker, prefix)| worker == "w-01" && prefix.starts_with(&format!("gate.{task}.{gate}.1."))),
        "the gone attempt's open execs were abandoned"
    );
    wait_until("the hold is told", || async {
        w.ctx.store.recent_events(50).await.unwrap().iter().any(|e| e.title.contains("held by the gate"))
    })
    .await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
