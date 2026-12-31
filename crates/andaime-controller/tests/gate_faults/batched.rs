//! Batched non-task faults: member attempts keep their bounded failure streak, back off, and hold
//! at `HOLD_AFTER` instead of looping for ever.

use crate::worker::ShellRule;
use crate::world::{World, world_batch};
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::{Gate, GateExec, GateScheduler, HOLD_AFTER};
use andaime_controller::run::repo;
use andaime_core::ToolOutput;
use andaime_store::{
    AttemptCarry, AttemptState, AttemptTimings, BatchState, FailureClass, GateAttemptRow, GateCheck, GateState,
    NewTask, TaskData, TaskState, now_ms,
};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::task::JoinHandle;

struct Member {
    task: String,
    gate: i64,
    attempt: i64,
}

/// A finished task in the gate with `file` as its lease and a task branch off main.
async fn gate_task(w: &World, key: &str, file: &str) -> (String, i64) {
    let main = w.main();
    let new = NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: key.into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { files: vec![file.into()], done_test: "cargo test".into(), ..TaskData::default() },
    };
    let id = w.ctx.store.add_tasks(w.ctx.run_id, vec![new]).await.unwrap().unwrap().remove(0);
    let branch = format!("task/{id}");
    w.bare.commit_file(&branch, &main, file, &format!("the work of {id}\n"));
    let data = TaskData { branch, files: vec![file.into()], done_test: "cargo test".into(), ..TaskData::default() };
    assert!(w.ctx.store.claim_task(&id, "builder-02", data).await.unwrap());
    let gate = w.ctx.store.gate_enter(w.ctx.run_id, &id).await.unwrap();
    (id, gate)
}

/// A ready attempt of `task` on `main` as it is now, with its verified merge candidate.
async fn ready_attempt(w: &World, task: &str, gate: i64, slot: u32) -> GateAttemptRow {
    let task_row = w.task(task).await;
    let task_head = w.bare.rev(&format!("refs/heads/task/{task}"));
    let base = w.main();
    let branch = format!("gate/{task}.{gate}.0.manual");
    let (merged_base, merged) = w.bare.merge_into(&format!("task/{task}"), MAIN, &branch);
    assert_eq!(merged_base, base);
    let tree = w.bare.rev(&format!("{merged}^{{tree}}"));
    let dir = format!("gate-attempts/demo/{gate}.0.manual");
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let attempt = w
        .ctx
        .store
        .claim_gate_attempt(gate, 0, slot, "w-01", &dir, &branch, &fp, "", AttemptCarry::default())
        .await
        .unwrap()
        .expect("claimed");
    assert!(w.ctx.store.attempt_record_candidate(attempt.id, &base, &task_head, &merged, &tree).await.unwrap());
    let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
    assert!(
        w.ctx.store.attempt_ready(attempt.id, &checks, None, None, None, &AttemptTimings::default()).await.unwrap()
    );
    w.ctx.store.gate_attempt(attempt.id).await.unwrap().unwrap()
}

/// T-001 and a second task are ready on an older main than the one now there: the landing lane
/// merges them together. Returns the members and main as it is now.
async fn two_ready_members(w: &World) -> (Vec<Member>, String) {
    let mut data = w.task("T-001").await.data;
    data.files = vec!["a.txt".into()];
    data.actual_files = data.files.clone();
    w.ctx.store.set_task_data("T-001", &data).await.unwrap();
    let (second, gate_two) = gate_task(w, "extra", "c.txt").await;
    let members = [("T-001".to_owned(), w.gate_id), (second, gate_two)];
    let mut out = Vec::new();
    for (slot, (task, gate)) in members.into_iter().enumerate() {
        let attempt = ready_attempt(w, &task, gate, u32::try_from(slot).unwrap()).await;
        out.push(Member { task, gate, attempt: attempt.id });
    }
    let base = w.main();
    let new_main = w.bare.commit_on(MAIN, &base, "someone else's merge");
    (out, new_main)
}

fn spawn(w: &World) -> JoinHandle<()> {
    let gate = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    let scheduler =
        GateScheduler::new(gate).with_cleanup_every(Duration::from_secs(3600)).with_gc_every(Duration::from_secs(3600));
    tokio::spawn(scheduler.run())
}

