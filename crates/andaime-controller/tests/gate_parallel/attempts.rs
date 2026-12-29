//! Attempts beside one another: who runs with whom, and what a stop or a restart leaves of them.

use crate::worker::{ConflictCfg, worker_cfg};
use crate::world::{fresh_ctx, spawn_scheduler, wait_until, world, world_with};
use andaime_controller::run::gate::{Gate, GateExec, run_gate_with};
use andaime_controller::run::{Check, RunEvent};
use andaime_store::{AttemptState, GateState, TaskState};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

// ---- tests -----------------------------------------------------------------------------------------

#[tokio::test]
async fn parallel_gate_merges_disjoint_entries_concurrently() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both checks running", || async { w.fake.hold_waiting() >= 2 }).await;
    w.fake.clear_hold();
    hold.permits.add_permits(2);
    wait_until("both tasks merged", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main), "main holds both task commits");
    assert!(w.fake.max_in_check() >= 2, "the two checks overlapped on separate attempts");
    let attempts_a = w.ctx.store.gate_attempts(ga).await.unwrap();
    let attempts_b = w.ctx.store.gate_attempts(gb).await.unwrap();
    assert!(attempts_a.iter().any(|a| a.checkout_dir.starts_with("gate-attempts/demo/")), "{attempts_a:?}");
    assert!(attempts_b.iter().any(|b| b.checkout_dir.starts_with("gate-attempts/demo/")), "{attempts_b:?}");
    assert!(
        attempts_a.iter().all(|a| attempts_b.iter().all(|b| a.checkout_dir != b.checkout_dir)),
        "each attempt has its own checkout dir"
    );
    assert!(
        attempts_a.iter().all(|a| attempts_b.iter().all(|b| a.gate_branch != b.gate_branch)),
        "each attempt has its own gate branch"
    );
    assert!(attempts_a.iter().chain(&attempts_b).all(|a| !a.checkout_dir.starts_with("gate/demo")));
    assert_eq!(
        w.ctx.store.gate_rows(w.run_id, 10).await.unwrap().iter().filter(|r| r.state == GateState::Merged).count(),
        2
    );
    let _ = (ca, cb);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    assert_eq!(w.gate_branches(), "", "terminal entries clean their gate branches");
}

