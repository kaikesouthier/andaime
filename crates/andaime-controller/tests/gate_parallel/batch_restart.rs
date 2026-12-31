//! A group that a restart cut short goes on, and lands once.

use crate::batch_kit::{BATCH_TEST_LOCK, all_merged, build_check, prepare_batch, world_of_four};
use crate::worker::worker_cfg;
use crate::world::{fresh_ctx, spawn_scheduler, wait_until, world_batch};
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::{GateCommitter, GateControl, GateExec, GateMetrics, LandOutcome};
use andaime_controller::run::{Check, RunCtx, repo};
use andaime_store::{AttemptState, BatchState, GateState, NewGateBatchEntry, Store, TaskState};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// The controller before this one built batches on one another, and its store allows one for each base. The
/// new one comes up from that store while both are at work: nobody is blamed or checked by itself again.
#[tokio::test]
async fn batches_on_one_another_of_an_older_controller_go_on() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let (mut w, tasks, gates) = world_of_four(2).await;
    let _hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both batches are checked", || async { w.fake.batch_hold_waiting() == 2 }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // The upper one stands on the lower one's head, which is not on main.
    let [lower, upper] = &w.batches().await[..] else { panic!("two batches: {:?}", w.batches_of().await) };
    assert!(w.ctx.store.gate_batch_supersede(upper.id, "for the test").await.unwrap());
    let members: Vec<_> = (w.ctx.store.gate_batch_entries(upper.id).await.unwrap().into_iter())
        .map(|e| NewGateBatchEntry { gate_id: e.gate_id, attempt_id: e.attempt_id, task_id: e.task_id, rank: e.rank })
        .collect();
    let (base, on) = (lower.head_sha.clone().unwrap(), upper.worker_id.clone().unwrap());
    let made = w.ctx.store.create_gate_batch(w.run_id, &base, &upper.plan_fp, &on, "gate-batches/demo/", "x", &members);
    let stacked = made.await.unwrap().unwrap();
    let path = w.dir.path().join("andaime.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "DROP INDEX proofs_taken_away; DROP INDEX proof_runs_on_main; DROP INDEX notes_by_task;
             DROP INDEX execs_looks; DROP INDEX execs_looks_by; DROP INDEX gate_batch_active;
             DROP TABLE deleted_projects;
             DROP TABLE usage_by_key;
             CREATE UNIQUE INDEX gate_batch_one_on_a_base ON gate_batch (run_id, base_sha)
                 WHERE state IN ('constructing', 'checking', 'ready', 'landing');
             PRAGMA user_version = 20;",
        )
        .unwrap();

    w.ctx = RunCtx { store: Store::open(&path).await.unwrap(), ..fresh_ctx(&w) };
    w.fake.clear_batch_hold();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("all four are merged", || all_merged(&w, &tasks)).await;
    let batch = async |id: i64| w.ctx.store.gate_batch(id).await.unwrap().unwrap().state;
    assert_eq!(batch(lower.id).await, BatchState::Merged);
    // It lands if the lower one was there first, and else its members are checked on main.
    let ended = batch(stacked.id).await;
    assert!(matches!(ended, BatchState::Merged | BatchState::Superseded), "{ended}");
    for (task, gate) in tasks.iter().zip(gates) {
        assert_eq!((w.only_attempt(gate).await.state, w.send_backs(task).await), (AttemptState::Merged, 0));
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Something else moves main while a batch is checked. That costs the check of the batch, and
/// nothing that its members passed by themselves.
#[tokio::test]
async fn a_main_that_moves_under_a_batch_costs_only_the_batch() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.fake.move_main_on_next_batch_checks(1);
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merge after the stale batch", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let both = vec![a.clone(), b.clone()];
    assert_eq!(w.batches_of().await, [(BatchState::Superseded, both.clone()), (BatchState::Merged, both)]);
    assert_eq!(w.fake.ran_commands(), ["cargo build"; 2]);
    let main = w.main();
    for (gate, commit) in [(ga, &ca), (gb, &cb)] {
        let attempt = w.only_attempt(gate).await;
        assert_eq!((attempt.state, attempt.moves), (AttemptState::Merged, 0));
        assert!(w.bare.contains(commit, &main));
    }
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!((snapshot.batches_superseded, snapshot.batches_landed, snapshot.cas_losses_external), (1, 1, 1));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn batch_restart_recovers_checking_batch_same_ids_and_landing_once() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![
            Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() },
            Check { name: "lint".into(), command: "cargo clippy".into(), timeout_secs: 300, ..Check::default() },
        ],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    w.ready_on_an_older_main(&[(&a, ga), (&b, gb)]).await;
    let _hold = w.fake.set_batch_hold("cargo clippy", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the batch holds in its lint check", || async { w.fake.batch_hold_waiting() >= 1 }).await;
    let before = w.batches().await;
    assert_eq!(before.len(), 1, "{before:?}");
    let batch = before[0].clone();
    assert_eq!(batch.state, BatchState::Checking);
    assert_eq!(batch.step, 2);
    let entries_before = w.ctx.store.gate_batch_entries(batch.id).await.unwrap();
    // Crash the controller while the batch is checking.
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    w.fake.clear_batch_hold();
    let after_crash = w.ctx.store.gate_batch(batch.id).await.unwrap().unwrap();
    assert_eq!(after_crash.state, BatchState::Checking, "the batch row survives the crash");
    let (handle2, _metrics2, _control2) = spawn_scheduler(&w, fresh_ctx(&w), None, None, None);
    wait_until("both tasks merge after the batch resumes", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let after = w.batches().await;
    assert_eq!(after.len(), 1, "the same batch row resumed: {after:?}");
    assert_eq!(after[0].id, batch.id);
    assert_eq!(after[0].state, BatchState::Merged);
    assert_eq!(after[0].checkout_dir, batch.checkout_dir);
    assert_eq!(after[0].step, 2);
    assert_eq!(after[0].branch, batch.branch);
    assert_eq!(after[0].head_sha, batch.head_sha);
    let entries_after = w.ctx.store.gate_batch_entries(batch.id).await.unwrap();
    assert_eq!(
        entries_after.iter().map(|e| e.attempt_id).collect::<Vec<_>>(),
        entries_before.iter().map(|e| e.attempt_id).collect::<Vec<_>>()
    );
    let ran = w.fake.ran();
    for step in ["merge0", "merge1"] {
        let id = format!("batch.{}.{step}", batch.id);
        assert_eq!(ran.iter().filter(|c| c.id == id).count(), 1, "{step} ran once; the journal answered after restart");
    }
    let build_id = ran
        .iter()
        .find(|c| {
            c.tool == "shell"
                && c.input["command"] == "cargo build"
                && c.cwd.as_deref().is_some_and(|d| d.starts_with("gate-batches/"))
        })
        .expect("batch build ran")
        .id
        .clone();
    assert!(build_id.starts_with(&format!("batch.{}.check0-", batch.id)), "{build_id}");
    assert_eq!(ran.iter().filter(|c| c.id == build_id).count(), 1, "the journal answered check0 after restart");
    let lint_ids: HashSet<String> = ran
        .iter()
        .filter(|c| {
            c.tool == "shell"
                && c.input["command"] == "cargo clippy"
                && c.cwd.as_deref().is_some_and(|d| d.starts_with("gate-batches/"))
        })
        .map(|c| c.id.clone())
        .collect();
    assert_eq!(lint_ids.len(), 1, "the resumed check reused the same exec id: {lint_ids:?}");
    assert!(lint_ids.iter().all(|id| id.starts_with(&format!("batch.{}.check1-", batch.id))));
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle2).await;
}

