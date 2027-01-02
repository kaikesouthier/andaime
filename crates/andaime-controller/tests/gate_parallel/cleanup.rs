//! Folders and branches that nobody needs any more go, and those in use stay.

use crate::batch_kit::{BATCH_TEST_LOCK, build_check, prepare_batch};
use crate::worker::worker_cfg;
use crate::world::{spawn_scheduler, wait_until, world, world_batch, world_with};
use andaime_controller::git::MAIN;
use andaime_controller::run::gate::{Gate, GateExec};
use andaime_controller::run::{Check, RunEvent, repo};
use andaime_store::{AttemptCarry, BatchState, GateState, NewGateBatchEntry, NewTask, TaskData, TaskState};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[tokio::test]
async fn parallel_cleanup_only_on_capable_workers_and_respects_busy_dir() {
    // Capable worker: terminal attempt and audit dirs are cleaned after the (zero) grace.
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (handle, _metrics, _control) =
        spawn_scheduler(&w, w.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), None);
    wait_until("the task merged", || async { w.task_state(&task).await == TaskState::Merged }).await;
    wait_until("the attempt directory cleaned", || async {
        w.ctx.store.gate_attempts(gate).await.unwrap().iter().any(|a| a.dir_clean)
    })
    .await;
    let attempt = w.ctx.store.gate_attempts(gate).await.unwrap().into_iter().next().unwrap();
    let audit = format!("gate-audit/demo/{gate}.0");
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(cleaned.iter().any(|(worker, dir)| worker == "w-01" && dir == &attempt.checkout_dir), "{cleaned:?}");
    assert!(cleaned.iter().any(|(worker, dir)| worker == "w-01" && dir == &audit), "{cleaned:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // Old worker: no cleanup call is sent and the row stays for a later upgrade.
    let old = world(1, vec![worker_cfg("w-01", 4, false)]).await;
    let (task, _, gate) = old.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (handle, _metrics, _control) =
        spawn_scheduler(&old, old.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), None);
    wait_until("the task merged on the old worker", || async { old.task_state(&task).await == TaskState::Merged })
        .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let attempt = old.ctx.store.gate_attempts(gate).await.unwrap().into_iter().next().unwrap();
    assert!(!attempt.dir_clean, "an old worker's row stays dir_clean = 0 for a later upgrade");
    assert!(old.fake.cleaned.lock().unwrap().is_empty(), "no cleanup was sent to an old worker");
    old.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// It may wait for hours before it lands, and lands from its branch.
#[tokio::test]
async fn an_attempt_gives_its_checkouts_back_once_it_is_ready() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (_, _, entry) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let mut gate = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), andaime_controller::run::gate::Step::Done);
    let attempt = w.ctx.store.gate_attempts(entry).await.unwrap().remove(0);
    let queue = w.ctx.store.meta(&format!("gate.dir_clean.{}", w.run_id)).await.unwrap().unwrap();
    let queue: Value = serde_json::from_str(&queue).unwrap();
    let dirs: Vec<&str> = queue.as_array().unwrap().iter().filter_map(|item| item["dir"].as_str()).collect();
    for dir in [attempt.checkout_dir, format!("gate-audit/demo/{entry}.{}", attempt.attempt_no)] {
        assert!(dirs.contains(&dir.as_str()), "{dir} in {dirs:?}");
    }
}