#[tokio::test]
async fn parallel_cas_loser_remerges_rechecks_with_a_new_attempt_and_sibling_accounting() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both checks running", || async { w.fake.hold_waiting() >= 2 }).await;
    w.fake.clear_hold();
    hold.permits.add_permits(2);
    wait_until("both tasks merged", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let mut loser = None;
    for (task, gate) in [(&a, ga), (&b, gb)] {
        let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
        if let Some(attempt) = attempts.iter().find(|r| r.state == AttemptState::Superseded) {
            assert_eq!(attempt.cause, "main_moved_sibling", "{attempt:?}");
            assert_eq!((attempt.moves, attempt.external_moves), (1, 0), "a sibling move never counts external");
            let next = attempts.iter().find(|r| r.attempt_no == attempt.attempt_no + 1).expect("a new attempt");
            assert_eq!(next.state, AttemptState::Merged);
            assert_ne!(next.gate_branch, attempt.gate_branch);
            assert_ne!(next.checkout_dir, attempt.checkout_dir);
            loser = Some(task.clone());
        }
    }
    assert!(loser.is_some(), "the second CAS loser was superseded as a sibling landing");
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert_eq!(snapshot.cas_losses_sibling, 1, "{snapshot:?}");
    assert_eq!(snapshot.cas_losses_external, 0, "sibling losses never trip the external hold counter");
    assert!(snapshot.attempts_superseded >= 1);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_overlapping_leases_are_serialized() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    w.fake.set_delay(80);
    let (a, _, _) = w.add_task("a", &["src/**"], "a.txt", "a\n", "").await;
    let (b, _, _) = w.add_task("b", &["src/**"], "b.txt", "b\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merged", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.fake.max_in_check(), 1, "overlapping leases never check concurrently");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_empty_lease_entry_runs_alone() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    w.fake.set_delay(60);
    let (a, _, _) = w.add_task("a", &[], "a.txt", "a\n", "").await;
    let (b, _, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merged", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.fake.max_in_check(), 1, "an empty (any-file) lease runs alone");
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    assert!(snapshot.skips.empty_lease >= 1, "the blocked entry records EmptyLease: {snapshot:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_worker_drain_requeues_only_that_workers_attempt() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both checks running", || async { w.fake.hold_waiting() >= 2 }).await;
    let active = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    let on_a = active.iter().find(|x| x.gate_id == ga).expect("attempt for a");
    let on_b = active.iter().find(|x| x.gate_id == gb).expect("attempt for b");
    assert_eq!(on_a.worker_id.as_deref(), Some("w-01"));
    assert_eq!(on_b.worker_id.as_deref(), Some("w-02"));
    // w-01 drains while its check is in flight: only A's attempt is lost.
    w.fake.remove_worker("w-01");
    w.fake.clear_hold();
    hold.permits.add_permits(2);
    wait_until("both tasks merged", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let attempts_a = w.ctx.store.gate_attempts(ga).await.unwrap();
    assert_eq!(attempts_a.iter().find(|x| x.attempt_no == 0).unwrap().state, AttemptState::Superseded);
    assert_eq!(attempts_a.iter().find(|x| x.attempt_no == 0).unwrap().cause, "worker_gone");
    // One more when B landed after A's second attempt had begun: main moved under it then.
    let again: Vec<_> = attempts_a.iter().filter(|x| x.attempt_no > 0).collect();
    assert!((1..=2).contains(&again.len()), "{again:?}");
    assert!(again.iter().all(|x| x.worker_id.as_deref() == Some("w-02")), "{again:?}");
    assert_eq!(again.iter().filter(|x| x.state == AttemptState::Merged).count(), 1, "{again:?}");
    let attempts_b = w.ctx.store.gate_attempts(gb).await.unwrap();
    assert_eq!(attempts_b.len(), 1, "B's attempt on w-02 was untouched");
    assert_eq!((attempts_b[0].attempt_no, attempts_b[0].state), (0, AttemptState::Merged));
    assert!(
        w.fake
            .abandoned
            .lock()
            .unwrap()
            .iter()
            .any(|(worker, prefix)| worker == "w-01" && prefix.starts_with("gate.T-001.1.0."))
    );
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    assert_eq!(w.gate_branches(), "");
}

#[tokio::test]
async fn parallel_restart_resumes_same_attempts_dirs_branches_and_exec_ids() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let _hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both attempts in their checks", || async { w.fake.hold_waiting() >= 2 }).await;
    let before = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(before.len(), 2);
    let ids: Vec<(i64, u32, String, String)> =
        before.iter().map(|x| (x.id, x.attempt_no, x.checkout_dir.clone(), x.gate_branch.clone())).collect();
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
    let after_crash = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
    assert_eq!(
        after_crash
            .iter()
            .map(|x| (x.id, x.attempt_no, x.checkout_dir.clone(), x.gate_branch.clone()))
            .collect::<Vec<_>>(),
        ids,
        "the stored attempts keep their ids, dirs and branches across the stop"
    );
    w.fake.clear_hold();
    let ctx = fresh_ctx(&w);
    let shutdown = ctx.shutdown.clone();
    let exec = Arc::clone(&w.fake) as Arc<dyn GateExec>;
    let second = tokio::spawn(run_gate_with(ctx, exec));
    wait_until("both tasks merged after restart", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let attempts_a = w.ctx.store.gate_attempts(ga).await.unwrap();
    let attempts_b = w.ctx.store.gate_attempts(gb).await.unwrap();
    for attempts in [&attempts_a, &attempts_b] {
        let first = attempts.iter().find(|x| x.attempt_no == 0).expect("attempt 0 resumed and kept its number");
        match first.state {
            AttemptState::Merged => assert_eq!(attempts.len(), 1, "{attempts:?}"),
            AttemptState::Superseded => {
                assert_eq!(first.cause, "main_moved_sibling", "only a sibling CAS loss superseded the resumed attempt");
                assert!(attempts.iter().any(|x| x.attempt_no == 1 && x.state == AttemptState::Merged));
            }
            other => panic!("unexpected attempt state after restart: {other:?}"),
        }
    }
    assert!(attempts_a[0].checkout_dir != attempts_b[0].checkout_dir);
    let merge0 = w
        .fake
        .ran()
        .iter()
        .filter(|c| c.tool == "repo" && c.input["action"] == "merge" && c.id.contains(".0."))
        .count();
    assert_eq!(merge0, 2, "each attempt-0 merge ran once; the journal answered them after the restart");
    assert!(
        w.fake
            .ran()
            .iter()
            .filter(|c| c.tool == "shell" && c.input["command"].as_str() != Some("pwd"))
            .all(|c| c.id.starts_with("gate.T-00")),
        "all resumed calls use attempt-scoped exec ids"
    );
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), second).await;
}