#[tokio::test]
async fn batch_recovers_a_pending_step_branch_pushed_before_record() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (att_a, base, _, _) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (att_b, _, _, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    let plan_fp = repo::batch_plan_fingerprint(&w.ctx.settings);
    let entries = vec![
        NewGateBatchEntry { gate_id: ga, attempt_id: att_a.id, task_id: a.clone(), rank: 0 },
        NewGateBatchEntry { gate_id: gb, attempt_id: att_b.id, task_id: b.clone(), rank: 1 },
    ];
    let batch = w
        .ctx
        .store
        .create_gate_batch(w.run_id, &base, &plan_fp, "w-01", "gate-batches/demo/", "pending", &entries)
        .await
        .unwrap()
        .expect("batch");
    let step_branch = format!("gate/b.{}.0.crash", batch.id);
    assert!(w.ctx.store.gate_batch_begin_step(batch.id, 0, &step_branch).await.unwrap());
    // The worker pushed the step-0 merge before the controller died; record_step never ran.
    let (pushed_base, pushed) = w.bare.merge_into(&format!("task/{a}"), MAIN, &step_branch);
    assert_eq!(pushed_base, base);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merge after adopting the pending branch", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let batches = w.batches().await;
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].id, batch.id);
    assert_eq!(batches[0].state, BatchState::Merged);
    let ran = w.fake.ran();
    let merge_ids: Vec<String> =
        ran.iter().filter(|c| c.tool == "repo" && c.input["action"] == "merge").map(|c| c.id.clone()).collect();
    assert!(
        !merge_ids.iter().any(|id| id == &format!("batch.{}.merge0", batch.id)),
        "the already-pushed step 0 branch was adopted without rerunning its merge: {merge_ids:?}"
    );
    assert!(merge_ids.iter().any(|id| id == &format!("batch.{}.merge1", batch.id)), "{merge_ids:?}");
    let main = w.main();
    assert!(w.bare.contains(&pushed, &main));
    assert!(w.bare.contains(&cb, &main));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn batch_restart_landing_finalizes_once_retries_or_supersedes() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    // (a) Crash after CAS: landing state with the head on main finalizes books only.
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (att_a, _base, _, _) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (att_b, _, _, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    let (batch, _entries, head) = prepare_batch(&w, &[(a.clone(), ga, att_a.id), (b.clone(), gb, att_b.id)]).await;
    assert!(w.ctx.store.gate_batch_landing(batch.id).await.unwrap());
    w.bare.git(&["update-ref", "refs/heads/main", &head]);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the recovered landing finalizes books", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    assert!(w.fake.ran().is_empty(), "books-only recovery runs no exec: {:?}", w.fake.ran());
    assert_eq!(w.main(), head, "main was not moved again");
    assert_eq!(w.ctx.store.gate_batch(batch.id).await.unwrap().unwrap().state, BatchState::Merged);
    for att in [att_a.id, att_b.id] {
        assert_eq!(w.ctx.store.gate_attempt(att).await.unwrap().unwrap().state, AttemptState::Merged);
    }
    assert_eq!(w.ctx.store.gate_row(ga).await.unwrap().unwrap().state, GateState::Merged);
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 1, "one sample, never duplicated");
    assert_eq!(w.ctx.store.main_test(w.run_id).await.unwrap().unwrap().commit, head);

    // (b) Landing with head not on main and base moved: the batch ends, and its members stay ready.
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (att_a, _base, _, _) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (att_b, _, _, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    let (batch, _entries, _head) = prepare_batch(&w, &[(a.clone(), ga, att_a.id), (b.clone(), gb, att_b.id)]).await;
    assert!(w.ctx.store.gate_batch_landing(batch.id).await.unwrap());
    let base = w.main();
    let external = w.bare.commit_on(MAIN, &base, "someone else's merge");
    // No workers: no other batch starts while we inspect the books.
    w.fake.remove_worker("w-01");
    w.fake.remove_worker("w-02");
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the landing batch is superseded", || async {
        w.ctx.store.gate_batch(batch.id).await.unwrap().unwrap().state == BatchState::Superseded
    })
    .await;
    assert_eq!(w.main(), external, "main keeps the external move");
    for (gate, task, att) in [(&ga, &a, &att_a), (&gb, &b, &att_b)] {
        let stored = w.ctx.store.gate_attempt(att.id).await.unwrap().unwrap();
        assert_eq!((stored.state, stored.moves), (AttemptState::Ready, 0), "what it passed stays passed");
        assert_eq!(w.task_state(task).await, TaskState::Gate, "no terminal task books are written");
        assert_eq!(w.ctx.store.gate_row(*gate).await.unwrap().unwrap().state, GateState::Checking);
    }
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 0);
    assert_eq!(w.ctx.store.main_test(w.run_id).await.unwrap(), None);
    assert!(w.fake.ran().is_empty());
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // (c) Landing with head not on main but main still at base: revert to ready and retry.
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (att_a, _base, _, _) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (att_b, _, _, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    let (batch, _entries, head) = prepare_batch(&w, &[(a.clone(), ga, att_a.id), (b.clone(), gb, att_b.id)]).await;
    assert!(w.ctx.store.gate_batch_landing(batch.id).await.unwrap());
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the reverted landing retries and merges", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    assert_eq!(w.ctx.store.gate_batch(batch.id).await.unwrap().unwrap().state, BatchState::Merged);
    assert_eq!(w.main(), head);
    assert!(w.fake.ran().is_empty(), "landing does not run execs");
}