async fn wait_until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if check().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// Waits for try `round` (1-based) of the batch to fail and apply its bounded accounting, then
/// lets the scheduler's retry backoff pass without waiting 30 real seconds.
async fn await_try(w: &World, members: &[Member], round: u32) {
    let try_no = usize::try_from(round).unwrap();
    wait_until(&format!("batch try {round}"), || async {
        let batches = w.ctx.store.gate_batches_for_run(w.ctx.run_id).await.unwrap();
        if batches.len() != try_no || batches.iter().any(|b| b.state != BatchState::Superseded) {
            return false;
        }
        for m in members {
            let attempt = w.ctx.store.gate_attempt(m.attempt).await.unwrap().unwrap();
            if round < HOLD_AFTER {
                if attempt.state != AttemptState::Ready || attempt.failures != round {
                    return false;
                }
            } else if w.task(&m.task).await.state != TaskState::Paused {
                return false;
            }
        }
        true
    })
    .await;
    if round < HOLD_AFTER {
        // Let the rest of the scheduler pass park in its backoff before touching the clock. No
        // second batch may have begun yet: every bounded branch backs off before trying again.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let batches = w.ctx.store.gate_batches_for_run(w.ctx.run_id).await.unwrap();
        assert_eq!(batches.len(), try_no, "no retry during the backoff");
        for m in members {
            let attempt = w.ctx.store.gate_attempt(m.attempt).await.unwrap().unwrap();
            assert_eq!((attempt.state, attempt.failures), (AttemptState::Ready, round), "{}", m.task);
        }
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::time::resume();
    }
}

async fn tries(w: &World, members: &[Member]) {
    for round in 1..=HOLD_AFTER {
        await_try(w, members, round).await;
    }
}