#[tokio::test]
async fn parallel_pause_stops_every_runner_and_resumes_the_same_attempts_and_exec_ids() {
    let w = world_with(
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
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both checks running", || async { w.fake.hold_waiting() >= 2 }).await;
    let before = w.main();
    let stored_before: HashMap<i64, (String, String)> = w
        .ctx
        .store
        .active_gate_attempts(w.run_id)
        .await
        .unwrap()
        .into_iter()
        .map(|x| (x.gate_id, (x.checkout_dir, x.gate_branch)))
        .collect();
    w.ctx.store.set_run_paused(w.run_id, true).await.unwrap();
    w.fake.clear_hold();
    hold.permits.add_permits(2);
    wait_until("the pause persisted after check0", || async {
        let active = w.ctx.store.active_gate_attempts(w.run_id).await.unwrap();
        active.len() == 2
            && active.iter().all(|x| {
                x.state == AttemptState::Running
                    && x.checks.first().map(|c| c.state.as_str()) == Some("pass")
                    && x.checks.get(1).map(|c| c.state.as_str()) == Some("queued")
            })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!w.fake.ran_commands().iter().any(|c| c == "cargo clippy"), "no check started while paused");
    assert_eq!(w.main(), before, "no landing happened while paused");
    assert_eq!(w.ctx.store.active_gate_attempts(w.run_id).await.unwrap().len(), 2);
    w.ctx.store.set_run_paused(w.run_id, false).await.unwrap();
    w.ctx.emit(RunEvent::Run);
    wait_until("both tasks merged after resume", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let check0_ids: Vec<String> = w
        .fake
        .ran()
        .iter()
        .filter(|c| c.tool == "shell" && c.input["command"].as_str() == Some("cargo build"))
        .map(|c| c.id.clone())
        .collect();
    assert_eq!(
        check0_ids.iter().filter(|id| id.contains(".0.")).count(),
        2,
        "the journal answered each attempt-0 check0 on resume; it was not run twice: {check0_ids:?}"
    );
    let unique: HashSet<&String> = check0_ids.iter().collect();
    assert_eq!(unique.len(), check0_ids.len(), "no exec id ran twice: {check0_ids:?}");
    for gate in [ga, gb] {
        let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
        let first = attempts.iter().find(|x| x.attempt_no == 0).expect("the stored attempt stayed attempt 0");
        assert_eq!(
            (first.checkout_dir.clone(), first.gate_branch.clone()),
            stored_before[&gate].clone(),
            "resume kept the stored attempt's dir and branch"
        );
        match first.state {
            AttemptState::Merged => {}
            AttemptState::Superseded => assert_eq!(first.cause, "main_moved_sibling"),
            other => panic!("unexpected attempt state after resume: {other:?}"),
        }
    }
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_kill_switch_stops_new_claims_then_parallel_resumes_when_cleared() {
    let w = world(2, vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)]).await;
    w.ctx.store.set_gate_parallel_off(w.run_id, true).await.unwrap();
    let (a, _, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, _, _) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("a and b merged serially under the switch", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.fake.max_in_check(), 1, "the kill switch drains new work to cap 1");
    let (c, _, _) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "").await;
    let (d, _, _) = w.add_task("d", &["d.txt"], "d.txt", "d\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    w.fake.reset_max_in_check();
    w.ctx.store.set_gate_parallel_off(w.run_id, false).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("both new entries run concurrently after clearing the switch", || async { w.fake.hold_waiting() >= 2 })
        .await;
    w.fake.clear_hold();
    hold.permits.add_permits(2);
    wait_until("c and d merged", || async {
        w.task_state(&c).await == TaskState::Merged && w.task_state(&d).await == TaskState::Merged
    })
    .await;
    assert!(w.fake.max_in_check() >= 2, "clearing the switch restores parallel claims");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn parallel_conflict_on_stale_base_retries_then_sends_back_when_current() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    *w.fake.conflict.lock().unwrap() = Some(ConflictCfg { branch: format!("task/{task}"), stale_once: true });
    w.fake.conflict_stale_once.store(true, Ordering::SeqCst);
    let before = w.main();
    let mut gate_run = Gate::new(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate_run.step().await.unwrap(), andaime_controller::run::gate::Step::Done);
    let after = w.main();
    assert_ne!(after, before, "the stale conflict superseded only; main moved externally");
    assert_eq!(w.ctx.store.task(&task).await.unwrap().unwrap().state, TaskState::SentBack);
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    let first = attempts.iter().find(|a| a.attempt_no == 0).unwrap();
    assert_eq!(first.state, AttemptState::Superseded);
    assert_eq!(first.cause, "conflict_stale_base_external");
    assert_eq!((first.moves, first.external_moves), (1, 1));
    let second = attempts.iter().find(|a| a.attempt_no == 1).unwrap();
    assert_eq!((second.state, second.cause.as_str()), (AttemptState::SentBack, "conflict"));
    let reason = w.ctx.store.gate_reason(&task).await.unwrap().unwrap();
    assert!(reason.contains("conflicts in: app.py"), "{reason}");
    let task_row = w.ctx.store.task(&task).await.unwrap().unwrap();
    assert_eq!(task_row.data.send_backs, 1, "the stale conflict did not count as a send-back");
    let noted: Value = serde_json::from_str(&w.ctx.store.meta("crowded.demo").await.unwrap().unwrap()).unwrap();
    let clashes = noted["app.py"]["clashes"].as_array().unwrap();
    assert_eq!((clashes.len(), clashes[0][1].as_str()), (1, Some(task.as_str())), "nor against the file: {noted}");
}

#[tokio::test]
async fn parallel_task_branch_changed_supersedes_the_attempt() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (task, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the attempt check running", || async { w.fake.hold_waiting() >= 1 }).await;
    let old_head = w.bare.rev(&format!("refs/heads/task/{task}"));
    let new_head = w.bare.commit_file(&format!("task/{task}"), &old_head, "a.txt", "forced move\n");
    w.fake.clear_hold();
    hold.permits.add_permits(1);
    wait_until("the task merged", || async { w.task_state(&task).await == TaskState::Merged }).await;
    let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
    let first = attempts.iter().find(|a| a.attempt_no == 0).unwrap();
    assert_eq!(first.state, AttemptState::Superseded);
    assert_eq!(first.cause, "task_branch_changed");
    let second = attempts.iter().find(|a| a.attempt_no == 1).unwrap();
    assert_eq!(second.state, AttemptState::Merged);
    assert_eq!(second.task_head_sha.as_deref(), Some(new_head.as_str()));
    assert!(w.bare.contains(&new_head, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