#[tokio::test]
async fn batch_commit_refuses_if_any_member_state_changed_and_rolls_back() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let w = world_batch(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
    )
    .await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (att_a, base, _, _) = w.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let (att_b, _, _, _) = w.manual_ready_attempt(gb, &b, 0, 1, "w-02", vec![build_check()], None, 0).await;
    let (batch, entries, _head) = prepare_batch(&w, &[(a.clone(), ga, att_a.id), (b.clone(), gb, att_b.id)]).await;
    // A member task leaves the gate before landing: the whole landing must roll back.
    w.ctx.store.set_task_state(&b, TaskState::Paused, None).await.unwrap();
    let control = Arc::new(GateControl::new());
    let metrics = Arc::new(GateMetrics::new());
    let committer = GateCommitter::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>, control, metrics);
    let out = committer.land_batch(&batch, &entries).await.unwrap();
    assert!(matches!(out, LandOutcome::Superseded { .. }), "{out:?}");
    assert_eq!(w.main(), base, "main never moved");
    assert_eq!(w.ctx.store.gate_batch(batch.id).await.unwrap().unwrap().state, BatchState::Superseded);
    assert_eq!(w.task_state(&a).await, TaskState::Gate);
    assert_eq!(w.task_state(&b).await, TaskState::Paused, "the moved task is not overwritten");
    assert_eq!(w.ctx.store.gate_row(ga).await.unwrap().unwrap().state, GateState::Checking);
    assert_eq!(w.ctx.store.gate_row(gb).await.unwrap().unwrap().state, GateState::Checking);
    for att in [att_a.id, att_b.id] {
        assert_eq!(w.ctx.store.gate_attempt(att).await.unwrap().unwrap().state, AttemptState::Ready);
    }
    assert_eq!(w.ctx.store.test_samples(w.run_id).await.unwrap().len(), 0);
    assert_eq!(w.ctx.store.main_test(w.run_id).await.unwrap(), None);
    assert!(w.fake.ran().is_empty());
}
