//! A panic or a restart in the middle: the work goes on where it was.

use crate::worker::worker_cfg;
use crate::world::{fresh_ctx, spawn_scheduler, wait_until, world};
use andaime_controller::run::gate::{GateExec, run_gate_with};
use andaime_controller::run::{Check, RunCtx, RunEvent, repo};
use andaime_core::ToolOutput;
use andaime_store::{
    AttemptCarry, AttemptState, EnrollOutcome, Enrollment, GateCheck, GateProgress, GateState, MainTest, NewExec,
    NewToken, TaskState, TestCounts,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

// ---- wave 2 audit fixes ---------------------------------------------------------------------------

#[tokio::test]
async fn parallel_panicked_attempt_task_is_superseded_not_wedged() {
    let w = world(2, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    w.fake.panic_next_check();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the panicked attempt is superseded", || async {
        w.ctx
            .store
            .gate_attempts(gate)
            .await
            .unwrap()
            .iter()
            .any(|a| a.attempt_no == 0 && a.state == AttemptState::Superseded)
    })
    .await;
    let attempt = w.ctx.store.gate_attempts(gate).await.unwrap().into_iter().find(|a| a.attempt_no == 0).unwrap();
    assert_eq!((attempt.cause.as_str(), attempt.failures), ("infra", 1));
    assert!(w.ctx.store.active_gate_attempts(w.run_id).await.unwrap().is_empty(), "the handle was retired");
    assert_eq!(w.task_state(&task).await, TaskState::Gate);
    assert_eq!(w.ctx.store.task(&task).await.unwrap().unwrap().data.send_backs, 0);
    // The gate keeps working: another entry runs while the first is in backoff.
    let (b, cb, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.ctx.emit(RunEvent::Gate);
    wait_until("the next entry merges", || async { w.task_state(&b).await == TaskState::Merged }).await;
    assert!(w.bare.contains(&cb, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A failed check is run on main as well, to know whom to blame. A restart in the middle of that
/// goes on with it, and keeps what the attempt had found out.
#[tokio::test]
async fn a_restart_during_the_check_of_main_goes_on_with_it() {
    let w = world(2, vec![worker_cfg("w-01", 4, true)]).await;
    w.fake.own_checkouts.store(true, Ordering::SeqCst);
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    w.fake.fail_task_from_attempt(&a, 0, "cargo build");
    let _hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the check runs on main", || async { w.fake.hold_waiting() >= 1 }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    w.fake.clear_hold();
    let second = tokio::spawn(run_gate_with(fresh_ctx(&w), Arc::clone(&w.fake) as Arc<dyn GateExec>));
    wait_until("the task came back", || async { w.task_state(&a).await == TaskState::SentBack }).await;
    second.abort();
    let attempts = w.ctx.store.gate_attempts(ga).await.unwrap();
    assert_eq!(attempts.len(), 1, "no attempt was thrown away: {attempts:?}");
    assert_eq!((attempts[0].state, attempts[0].cause.as_str()), (AttemptState::SentBack, "check"));
}

#[tokio::test]
async fn parallel_restart_recovers_legacy_progress_and_post_cas_commit_books_only() {
    // Part 1: a legacy checking entry with GateProgress round 2 starts at attempt 3 with its
    // counters carried and the progress key removed.
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    w.ctx.store.gate_update(gate, GateState::Checking, &[], "", None).await.unwrap();
    w.ctx
        .store
        .set_gate_progress(
            gate,
            &GateProgress { round: 2, failures: 1, moves: 2, audits: 1, ..GateProgress::default() },
        )
        .await
        .unwrap();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the legacy-progress entry merges", || async { w.task_state(&task).await == TaskState::Merged }).await;
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    let recovered = attempts.iter().find(|a| a.attempt_no == 3).expect("attempt number past the legacy round");
    assert_eq!(
        (recovered.state, recovered.failures, recovered.moves, recovered.external_moves, recovered.audits),
        (AttemptState::Merged, 1, 2, 2, 2),
        "counters carried from the legacy progress; the audit counter advances for the new audit"
    );
    assert!(recovered.checkout_dir.starts_with(&format!("gate-attempts/demo/{gate}.3.")), "{}", recovered.checkout_dir);
    assert!(w.fake.ran().iter().all(|c| c.id.starts_with(&format!("gate.{task}.{gate}.3."))), "new attempt's exec ids");
    assert_eq!(w.ctx.store.gate_progress(gate).await.unwrap(), None, "the legacy progress key is dropped");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // Part 2: a legacy post-CAS row (commit_sha already on main, branch deleted) finalizes books
    // only: a synthetic merged attempt, no execs, no re-merge.
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let branch = format!("gate/{task}.{gate}.1.old");
    let (_, merge_commit) = w.bare.merge(&format!("task/{task}"), &branch);
    w.bare.git(&["update-ref", "refs/heads/main", &merge_commit]);
    w.bare.git(&["branch", "-D", &format!("task/{task}")]);
    let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
    w.ctx.store.gate_update(gate, GateState::Checking, &checks, "", Some(&merge_commit)).await.unwrap();
    let sample = TestCounts { passed: 5, failed: 0 };
    let verdict = MainTest {
        commit: merge_commit.clone(),
        passed: true,
        tests: Some(sample),
        detail: String::new(),
        at: 1,
        env: String::new(),
    };
    w.ctx
        .store
        .set_gate_progress(
            gate,
            &GateProgress {
                round: 1,
                branch: Some(branch.clone()),
                sample: Some(sample),
                main: Some(verdict),
                ..GateProgress::default()
            },
        )
        .await
        .unwrap();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the legacy merge books are written", || async { w.task_state(&task).await == TaskState::Merged }).await;
    assert!(w.fake.ran().is_empty(), "books-only recovery runs no exec: {:?}", w.fake.ran());
    assert_eq!(w.main(), merge_commit, "main did not move");
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        (attempts[0].attempt_no, attempts[0].state, attempts[0].merged_sha.as_deref(), attempts[0].dir_clean),
        (2, AttemptState::Merged, Some(merge_commit.as_str()), true)
    );
    assert!(attempts[0].reason.contains("recovered legacy landing"), "{}", attempts[0].reason);
    assert_eq!(w.ctx.store.gate_row(gate).await.unwrap().unwrap().state, GateState::Merged);
    assert_eq!(w.ctx.store.main_test(w.run_id).await.unwrap().unwrap().commit, merge_commit);
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 1);
    assert_eq!(w.ctx.store.gate_progress(gate).await.unwrap(), None);
    wait_until("the old legacy gate branch is deleted", || async { !w.has_branch(&branch) }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_legacy_recovery_error_does_not_fall_through_to_fill_slots() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let branch = format!("gate/{task}.{gate}.1.old");
    let (_, merge_commit) = w.bare.merge(&format!("task/{task}"), &branch);
    w.bare.git(&["update-ref", "refs/heads/main", &merge_commit]);
    w.bare.git(&["branch", "-D", &format!("task/{task}")]);
    w.ctx.store.gate_update(gate, GateState::Checking, &[], "", Some(&merge_commit)).await.unwrap();
    // The task is not in the gate, so the legacy books-only recovery refuses. The old
    // fall-through went on to fill_slots, saw the deleted task branch and sent the task back
    // ("was never pushed") although its commit is already on main.
    w.ctx.store.set_task_state(&task, TaskState::Paused, None).await.unwrap();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        w.task_state(&task).await,
        TaskState::Paused,
        "a legacy recovery error must not fall through to fill_slots in the same tick"
    );
    assert_eq!(w.ctx.store.gate_row(gate).await.unwrap().unwrap().state, GateState::Checking);
    // Once the task is back in the gate, the retry finalizes the books on main without a re-merge.
    w.ctx.store.set_task_state(&task, TaskState::Gate, None).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("the legacy merge books", || async { w.task_state(&task).await == TaskState::Merged }).await;
    assert!(w.fake.ran().is_empty(), "books-only recovery runs no exec: {:?}", w.fake.ran());
    assert_eq!(w.main(), merge_commit);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_recovered_landing_finalizes_on_main_before_plan_and_branch_checks() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, task_commit, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let branch = format!("gate/{task}.{gate}.0.old");
    let dir = format!("gate-attempts/demo/{gate}.0.old");
    let (base, commit) = w.bare.merge(&format!("task/{task}"), &branch);
    w.bare.git(&["update-ref", "refs/heads/main", &commit]);
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let env_tag = w.env_tag("w-01");
    let attempt = w
        .ctx
        .store
        .claim_gate_attempt(gate, 0, 0, "w-01", &dir, &branch, &fp, &env_tag, AttemptCarry::default())
        .await
        .unwrap()
        .unwrap();
    let tree = w.bare.rev(&format!("{commit}^{{tree}}"));
    assert!(w.ctx.store.attempt_record_candidate(attempt.id, &base, &task_commit, &commit, &tree).await.unwrap());
    assert!(
        w.ctx
            .store
            .attempt_ready(attempt.id, &[], None, None, None, &andaime_store::AttemptTimings::default())
            .await
            .unwrap()
    );
    assert!(w.ctx.store.attempt_landing(attempt.id).await.unwrap());
    // The crash left the attempt landing with main already moved; the task and gate branches are
    // gone and the check plan changed since the claim.
    w.bare.git(&["branch", "-D", &format!("task/{task}")]);
    w.bare.git(&["branch", "-D", &branch]);
    let mut settings = (*w.ctx.settings).clone();
    settings.checks =
        vec![Check { name: "different".into(), command: "cargo test".into(), timeout_secs: 10, ..Check::default() }];
    let shutdown = CancellationToken::new();
    let ctx = RunCtx { settings: Arc::new(settings), shutdown: shutdown.clone(), ..w.ctx.clone() };
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx, None, None, None);
    wait_until("the recovered landing finalizes", || async { w.task_state(&task).await == TaskState::Merged }).await;
    assert!(w.fake.ran().is_empty(), "books only: no merge, check or re-verification ran: {:?}", w.fake.ran());
    assert_eq!(w.main(), commit, "main was not moved again");
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    assert_eq!(attempts[0].state, AttemptState::Merged);
    assert_eq!(w.ctx.store.gate_row(gate).await.unwrap().unwrap().state, GateState::Merged);
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_exec_id_collision_or_payload_change_is_rejected() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let s = &w.ctx.store;
    s.create_token(NewToken { id: "t1", secret: "s", label: "", max_uses: 4, ttl: Duration::from_secs(600) })
        .await
        .unwrap();
    let mut workers = Vec::new();
    for name in ["a", "b"] {
        let req = Enrollment { token_id: "t1".into(), secret: "s".into(), name: name.into(), capabilities: json!({}) };
        let outcome = s.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap();
        let EnrollOutcome::Enrolled { worker_id, .. } = outcome else { panic!("enrolled") };
        workers.push(worker_id);
    }
    let (w1, w2) = (workers[0].clone(), workers[1].clone());
    let call = |worker: &str, input: Value, cwd: Option<&str>| NewExec {
        id: Some("gate.T-001.1.0.check0".into()),
        worker_id: worker.to_owned(),
        tool: "shell".into(),
        input,
        cwd: cwd.map(str::to_owned),
        timeout_secs: 60,
        requested_by: "gate".into(),
    };
    let build = json!({"command": "cargo build"});
    let dir = Some("gate-attempts/demo/1.0.a");
    let (row, created) = s.create_exec(call(&w1, build.clone(), dir)).await.unwrap();
    assert!(created);
    s.finish_exec(&row.id, &ToolOutput::ok("done"), 1).await.unwrap();
    let (same, created) = s.create_exec(call(&w1, build.clone(), dir)).await.unwrap();
    assert!(!created);
    assert_eq!(same.output, Some(ToolOutput::ok("done")), "the same call still finds its result");
    assert!(
        matches!(s.create_exec(call(&w2, build.clone(), dir)).await, Err(andaime_store::StoreError::Refused(_))),
        "the same id sent to another worker cannot return the old row"
    );
    assert!(
        matches!(
            s.create_exec(call(&w1, json!({"command": "cargo test"}), dir)).await,
            Err(andaime_store::StoreError::Refused(_))
        ),
        "the same id with another payload cannot return the old row"
    );
    assert!(
        matches!(
            s.create_exec(call(&w1, build, Some("gate-attempts/demo/1.0.b"))).await,
            Err(andaime_store::StoreError::Refused(_))
        ),
        "the same id with another cwd cannot return the old row"
    );
}