async fn stop(w: &World, handle: JoinHandle<()>) {
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

async fn assert_held(w: &World, members: &[Member], cause: &str, why: &str) {
    let batches = w.ctx.store.gate_batches_for_run(w.ctx.run_id).await.unwrap();
    assert_eq!(batches.len(), usize::try_from(HOLD_AFTER).unwrap(), "one batch per try: {batches:?}");
    assert!(batches.iter().all(|b| b.state == BatchState::Superseded), "{batches:?}");
    for m in members {
        let task = w.task(&m.task).await;
        assert_eq!((task.state, task.data.send_backs), (TaskState::Paused, 0), "{}", m.task);
        let entry = w.ctx.store.gate_row(m.gate).await.unwrap().unwrap();
        assert_eq!(entry.state, GateState::SentBack, "{}", m.task);
        assert!(
            entry.reason.contains(&format!("could not check {} {HOLD_AFTER} times in a row", m.task)),
            "{}",
            entry.reason
        );
        assert!(entry.reason.contains(why), "{}: {}", m.task, entry.reason);
        let attempts = w.ctx.store.gate_attempts(m.gate).await.unwrap();
        assert_eq!(attempts.len(), 1, "{}: the ready attempt keeps the streak", m.task);
        let attempt = &attempts[0];
        assert_eq!(attempt.id, m.attempt);
        assert_eq!(
            (attempt.state, attempt.cause.as_str(), attempt.failures),
            (AttemptState::Superseded, cause, HOLD_AFTER),
            "{}",
            m.task
        );
        let failure = task.data.last_failure.clone().expect("the hold records its cause");
        assert_eq!(
            (failure.class, failure.cause.as_str(), failure.attempt_id),
            (FailureClass::from_gate_cause(cause), cause, Some(m.attempt)),
            "{}",
            m.task
        );
        assert_eq!(task.data.held_for, vec![failure], "{}", m.task);
        assert!(task.data.recovery_escalated, "{}", m.task);
    }
    wait_until("both holds are recorded", || async {
        let recent = w.ctx.store.recent_events(200).await.unwrap();
        recent.iter().filter(|e| e.title.contains("held by the gate")).count() == members.len()
    })
    .await;
}

#[tokio::test]
async fn a_batch_worker_that_keeps_going_away_is_bounded_and_held() {
    let w = world_batch(2, "cargo build").await;
    let (members, _) = two_ready_members(&w).await;
    w.fake.gone_calls.store(1000, Ordering::SeqCst);
    let handle = spawn(&w);
    tries(&w, &members).await;
    assert_held(&w, &members, "worker_gone", "cannot host the gate").await;
    stop(&w, handle).await;
}

#[tokio::test]
async fn a_batch_that_cannot_be_merged_is_bounded_and_held() {
    let w = world_batch(2, "cargo build").await;
    let (members, _) = two_ready_members(&w).await;
    w.fake.merge_fails.lock().unwrap().push(format!("task/{}", members[0].task));
    let handle = spawn(&w);
    tries(&w, &members).await;
    assert_held(&w, &members, "infra", "unrelated histories").await;
    stop(&w, handle).await;
}

#[tokio::test]
async fn a_batch_check_that_fails_on_the_worker_is_bounded_and_held() {
    let w = world_batch(2, "cargo build").await;
    let (members, new_main) = two_ready_members(&w).await;
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    w.fake.extra_workers.lock().unwrap().extend(["w-02", "w-03", "w-04", "w-05"].map(str::to_owned));
    w.fake.shell.lock().unwrap().insert("cargo build".into(), ("error: the worker broke it\n[exit code: 1]".into(), 1));
    // Main's tree passed this check elsewhere before: failing here is the worker's fault.
    let base_tree = w.bare.rev(&format!("{new_main}^{{tree}}"));
    let now = now_ms();
    w.ctx
        .store
        .gate_baseline_put(
            "seed-baseline-pass",
            "demo",
            w.ctx.run_id,
            "check:build",
            &base_tree,
            "cargo build",
            600,
            &andaime_store::EnvIdentity::default(),
            true,
            "",
            now,
            now + 600_000,
        )
        .await
        .unwrap();
    let handle = spawn(&w);
    tries(&w, &members).await;
    assert_held(&w, &members, "worker_fault", "worker is at fault").await;
    stop(&w, handle).await;
}

#[tokio::test]
async fn a_batch_check_that_lost_its_checkout_is_bounded_and_held() {
    let w = world_batch(2, "cargo build").await;
    let (members, _) = two_ready_members(&w).await;
    w.fake.extra_workers.lock().unwrap().extend(["w-02", "w-03", "w-04", "w-05"].map(str::to_owned));
    w.fake.shell_rules.lock().unwrap().push(ShellRule {
        cwd_prefix: Some("gate-batches/".into()),
        cwd_suffix: None,
        command_contains: "cargo build".into(),
        out: ToolOutput::error("Error: the working directory gate-batches/demo/x does not exist."),
    });
    let handle = spawn(&w);
    tries(&w, &members).await;
    assert_held(&w, &members, "worker_lost_checkout", "working directory").await;
    stop(&w, handle).await;
}

#[tokio::test]
async fn a_batch_failing_everybodys_tests_is_bounded_and_held() {
    let w = world_batch(2, "CHECK_ONLY=1 cargo build").await;
    let main = w.main();
    w.bare.commit_file(MAIN, &main, "test_one.py", "def test_one():\n    pass\n");
    let (members, _) = two_ready_members(&w).await;
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    let failed = |test: &str| {
        ToolOutput::ok(format!("FAIL: {test} (exit 1)\n[exit code: 1]")).with_metadata(json!({"exit_code": 1}))
    };
    w.fake.shell_rules.lock().unwrap().extend([
        ShellRule {
            cwd_prefix: Some("gate-batches/".into()),
            cwd_suffix: None,
            command_contains: "cargo build".into(),
            out: failed("test_one.py"),
        },
        ShellRule {
            cwd_prefix: Some("gate-baselines/".into()),
            cwd_suffix: Some(".again".into()),
            command_contains: "cargo build".into(),
            out: failed("test_two.py"),
        },
    ]);
    let handle = spawn(&w);
    tries(&w, &members).await;
    assert_held(&w, &members, "everybodys_tests", "other tests each time").await;
    stop(&w, handle).await;
}
