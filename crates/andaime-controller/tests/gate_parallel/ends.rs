//! An attempt ends once, whatever its task does meanwhile.

use crate::worker::worker_cfg;
use crate::world::{spawn_scheduler, wait_until, world, world_with};
use andaime_controller::run::dispatch::assign;
use andaime_controller::run::gate::{ExecCall, GateExec};
use andaime_controller::run::{Check, repo};
use andaime_store::{AgentRow, AgentState, AttemptCarry, AttemptEnd, AttemptState, GateState, TaskData, TaskState};
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn parallel_duplicate_retry_is_at_most_once() {
    let w = world_with(
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (task, commit, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "pytest -q").await;
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let (env1, env2) = (w.env_tag("w-01"), w.env_tag("w-02"));
    let (r1, r2) = tokio::join!(
        w.ctx.store.claim_gate_attempt(
            gate,
            0,
            0,
            "w-01",
            "gate-attempts/demo/dup1",
            "gate/T-001.dup1",
            &fp,
            &env1,
            AttemptCarry::default(),
        ),
        w.ctx.store.claim_gate_attempt(
            gate,
            0,
            0,
            "w-02",
            "gate-attempts/demo/dup2",
            "gate/T-001.dup2",
            &fp,
            &env2,
            AttemptCarry::default(),
        )
    );
    let winners: Vec<_> = [r1.unwrap(), r2.unwrap()].into_iter().flatten().collect();
    assert_eq!(winners.len(), 1, "two concurrent claims yield one active attempt");
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the task merges", || async { w.task_state(&task).await == TaskState::Merged }).await;
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    assert_eq!(attempts.len(), 1, "one attempt row: {attempts:?}");
    assert_eq!(attempts[0].state, AttemptState::Merged);
    let branch = format!("task/{task}");
    let merges: Vec<ExecCall> = w
        .fake
        .ran()
        .into_iter()
        .filter(|c| {
            c.tool == "repo" && c.input["action"] == "merge" && c.input["branch"].as_str() == Some(branch.as_str())
        })
        .collect();
    assert_eq!(merges.len(), 1, "one merge: {merges:?}");
    assert!(w.bare.contains(&commit, &w.main()));
    wait_until("the merged event", || async {
        let events = w.ctx.store.recent_events(50).await.unwrap();
        events.iter().any(|e| e.kind == "gate" && e.subject == task && e.title.contains(" merged"))
    })
    .await;
    let events = w.ctx.store.recent_events(50).await.unwrap();
    let merged_events =
        events.iter().filter(|e| e.kind == "gate" && e.subject == task && e.title.contains(" merged")).count();
    assert_eq!(merged_events, 1, "one merged event: {events:?}");
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 1, "one test sample");
    // A retry with the same worker and exec id returns the journaled result without running again.
    let before = w.fake.ran().len();
    let again = w.fake.exec(merges[0].clone(), &CancellationToken::new()).await.unwrap();
    assert!(again.content.contains("merged"), "{}", again.content);
    assert_eq!(w.fake.ran().len(), before, "at most once: the repeated id was answered from the journal");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_task_transition_during_check_is_rejected_at_terminal_write() {
    let w = world(2, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    // The strict unmerged write refuses when the task moved, writing nothing.
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let env_tag = w.env_tag("w-01");
    let pre = w
        .ctx
        .store
        .claim_gate_attempt(
            gate,
            0,
            0,
            "w-01",
            "gate-attempts/demo/pre",
            "gate/T-001.pre",
            &fp,
            &env_tag,
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    w.ctx.store.set_task_state(&task, TaskState::Paused, None).await.unwrap();
    assert!(
        !w.ctx
            .store
            .gate_attempt_unmerged(
                pre.id,
                gate,
                &task,
                AttemptEnd::SentBack,
                None,
                "check",
                "failed",
                &TaskData::default()
            )
            .await
            .unwrap()
    );
    assert_eq!(w.ctx.store.gate_attempt(pre.id).await.unwrap().unwrap().state, AttemptState::Running);
    assert_eq!(w.ctx.store.gate_row(gate).await.unwrap().unwrap().state, GateState::Checking);
    assert_eq!(w.task_state(&task).await, TaskState::Paused, "the task is not overwritten");
    assert!(w.ctx.store.attempt_supersede(pre.id, "test_cleanup", "cleanup", 0, 0, 0).await.unwrap().is_some());
    w.ctx.store.set_task_state(&task, TaskState::Gate, None).await.unwrap();

    // The merged path through the scheduler supersedes (never moves main) when the task moves
    // while the check runs.
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the check is running", || async { w.fake.hold_waiting() >= 1 }).await;
    let main_before = w.main();
    w.ctx.store.set_task_state(&task, TaskState::Paused, None).await.unwrap();
    w.fake.clear_hold();
    hold.permits.add_permits(1);
    wait_until("the attempt is superseded instead of merged", || async {
        w.ctx
            .store
            .gate_attempts(gate)
            .await
            .unwrap()
            .iter()
            .any(|a| a.attempt_no == 1 && a.state == AttemptState::Superseded)
    })
    .await;
    let attempt = w.ctx.store.gate_attempts(gate).await.unwrap().into_iter().find(|a| a.attempt_no == 1).unwrap();
    assert_eq!(attempt.cause, "invalid_state");
    assert_eq!(w.main(), main_before, "main never moved");
    assert_eq!(w.task_state(&task).await, TaskState::Paused, "the moved task is not overwritten to merged");
    assert_eq!(w.ctx.store.task(&task).await.unwrap().unwrap().data.send_backs, 0);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_lease_released_only_after_terminal_task_write() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, commit, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let other = w.add_ready_task("b", &["a.txt"]).await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the check is running", || async { w.fake.hold_waiting() >= 1 }).await;
    let tasks = w.ctx.store.tasks(w.run_id).await.unwrap();
    let agent = AgentRow {
        id: "builder-01".into(),
        run_id: w.run_id,
        cluster: "build".into(),
        role: "builder".into(),
        state: AgentState::Idle,
        updated_at: 0,
        worker_id: Some("w-01".into()),
        task_id: None,
        doing: String::new(),
        turns: 0,
        session: 0,
        paused_reason: String::new(),
        data: Value::Null,
        origin: andaime_store::AgentOrigin::Configured,
    };
    let online: HashSet<String> = ["w-01".to_owned()].into();
    assert_eq!(w.task_state(&task).await, TaskState::Gate, "the task is in the gate while it checks");
    let picks = assign(
        &tasks,
        std::slice::from_ref(&agent),
        &online,
        &HashSet::new(),
        &HashSet::new(),
        andaime_store::LeasePolicy::Legacy,
    );
    assert!(
        !picks.iter().any(|p| p.task == other),
        "an overlapping ready task is not dispatched while the gate entry holds its lease: {picks:?}"
    );
    w.fake.clear_hold();
    hold.permits.add_permits(1);
    wait_until("the task merges", || async { w.task_state(&task).await == TaskState::Merged }).await;
    let tasks = w.ctx.store.tasks(w.run_id).await.unwrap();
    let picks = assign(&tasks, &[agent], &online, &HashSet::new(), &HashSet::new(), andaime_store::LeasePolicy::Legacy);
    assert!(picks.iter().any(|p| p.task == other), "the lease is released after the terminal task write: {picks:?}");
    assert!(w.bare.contains(&commit, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_kill_switch_lets_active_attempts_finish_and_drains_new_claims() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both attempts run concurrently", || async { w.fake.hold_waiting() >= 2 }).await;
    let active = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(active.len(), 2);
    let branches: Vec<String> = active.iter().map(|x| x.gate_branch.clone()).collect();
    for branch in &branches {
        assert!(w.has_branch(branch), "{branch} exists before the switch");
    }
    let (c, _, gc) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    let (d, _, gd) = w.add_task("d", &["d.txt"], "d.txt", "d\n", "").await;
    w.ctx.store.set_gate_parallel_off(w.run_id, true).await.unwrap();
    for branch in &branches {
        assert!(w.has_branch(branch), "{branch} is not deleted by the kill switch");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let active = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(active.len(), 2, "no new claim is made while the two active attempts hold the cap");
    assert!(active.iter().all(|x| x.gate_id != gc && x.gate_id != gd));
    // Releasing the checks lets the two active attempts finish without cancellation. A delay
    // makes an overlapping check of the next entries visible in `max_in_check`.
    w.fake.set_delay(120);
    hold.permits.add_permits(2);
    wait_until("both active attempts merged", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let attempts_a = w.ctx.store.gate_attempts(ga).await.unwrap();
    let attempts_b = w.ctx.store.gate_attempts(gb).await.unwrap();
    for attempts in [&attempts_a, &attempts_b] {
        assert!(
            attempts.iter().all(|x| x.state == AttemptState::Merged
                || (x.state == AttemptState::Superseded && x.cause == "main_moved_sibling")),
            "the active attempts were not cancelled by the switch: {attempts:?}"
        );
        assert!(attempts.iter().any(|x| x.state == AttemptState::Merged), "{attempts:?}");
    }
    assert!(w.bare.contains(&ca, &w.main()) && w.bare.contains(&cb, &w.main()));
    // New entries now run one at a time under the switch.
    w.fake.reset_max_in_check();
    wait_until("c and d merge serially", || async {
        w.task_state(&c).await == TaskState::Merged && w.task_state(&d).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.fake.max_in_check(), 1, "the switch serialized the new claims");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
