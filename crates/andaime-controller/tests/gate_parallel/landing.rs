//! Main moves: by one landing at a time, by the owner, and past work that waits.

use crate::worker::worker_cfg;
use crate::world::{spawn_scheduler, wait_until, world, world_with};
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::settle::Settle;
use andaime_controller::run::gate::{
    Gate, GateCommitter, GateControl, GateExec, GateMetrics, LandOutcome, land_if_main_at, set_paused_locked,
};
use andaime_controller::run::{Check, RunEvent, repo};
use andaime_store::{AttemptCarry, AttemptState, GateState, MainTest, TaskState};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn parallel_pause_and_landing_are_serialized() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task_id, task_commit, gate_id) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (base, commit) = w.bare.merge(&format!("task/{task_id}"), &format!("gate/T-001.{gate_id}.0.manual"));
    let dir = format!("gate-attempts/demo/{gate_id}.0.manual");
    let branch = format!("gate/T-001.{gate_id}.0.manual");
    let task = w.ctx.store.task(&task_id).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task);
    let env_tag = w.env_tag("w-01");
    let attempt = w
        .ctx
        .store
        .claim_gate_attempt(gate_id, 0, 0, "w-01", &dir, &branch, &fp, &env_tag, AttemptCarry::default())
        .await
        .unwrap()
        .expect("claimed");
    let tree = w.bare.rev(&format!("{commit}^{{tree}}"));
    assert!(w.ctx.store.attempt_record_candidate(attempt.id, &base, &task_commit, &commit, &tree).await.unwrap());
    assert!(
        w.ctx
            .store
            .attempt_ready(attempt.id, &[], None, None, None, &andaime_store::AttemptTimings::default())
            .await
            .unwrap()
    );
    let attempt = w.ctx.store.gate_attempt(attempt.id).await.unwrap().unwrap();
    let entry = w.ctx.store.gate_row(gate_id).await.unwrap().unwrap();
    let control = Arc::new(GateControl::new());
    let metrics = Arc::new(GateMetrics::new());
    let committer =
        Arc::new(GateCommitter::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>, control.clone(), metrics));

    // Pause recorded first: land returns Paused and main stays at base.
    w.ctx.store.set_run_paused(w.run_id, true).await.unwrap();
    let out = committer.land(&attempt, &entry, &task).await.unwrap();
    assert!(matches!(out, LandOutcome::Paused), "{out:?}");
    assert_eq!(w.main(), base);
    assert_eq!(w.ctx.store.gate_attempt(attempt.id).await.unwrap().unwrap().state, AttemptState::Ready);

    // The panel's pause write waits for the landing lock.
    let guard = control.lock().await;
    let store = w.ctx.store.clone();
    let control2 = Arc::clone(&control);
    let unpause = tokio::spawn(async move {
        set_paused_locked(&store, Some(&control2), store.current_run("demo").await.unwrap().id, false).await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!unpause.is_finished(), "the pause write waits on the landing lock");
    assert!(w.ctx.store.run_by_id(w.run_id).await.unwrap().unwrap().paused);
    drop(guard);
    unpause.await.unwrap();
    assert!(!w.ctx.store.run_by_id(w.run_id).await.unwrap().unwrap().paused);

    // A landing waits on the same lock, then wins and moves main.
    let guard = control.lock().await;
    let committer2 = Arc::clone(&committer);
    let (attempt2, entry2, task2) = (attempt.clone(), entry.clone(), task.clone());
    let landing = tokio::spawn(async move { committer2.land(&attempt2, &entry2, &task2).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!landing.is_finished(), "the landing waits on the landing lock");
    assert_eq!(w.main(), base);
    drop(guard);
    let out = landing.await.unwrap();
    assert!(matches!(out, LandOutcome::Merged { .. }), "{out:?}");
    assert_eq!(w.main(), commit);
    assert_eq!(w.ctx.store.task(&task_id).await.unwrap().unwrap().state, TaskState::Merged);
}

#[tokio::test]
async fn parallel_settle_waits_for_attempts_and_binds_the_verdict_to_current_main() {
    let w = world_with(
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        Some("pytest -q"),
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both checks running", || async { w.fake.hold_waiting() >= 2 }).await;
    let mut probe = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(probe.settle().await.unwrap(), Settle::Idle, "settle returns Idle while attempts are active");
    w.fake.clear_hold();
    hold.permits.add_permits(2);
    let joined =
        tokio::time::timeout(Duration::from_secs(170), handle).await.expect("the scheduler finished after settling");
    joined.unwrap();
    let run = w.ctx.store.run_by_id(w.run_id).await.unwrap().unwrap();
    assert!(run.is_done(), "the run ended once every attempt was merged");
    let main = w.main();
    assert_eq!(run.done_commit.as_deref(), Some(main.as_str()));
    assert_eq!(w.task_state(&a).await, TaskState::Merged);
    assert_eq!(w.task_state(&b).await, TaskState::Merged);
    let verdict = w.ctx.store.main_test(w.run_id).await.unwrap().expect("main verdict");
    assert_eq!(verdict.commit, main, "the verdict is bound to the exact main commit");
    assert!(verdict.passed);
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
}

#[tokio::test]
async fn ready_attempt_on_main_finalizes_without_overwriting_a_newer_verdict() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task_id, task_commit, gate_id) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let base = w.main();
    let (_, commit) = w.bare.merge("task/T-001", "gate/T-001.x");
    w.bare.git(&["update-ref", "refs/heads/main", &commit]);
    let task = w.ctx.store.task(&task_id).await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task);
    let env_tag = w.env_tag("w-01");
    let attempt = w
        .ctx
        .store
        .claim_gate_attempt(
            gate_id,
            0,
            0,
            "w-01",
            "gate-attempts/demo/x",
            "gate/T-001.1.0.x",
            &fp,
            &env_tag,
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let tree = w.bare.rev(&format!("{commit}^{{tree}}"));
    assert!(w.ctx.store.attempt_record_candidate(attempt.id, &base, &task_commit, &commit, &tree).await.unwrap());
    let stale = MainTest {
        commit: "another-commit".into(),
        passed: false,
        tests: None,
        detail: "x".into(),
        at: 1,
        env: String::new(),
    };
    assert!(
        w.ctx
            .store
            .attempt_ready(attempt.id, &[], None, None, Some(&stale), &andaime_store::AttemptTimings::default())
            .await
            .unwrap()
    );
    let mut gate = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), andaime_controller::run::gate::Step::Done);
    assert!(w.fake.ran().is_empty(), "finalizing books runs no exec");
    assert_eq!(w.main(), commit);
    assert_eq!(w.task_state(&task_id).await, TaskState::Merged);
    assert_eq!(w.ctx.store.main_test(w.run_id).await.unwrap(), None, "a stale verdict is never written");
    let attempts = w.ctx.store.gate_attempts(gate_id).await.unwrap();
    assert_eq!(attempts[0].state, AttemptState::Merged);
}