#[tokio::test]
async fn parallel_stale_gate_branch_late_push_is_cleaned_and_active_branch_kept() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate_id) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    // Land it once so the entry is terminal and its branches are gone.
    let mut gate = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), andaime_controller::run::gate::Step::Done);
    assert_eq!(w.task_state(&task).await, TaskState::Merged);
    assert_eq!(w.gate_branches(), "", "terminal entry branches are deleted");
    let orphan = format!("gate/T-001.{gate_id}.0.01late00000000000000000000");
    w.bare.commit_on(&orphan, &w.main(), "late abandoned push");
    assert!(w.has_branch(&orphan));
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, Some(Duration::ZERO));
    wait_until("the late gate branch is swept", || async { !w.has_branch(&orphan) }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_branch_gc_keeps_an_open_runs_batch_branches_and_sweeps_ended_runs() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let ended_run = w.run_id;
    // `new_run` ends the run this scheduler serves and opens a fresh active run.
    let active_run = w.ctx.store.new_run("demo").await.unwrap().id;
    let active = format!("gate/batch.demo.{active_run}.b1.0.01active");
    let ended = format!("gate/batch.demo.{ended_run}.b1.0.01ended");
    w.bare.commit_on(&active, &w.main(), "active batch step");
    w.bare.commit_on(&ended, &w.main(), "ended batch step");
    let stale = "gate/main.999.0.01stale".to_owned();
    w.bare.commit_on(&stale, &w.main(), "stale settle");
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, Some(Duration::ZERO));
    wait_until("the ended run's batch branch is swept", || async { !w.has_branch(&ended) }).await;
    assert!(w.has_branch(&active), "an open run's batch branch is never deleted by GC");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_final_cleanup_cleans_last_attempt_dirs_after_the_run_is_done() {
    // The default 60 s grace leaves the last attempt's fresh rows alone; only the final pass
    // after Settle::Done drains them, and no later run would ever revisit this run's rows.
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the task merges", || async { w.task_state(&task).await == TaskState::Merged }).await;
    w.ctx.store.finish_run(w.run_id, None, "done").await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    tokio::time::timeout(Duration::from_secs(170), handle).await.expect("the scheduler finished").unwrap();
    let attempt = w.ctx.store.gate_attempts(gate).await.unwrap().into_iter().next().unwrap();
    assert!(attempt.dir_clean, "the final pass cleaned the last attempt despite the 60 s grace");
    let audit = format!("gate-audit/demo/{gate}.0");
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(
        cleaned.iter().any(|(worker, dir)| worker == "w-01" && dir == &attempt.checkout_dir),
        "the attempt checkout was cleaned: {cleaned:?}"
    );
    assert!(cleaned.iter().any(|(worker, dir)| worker == "w-01" && dir == &audit), "{cleaned:?}");
}

#[tokio::test]
async fn parallel_final_cleanup_cleans_the_settle_checkout_after_the_run_is_done() {
    let w = world_with(1, Vec::new(), Some("pytest -q"), vec![worker_cfg("w-01", 4, true)]).await;
    let ready = w.add_ready_task("a", &["a.txt"]).await;
    w.ctx.store.set_task_state(&ready, TaskState::Merged, None).await.unwrap();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    tokio::time::timeout(Duration::from_secs(170), handle).await.expect("the scheduler settled").unwrap();
    let run = w.ctx.store.run_by_id(w.run_id).await.unwrap().unwrap();
    assert!(run.is_done(), "the settle check ran on main and declared the run done");
    let check: Value = serde_json::from_str(
        &w.ctx.store.meta(&format!("main_check.{}", w.run_id)).await.unwrap().expect("the check was stored"),
    )
    .unwrap();
    let dir = check["dir"].as_str().unwrap().to_owned();
    assert!(dir.starts_with("gate-main/demo/"), "{dir}");
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(
        cleaned.iter().any(|(worker, d)| worker == "w-01" && d == &dir),
        "the final settle checkout was cleaned at done: {cleaned:?} ({dir})"
    );
    let queue = w.ctx.store.meta(&format!("gate.dir_clean.{}", w.run_id)).await.unwrap().unwrap_or_default();
    assert!(queue.is_empty() || queue == "[]", "the settle cleanup queue is drained: {queue}");
}

