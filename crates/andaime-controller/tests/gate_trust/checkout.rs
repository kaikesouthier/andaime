//! The checkout is the merge commit before a check runs, and a worker that started again answers nothing of before.

use crate::worker::worker;
use crate::world::{World, world};
use andaime_controller::run::RunCtx;
use andaime_controller::run::gate::settle::Settle;
use andaime_controller::run::gate::{ExecCall, Gate, GateExec, HOLD_AFTER, Step};
use andaime_store::{GateState, TaskState};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn gate_verifies_the_checkout_before_running_checks() {
    let w = world(None, None, Some(worker("boot-a", true)), false).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let steps = w.steps();
    assert_eq!(
        &steps[..3],
        ["merge", "verify", "check1"],
        "the task done-test (check1) runs first after the checkout is verified: {steps:?}"
    );
    assert_eq!(w.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);
    assert!(w.bare.contains(&w.task_commit, &w.main()));
    let commit = w.main();
    let tree = w.ctx.repos.tree("demo", &commit).await.unwrap();
    let merge = w.ran().into_iter().find(|c| c.id.ends_with(".0.merge")).expect("merge ran");
    let dir = merge.input["dir"].as_str().expect("merge names its checkout").to_owned();
    let verify = w.ran().into_iter().find(|c| c.id.contains(".0.verify")).expect("verify ran");
    assert_eq!(
        verify.input,
        json!({"action": "verify_checkout", "dir": dir, "commit": commit, "tree": tree}),
        "the verify step checks the attempt's own checkout"
    );
    assert!(verify.id.contains(".0.verify.e"), "the verify exec id carries the env tag: {}", verify.id);
    let check = w.ran().into_iter().find(|c| c.id.contains(".0.check0-")).expect("check0 ran");
    assert!(check.id.contains(".e"), "a worker with a boot id gets an env-tagged exec id: {}", check.id);
    assert_eq!(check.cwd.as_deref(), Some(dir.as_str()), "checks run in the attempt's checkout");
}

#[tokio::test]
async fn a_checkout_that_is_not_the_verified_tree_never_runs_a_check() {
    let w = world(None, None, Some(worker("boot-a", true)), false).await;
    w.fake.wrong_verify_tree.store(true, Ordering::SeqCst);
    let before = w.main();
    let mut gate = w.gate();
    for _ in 1..HOLD_AFTER {
        let step = gate.step().await.unwrap();
        assert!(matches!(step, Step::Wait(_)), "{step:?}");
    }
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the last try");
    assert_eq!(w.main(), before, "main never moved");
    let task = w.ctx.store.task("T-001").await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::Paused, 0), "held, never charged to the task");
    let entry = w.ctx.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    assert_eq!(entry.state, GateState::SentBack, "the held entry is closed");
    let attempts = w.ctx.store.gate_attempts(entry.id).await.unwrap();
    let last = attempts.iter().max_by_key(|a| a.attempt_no).expect("an attempt");
    assert_eq!((last.cause.as_str(), last.failures), ("infra", HOLD_AFTER));
    assert!(!w.ran().iter().any(|c| c.tool == "shell"), "no check ran: {:?}", w.steps());
}

#[tokio::test]
async fn legacy_worker_without_verify_checkout_skips_the_verify_step() {
    let w = world(None, None, None, false).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let steps = w.steps();
    assert!(!steps.iter().any(|s| s == "verify"), "{steps:?}");
    assert_eq!(steps[0], "merge");
    let check = w.ran().into_iter().find(|c| c.id.contains(".0.check0-")).expect("check0 ran");
    assert_eq!(
        check.id,
        format!("gate.T-001.{}.0.check0-{}", w.gate_id, andaime_controller::run::repo::fingerprint("cargo build"))
    );
}

async fn stopped_after_first_check(boot_id: &str) -> (World, String) {
    let w = world(None, None, Some(worker(boot_id, true)), false).await;
    *w.fake.stop_on_command.lock().unwrap() = Some(("cargo build".into(), w.ctx.shutdown.clone()));
    assert_eq!(w.gate().step().await.unwrap(), Step::Stopped, "stopped after the first check ran");
    let id = w
        .ran()
        .into_iter()
        .find(|c| c.tool == "shell" && c.input["command"] == "cargo build")
        .expect("the first check ran")
        .id;
    (w, id)
}