#[tokio::test]
async fn parallel_sibling_moves_never_hold_but_external_moves_do() {
    // Sibling part: B's carried counters already have 4 sibling moves; its next attempt loses
    // one more to A's landing. Sibling moves are not external, so B is not held and retries.
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    // Hold B's check on w-02 until A has landed, so the sibling-move accounting is deterministic.
    let hold = w.fake.set_worker_hold("w-02", "cargo build", 0);
    let (a, ca, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let task_b = w.ctx.store.task(&b).await.unwrap().unwrap();
    let fp_b = repo::plan_fingerprint(&w.ctx.settings, &task_b);
    let env_b = w.env_tag("w-02");
    let old = w
        .ctx
        .store
        .claim_gate_attempt(
            gb,
            0,
            0,
            "w-02",
            "gate-attempts/demo/old-b",
            "gate/T-002.old",
            &fp_b,
            &env_b,
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(w.ctx.store.attempt_supersede(old.id, "main_moved_sibling", "old", 4, 0, 0).await.unwrap().is_some());
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A landed while B is held in its check", || async { w.task_state(&a).await == TaskState::Merged }).await;
    assert_eq!(w.task_state(&b).await, TaskState::Gate, "B is still checked on the old base");
    assert!(w.fake.hold_waiting() >= 1, "B's check on w-02 is held");
    hold.permits.add_permits(1);
    wait_until("both tasks merge", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let attempts_b = w.ctx.store.gate_attempts(gb).await.unwrap();
    let lost = attempts_b
        .iter()
        .find(|x| x.state == AttemptState::Superseded && x.id != old.id)
        .expect("B lost one attempt to A's sibling landing");
    assert_eq!(lost.cause, "main_moved_sibling");
    assert_eq!((lost.moves, lost.external_moves), (5, 0), "sibling moves never count external");
    assert_eq!(w.task_state(&b).await, TaskState::Merged, "B was not held at 5 sibling moves");
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // External part: the carried 4 external moves plus one external move during the next check
    // reach HOLD_AFTER and hold the entry.
    let w = world(2, vec![worker_cfg("w-01", 4, true)]).await;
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
    assert!(w.ctx.store.attempt_supersede(old.id, "main_moved_external", "old", 4, 4, 0).await.unwrap().is_some());
    w.fake.move_main_on_next_checks(1);
    let before = w.main();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the entry is held at five external moves", || async {
        w.ctx.store.gate_row(gate).await.unwrap().unwrap().state == GateState::SentBack
    })
    .await;
    let entry = w.ctx.store.gate_row(gate).await.unwrap().unwrap();
    assert!(entry.reason.contains("Main moved under the merge gate 5 times"), "{}", entry.reason);
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!((task_row.state, task_row.data.send_backs), (TaskState::Paused, 0));
    assert_ne!(w.main(), before, "main moved externally");
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    let last = attempts.iter().find(|a| a.attempt_no == 1).expect("the retried attempt");
    assert_eq!((last.state, last.moves, last.external_moves), (AttemptState::Superseded, 5, 5));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A commit without an attempt lands only on the very main its caller looked at, and never in a
/// paused run.
#[tokio::test]
async fn a_direct_landing_needs_the_main_its_caller_saw() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let control = GateControl::new();
    let seen = w.main();
    let docs = w.bare.commit_file("task/docs", &seen, "README.md", "read me\n");
    let more = w.bare.commit_file("task/more", &docs, "README.md", "read me again\n");
    w.ctx.store.set_run_paused(w.run_id, true).await.unwrap();
    assert!(!land_if_main_at(&w.ctx, &control, &docs, &seen).await.unwrap(), "the run is paused");
    assert_eq!(w.main(), seen);
    w.ctx.store.set_run_paused(w.run_id, false).await.unwrap();
    assert!(land_if_main_at(&w.ctx, &control, &docs, &seen).await.unwrap());
    assert_eq!(w.main(), docs);
    assert!(!land_if_main_at(&w.ctx, &control, &more, &seen).await.unwrap(), "main moved since");
    assert_eq!(w.main(), docs);
}

/// An attempt that loses main to such a commit lost it to its own run: that never counts toward
/// holding its entry, as a stranger's commit does.
#[tokio::test]
async fn a_direct_landing_counts_as_a_siblings() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let seen = w.main();
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the check runs", || async { w.fake.hold_waiting() == 1 }).await;
    let docs = w.bare.commit_file("task/docs", &seen, "README.md", "read me\n");
    assert!(land_if_main_at(&w.ctx, &control, &docs, &seen).await.unwrap());
    hold.permits.add_permits(1);
    wait_until("the task merges", || async { w.task_state(&a).await == TaskState::Merged }).await;
    let attempts = w.ctx.store.gate_attempts(ga).await.unwrap();
    let lost = attempts.iter().find(|x| x.attempt_no == 0).unwrap();
    assert_eq!((lost.cause.as_str(), lost.moves, lost.external_moves), ("main_moved_sibling", 1, 0));
    assert!(w.bare.contains(&ca, &w.main()) && w.bare.contains(&docs, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The gate loads only the open tasks. An entry of a task that closed meanwhile is not among
/// them, and must not be told that its task never existed.
#[tokio::test]
async fn an_entry_of_a_closed_task_is_not_sent_back_as_missing() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.ctx.store.set_task_state(&a, TaskState::Merged, None).await.unwrap();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the other task merges", || async { w.task_state(&b).await == TaskState::Merged }).await;
    let entry = w.ctx.store.gate_row(ga).await.unwrap().unwrap();
    assert_ne!(entry.state, GateState::SentBack, "{}", entry.reason);
    assert_eq!(w.task_state(&a).await, TaskState::Merged);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// B waits for A's lease. Its branch is read once and not at every pass while neither main nor
/// the branch is known to have moved; before B is claimed it is read again, so a branch that
/// went away costs no attempt.
#[tokio::test]
async fn a_waiting_branch_is_read_once_and_again_before_its_claim() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (a, _, _) = w.add_task("a", &["src/**"], "a.txt", "a\n", "").await;
    let hold = w.fake.set_repo_hold(&format!("task/{a}"), 0);
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A merges its branch", || async { w.fake.repo_hold_waiting() == 1 }).await;
    let (b, _, gb) = w.add_task("b", &["src/**"], "b.txt", "b\n", "").await;
    w.ctx.emit(RunEvent::Gate);
    // How many passes found B's lease taken.
    let looked = || {
        let skips = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default()).skips;
        skips.lease_overlap + skips.lease_overlap_merge_risk
    };
    wait_until("B waits for A's lease", || async { looked() >= 1 }).await;
    w.bare.git(&["update-ref", "-d", &format!("refs/heads/task/{b}")]);
    // The first pass may have begun before the branch went away; the ones after it did not.
    let before = looked();
    wait_until("the gate looks for work again", || async {
        w.ctx.emit(RunEvent::Gate);
        looked() >= before + 3
    })
    .await;
    assert_eq!(w.task_state(&b).await, TaskState::Gate, "the branch was not read again");
    // A fails, so main stays where B's branch was found good. A keeps its lease until a split
    // replaces it.
    w.fake.fail_task_from_attempt(&a, 0, "cargo build");
    hold.permits.add_permits(1);
    wait_until("A is sent back", || async { w.task_state(&a).await == TaskState::SentBack }).await;
    w.ctx.store.set_task_state(&a, TaskState::Replaced, None).await.unwrap();
    w.ctx.emit(RunEvent::Task { id: a.clone() });
    wait_until("B is sent back", || async { w.task_state(&b).await == TaskState::SentBack }).await;
    assert!(w.ctx.store.gate_attempts(gb).await.unwrap().is_empty(), "no attempt was spent on it");
    let reason = w.ctx.store.gate_reason(&b).await.unwrap().unwrap();
    assert!(reason.contains("was never pushed"), "{reason}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn settle_rechecks_pause_after_the_checkout_and_before_the_done_test() {
    let w = world_with(1, Vec::new(), Some("pytest -q"), vec![worker_cfg("w-01", 4, true)]).await;
    let ready = w.add_ready_task("a", &["a.txt"]).await;
    w.ctx.store.set_task_state(&ready, TaskState::Merged, None).await.unwrap();
    let hold = w.fake.set_repo_hold(MAIN, 0);
    let mut gate = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    let store = w.ctx.store.clone();
    let run_id = w.run_id;
    let settling = tokio::spawn(async move { gate.settle().await });
    wait_until("the settle checkout waits", || async { w.fake.repo_hold_waiting() >= 1 }).await;
    store.set_run_paused(run_id, true).await.unwrap();
    w.fake.clear_repo_hold();
    hold.permits.add_permits(1);
    let out = tokio::time::timeout(Duration::from_secs(60), settling).await.unwrap().unwrap().unwrap();
    assert_eq!(out, Settle::Idle, "a pause recorded during the checkout stops the settle round");
    assert!(!w.fake.ran_commands().iter().any(|c| c == "pytest -q"), "the done-test never started while paused");
    assert!(!w.ctx.store.run_by_id(run_id).await.unwrap().unwrap().is_done());
    // Resuming reuses the stored round and its journaled checkout, then runs the done-test.
    w.ctx.store.set_run_paused(run_id, false).await.unwrap();
    let mut gate = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    let check: Value =
        serde_json::from_str(&w.ctx.store.meta(&format!("main_check.{run_id}")).await.unwrap().expect("stored check"))
            .unwrap();
    let dir = check["dir"].as_str().unwrap().to_owned();
    assert!(
        w.fake
            .ran()
            .iter()
            .any(|c| c.tool == "shell" && c.input["command"] == "pytest -q" && c.cwd.as_deref() == Some(dir.as_str())),
        "the done-test ran in the stored settle checkout"
    );
}