#[tokio::test]
async fn parallel_final_cleanup_excludes_failed_rows_and_reaches_later_cleanable_ones() {
    // More than one final-cleanup page of terminal rows on a permanently failing worker, with a
    // cleanable row after them: excluding failed rows lets the final pass reach the healthy row.
    let w = world(1, vec![worker_cfg("w-bad", 4, true), worker_cfg("w-good", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let mut bad = Vec::new();
    for i in 0..64u32 {
        let no = w.ctx.store.gate_attempt_next_no(gate).await.unwrap();
        let dir = format!("gate-attempts/demo/bad{i}");
        let branch = format!("gate/{task}.{gate}.{no}.bad");
        let attempt = w
            .ctx
            .store
            .claim_gate_attempt(gate, no, 0, "w-bad", &dir, &branch, "fp", "", AttemptCarry::default())
            .await
            .unwrap()
            .unwrap();
        assert!(w.ctx.store.attempt_supersede(attempt.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
        bad.push(attempt.id);
    }
    let no = w.ctx.store.gate_attempt_next_no(gate).await.unwrap();
    let healthy = w
        .ctx
        .store
        .claim_gate_attempt(
            gate,
            no,
            0,
            "w-good",
            "gate-attempts/demo/healthy",
            &format!("gate/{task}.{gate}.{no}.good"),
            "fp",
            "",
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(w.ctx.store.attempt_supersede(healthy.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    w.ctx.store.gate_update(gate, GateState::Merged, &[], "", Some("done")).await.unwrap();
    w.ctx.store.set_task_state(&task, TaskState::Merged, None).await.unwrap();
    assert!(matches!(w.ctx.store.finish_run(w.run_id, None, "done").await.unwrap(), andaime_store::RunEnd::Done(_)));
    w.fake.fail_clean("w-bad");
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    tokio::time::timeout(Duration::from_secs(170), handle).await.expect("the scheduler settled and finished").unwrap();
    assert!(
        w.ctx.store.gate_attempt(healthy.id).await.unwrap().unwrap().dir_clean,
        "the later cleanable row is reached after the failing page"
    );
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(
        cleaned.iter().any(|(worker, dir)| worker == "w-good" && dir == "gate-attempts/demo/healthy"),
        "{cleaned:?}"
    );
    for id in bad {
        assert!(!w.ctx.store.gate_attempt(id).await.unwrap().unwrap().dir_clean, "a failing row is never marked clean");
    }
}

#[tokio::test]
async fn parallel_cleanup_drains_older_runs_settle_queues_across_runs() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let ended = w.run_id;
    let middle = w.ctx.store.new_run("demo").await.unwrap().id;
    let active = w.ctx.store.new_run("demo").await.unwrap().id;
    w.ctx
        .store
        .set_meta(
            &format!("gate.dir_clean.{ended}"),
            &json!([{"worker": "w-01", "dir": "gate-main/demo/10.0.old", "at": 0}]).to_string(),
        )
        .await
        .unwrap();
    w.ctx
        .store
        .set_meta(
            &format!("gate.dir_clean.{middle}"),
            &json!([
                {"worker": "w-01", "dir": "gate-main/demo/11.0.old", "at": 0},
                {"worker": "w-01", "dir": "gate-main/demo/11.0.fresh", "at": andaime_store::now_ms()}
            ])
            .to_string(),
        )
        .await
        .unwrap();
    let current = "gate-main/demo/12.0.current";
    w.ctx
        .store
        .set_meta(
            &format!("main_check.{active}"),
            &json!({"commit": "abc", "round": 0, "worker": "w-01", "branch": "gate/main.12.0.x", "dir": current})
                .to_string(),
        )
        .await
        .unwrap();
    w.ctx
        .store
        .set_meta(
            &format!("gate.dir_clean.{active}"),
            &json!([
                {"worker": "w-01", "dir": "gate-main/demo/12.0.old", "at": 0},
                {"worker": "w-01", "dir": current, "at": 0}
            ])
            .to_string(),
        )
        .await
        .unwrap();
    let (handle, _metrics, _control) =
        spawn_scheduler(&w, w.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), None);
    wait_until("the older runs' settle queues are drained", || async {
        let q1 = w.ctx.store.meta(&format!("gate.dir_clean.{ended}")).await.unwrap().unwrap_or_default();
        let q2 = w.ctx.store.meta(&format!("gate.dir_clean.{middle}")).await.unwrap().unwrap_or_default();
        // A directory leaves its queue only after the worker removed it.
        let q3 = w.ctx.store.meta(&format!("gate.dir_clean.{active}")).await.unwrap().unwrap_or_default();
        let cleaned = w.fake.cleaned.lock().unwrap().clone();
        (q1.is_empty() || q1 == "[]")
            && !q2.contains("gate-main/demo/11.0.old")
            && !q3.contains("gate-main/demo/12.0.old")
            && cleaned.iter().any(|(_, d)| d == "gate-main/demo/12.0.old")
    })
    .await;
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(cleaned.iter().any(|(w, d)| w == "w-01" && d == "gate-main/demo/10.0.old"), "{cleaned:?}");
    assert!(cleaned.iter().any(|(w, d)| w == "w-01" && d == "gate-main/demo/11.0.old"), "{cleaned:?}");
    let fresh = "gate-main/demo/11.0.fresh";
    assert!(!cleaned.iter().any(|(_, d)| d == fresh), "that run may be at work and removes it itself: {cleaned:?}");
    assert!(!cleaned.iter().any(|(_, d)| d == current), "an open run's current settle checkout is kept: {cleaned:?}");
    let queue: Value = serde_json::from_str(
        &w.ctx.store.meta(&format!("gate.dir_clean.{active}")).await.unwrap().expect("active queue"),
    )
    .unwrap();
    let dirs: Vec<&str> = queue.as_array().unwrap().iter().filter_map(|i| i["dir"].as_str()).collect();
    assert!(dirs.contains(&current), "the open run's current dir stays queued: {dirs:?}");
    assert!(!dirs.contains(&"gate-main/demo/12.0.old"), "the stale active-run dir is cleaned: {dirs:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_cleanup_drains_older_runs_and_does_not_starve_behind_stuck_rows() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    // An older run of the same project with 8 terminal attempts on an offline worker and one
    // terminal attempt on the healthy worker (newer, so a filled page would have starved it).
    let older = w.ctx.store.new_run("demo").await.unwrap();
    let ids = w
        .ctx
        .store
        .add_tasks(
            older.id,
            vec![NewTask {
                key: "old".into(),
                cluster: "build".into(),
                title: "old".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData::default(),
            }],
        )
        .await
        .unwrap()
        .unwrap();
    let old_task = ids[0].clone();
    assert!(w.ctx.store.claim_task(&old_task, "builder-01", TaskData::default()).await.unwrap());
    let old_gate = w.ctx.store.gate_enter(older.id, &old_task).await.unwrap();
    for i in 0..8u32 {
        let no = w.ctx.store.gate_attempt_next_no(old_gate).await.unwrap();
        let dir = format!("gate-attempts/demo/stuck{i}");
        let branch = format!("gate/{old_task}.{old_gate}.{no}.old");
        let attempt = w
            .ctx
            .store
            .claim_gate_attempt(old_gate, no, 0, "w-gone", &dir, &branch, "fp", "", AttemptCarry::default())
            .await
            .unwrap()
            .unwrap();
        assert!(w.ctx.store.attempt_supersede(attempt.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    }
    let no = w.ctx.store.gate_attempt_next_no(old_gate).await.unwrap();
    let healthy_branch = format!("gate/{old_task}.{old_gate}.{no}.healthy");
    let healthy = w
        .ctx
        .store
        .claim_gate_attempt(
            old_gate,
            no,
            0,
            "w-01",
            "gate-attempts/demo/healthy",
            &healthy_branch,
            "fp",
            "",
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(w.ctx.store.attempt_supersede(healthy.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());

    let (handle, _metrics, _control) =
        spawn_scheduler(&w, w.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), None);
    wait_until("the healthy older-run row is cleaned", || async {
        w.ctx.store.gate_attempt(healthy.id).await.unwrap().unwrap().dir_clean
    })
    .await;
    let stuck = w.ctx.store.gate_attempts(old_gate).await.unwrap();
    assert!(stuck.iter().filter(|a| a.id != healthy.id).all(|a| !a.dir_clean), "offline rows wait for their worker");
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(cleaned.iter().any(|(worker, dir)| worker == "w-01" && dir == "gate-attempts/demo/healthy"), "{cleaned:?}");
    assert!(!cleaned.iter().any(|(_, dir)| dir.starts_with("gate-attempts/demo/stuck")), "{cleaned:?}");
    assert!(w.task_state(&task).await != TaskState::SentBack);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The worker does not take the path for a gate checkout. It never will, so the row leaves the queue once it was
/// asked.
#[tokio::test]
async fn a_directory_the_worker_refuses_to_clean_is_not_asked_for_on_every_pass() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    w.fake.clean_refused.store(true, Ordering::SeqCst);
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (handle, _metrics, _control) =
        spawn_scheduler(&w, w.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), None);
    wait_until("the task merges", || async { w.task_state(&a).await == TaskState::Merged }).await;
    wait_until("the attempt's row leaves the queue", || async {
        w.ctx.store.gate_attempts(ga).await.unwrap().iter().all(|x| x.dir_clean)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let asked = w.fake.clean_asked.lock().unwrap().clone();
    let once: HashSet<&String> = asked.iter().collect();
    assert!(once.len() >= 2, "the attempt's directory and the old gate checkout: {asked:?}");
    for path in once {
        let times = asked.iter().filter(|p| *p == path).count();
        assert!(times <= 2, "{path} is asked for when the attempt is ready and when it has ended, no more: {asked:?}");
    }
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn batch_cleanup_and_gc_cover_terminal_dirs_and_keep_active_batches() {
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
    // Terminal batch 1 (superseded) with a late step branch under its short prefix.
    let (batch1, _, _) = prepare_batch(&w, &[(a.clone(), ga, att_a.id), (b.clone(), gb, att_b.id)]).await;
    assert!(w.ctx.store.gate_batch_supersede(batch1.id, "old batch").await.unwrap());
    let old_branch = format!("gate/b.{}.0.late", batch1.id);
    w.bare.commit_on(&old_branch, &w.main(), "late batch push");
    // Active batch 2 over the same ready attempts, built to `checking` and held on its check.
    let entries = vec![
        NewGateBatchEntry { gate_id: ga, attempt_id: att_a.id, task_id: a.clone(), rank: 0 },
        NewGateBatchEntry { gate_id: gb, attempt_id: att_b.id, task_id: b.clone(), rank: 1 },
    ];
    let plan_fp = repo::batch_plan_fingerprint(&w.ctx.settings);
    let batch2 = w
        .ctx
        .store
        .create_gate_batch(w.run_id, &base, &plan_fp, "w-01", "gate-batches/demo/", "active", &entries)
        .await
        .unwrap()
        .unwrap();
    let sorted = w.ctx.store.gate_batch_entries(batch2.id).await.unwrap();
    let mut prev_branch = String::new();
    for (i, entry) in sorted.iter().enumerate() {
        let step_branch = repo::batch_step_branch(batch2.id, i);
        assert!(w.ctx.store.gate_batch_begin_step(batch2.id, u32::try_from(i).unwrap(), &step_branch).await.unwrap());
        let task = w.ctx.store.task(&entry.task_id).await.unwrap().unwrap();
        let into = if i == 0 { MAIN } else { prev_branch.as_str() };
        let (_, commit) = w.bare.merge_into(&repo::task_branch(&task), into, &step_branch);
        let tree = w.bare.rev(&format!("{commit}^{{tree}}"));
        assert!(
            w.ctx
                .store
                .gate_batch_record_step(batch2.id, u32::try_from(i).unwrap(), &commit, &step_branch, &tree, "w-01")
                .await
                .unwrap()
        );
        prev_branch = step_branch;
    }
    assert!(w.ctx.store.gate_batch_begin_checks(batch2.id, &[]).await.unwrap());
    let _hold = w.fake.set_batch_hold("cargo build", 0);
    let (handle, _metrics, _control) =
        spawn_scheduler(&w, w.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), Some(Duration::ZERO));
    wait_until("the terminal batch dir is cleaned and the old branch swept while the active batch is kept", || async {
        w.ctx.store.gate_batch(batch1.id).await.unwrap().unwrap().dir_clean
            && !w.has_branch(&old_branch)
            && w.fake.batch_hold_waiting() >= 1
    })
    .await;
    let active = w.ctx.store.gate_batch(batch2.id).await.unwrap().unwrap();
    assert_eq!(active.state, BatchState::Checking);
    assert!(!active.dir_clean, "an active batch directory is never cleaned");
    assert!(w.has_branch(&prev_branch), "the active batch's step branch is never deleted by GC");
    let cleaned = w.fake.cleaned.lock().unwrap().clone();
    assert!(
        cleaned.iter().any(|(worker, dir)| worker == "w-01" && dir == &batch1.checkout_dir),
        "the terminal batch directory was cleaned: {cleaned:?}"
    );
    assert!(
        !cleaned.iter().any(|(_, dir)| dir == &active.checkout_dir),
        "the active batch directory was not cleaned: {cleaned:?}"
    );
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;

    // An old cleanup-unsupported worker receives no batch cleanup call and keeps dir_clean = 0.
    let old = world_batch(
        1,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, false)],
    )
    .await;
    let (a, _, ga) = old.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (att_a, base, _, _) = old.manual_ready_attempt(ga, &a, 0, 0, "w-01", vec![build_check()], None, 0).await;
    let plan_fp = repo::batch_plan_fingerprint(&old.ctx.settings);
    let failed = old
        .ctx
        .store
        .create_gate_batch(
            old.run_id,
            &base,
            &plan_fp,
            "w-01",
            "gate-batches/demo/",
            "oldworker",
            &[NewGateBatchEntry { gate_id: ga, attempt_id: att_a.id, task_id: a.clone(), rank: 0 }],
        )
        .await
        .unwrap()
        .unwrap();
    assert!(old.ctx.store.gate_batch_fail(failed.id, "old failed").await.unwrap());
    let (handle, _metrics, _control) =
        spawn_scheduler(&old, old.ctx.clone(), Some(Duration::ZERO), Some(Duration::ZERO), Some(Duration::ZERO));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!old.ctx.store.gate_batch(failed.id).await.unwrap().unwrap().dir_clean);
    assert!(old.fake.cleaned.lock().unwrap().is_empty(), "no cleanup was sent to an old worker");
    old.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