#[tokio::test]
async fn worker_reboot_changes_exec_id_so_journal_cannot_answer_old_pass() {
    // Same boot and same journal: the restart is answered by the worker's journal, not re-run.
    let (w, first_id) = stopped_after_first_check("boot-a").await;
    let ctx = RunCtx { shutdown: CancellationToken::new(), ..w.ctx.clone() };
    let mut gate = Gate::new(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let check0 = |w: &World| -> Vec<String> {
        w.ran().into_iter().filter(|c| c.tool == "shell" && c.input["command"] == "cargo build").map(|c| c.id).collect()
    };
    assert_eq!(
        check0(&w).as_slice(),
        std::slice::from_ref(&first_id),
        "the journal answered check0; it did not run twice"
    );
    assert_eq!(w.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);

    // New boot: a fresh env tag makes a new exec id, so the old pass cannot be answered again.
    let (w, first_id) = stopped_after_first_check("boot-a").await;
    *w.fake.worker.lock().unwrap() = Some(worker("boot-b", true));
    let ctx = RunCtx { shutdown: CancellationToken::new(), ..w.ctx.clone() };
    let mut gate = Gate::new(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let ids = check0(&w);
    assert_eq!(ids.len(), 2, "check0 ran again under a new exec id: {ids:?}");
    assert_eq!(ids[0], first_id, "the first run kept its boot-a id");
    assert_ne!(ids[1], first_id, "the restart under boot-b got a new id");
    assert!(ids[0].contains(".e") && ids[1].contains(".e"), "{ids:?}");
    assert_eq!(w.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);
}

async fn settle_ids_for_boot(boot_id: &str) -> (String, String) {
    let w = world(None, Some("pytest -q"), Some(worker(boot_id, true)), true).await;
    let mut gate = w.gate();
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    let ran = w.ran();
    let checkout = ran
        .iter()
        .find(|c| c.tool == "repo" && c.input["action"] == "merge")
        .expect("the check of main's checkout ran")
        .id
        .clone();
    let test = ran
        .iter()
        .find(|c| c.tool == "shell" && c.input["command"] == "pytest -q")
        .expect("the check of main's done-test ran")
        .id
        .clone();
    (checkout, test)
}

#[tokio::test]
async fn settle_env_tag_changes_with_worker_boot() {
    let (ca, ta) = settle_ids_for_boot("boot-a").await;
    let (cb, tb) = settle_ids_for_boot("boot-b").await;
    assert_ne!(ta, tb, "a restart changes the settle check's exec id");
    assert_ne!(ca, cb, "a restart changes the settle checkout's exec id too");
    for id in [&ta, &tb] {
        assert!(id.starts_with("settle.1.") && id.contains(".project-test-"), "{id}");
        assert!(id.contains(".e"), "{id}");
    }
    for id in [&ca, &cb] {
        assert!(id.starts_with("settle.1.") && id.contains(".checkout.e"), "{id}");
    }
}

/// P1-3: a worker reboot between a persisted attempt and its resume changes the env tag, so the
/// verify proof (and everything else of the attempt) cannot be journal-replayed: a new attempt
/// re-merges and re-verifies under new exec ids.
#[tokio::test]
async fn worker_reboot_within_a_persisted_attempt_re_runs_verify() {
    let (w, _first_check) = stopped_after_first_check("boot-a").await;
    let main_verify = |c: &&ExecCall| {
        c.tool == "repo"
            && c.input["action"] == "verify_checkout"
            && c.input["dir"].as_str().is_some_and(|d| d.starts_with("gate-attempts/"))
    };
    let first = w.ran().iter().find(main_verify).cloned().expect("verify ran before the reboot");
    assert!(first.id.contains(".verify.e"), "{}", first.id);
    *w.fake.worker.lock().unwrap() = Some(worker("boot-b", true));
    let ctx = RunCtx { shutdown: CancellationToken::new(), ..w.ctx.clone() };
    let mut gate = Gate::new(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let verifies: Vec<String> = w.ran().iter().filter(main_verify).map(|c| c.id.clone()).collect();
    assert_eq!(verifies.len(), 2, "verify ran again under the new attempt and boot: {verifies:?}");
    assert_ne!(verifies[0], verifies[1]);
    assert!(verifies.iter().all(|id| id.contains(".verify.e")), "{verifies:?}");
    assert_eq!(w.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);
}
