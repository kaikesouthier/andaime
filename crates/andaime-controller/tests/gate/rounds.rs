//! An entry on its way through the gate, over restarts and as main moves.

use crate::models::approve_after_reading;
use crate::world::world;
use andaime_controller::run::RunEvent;
use andaime_controller::run::gate::{ExecCall, GateExec, Step, run_gate_with};
use andaime_core::{Usage, UsageRole};
use andaime_store::{GateState, NewTask, TaskData, TaskState, TestCounts};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn a_task_that_passes_everything_is_merged_and_frees_its_dependents() {
    let mut w = world(Some(approve_after_reading()), 3).await;
    let before = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);

    let main = w.main();
    assert_ne!(main, before);
    assert!(w.bare.contains(&w.task_commit, &main), "main holds the task's work");
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.tests), (TaskState::Merged, Some(TestCounts { passed: 5, failed: 0 })));
    assert_eq!(w.task("T-002").await.state, TaskState::Ready);
    let entry = w.entry().await;
    assert_eq!((entry.state, entry.commit_sha.as_deref()), (GateState::Merged, Some(main.as_str())));
    let checks: Vec<(&str, &str)> = entry.checks.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect();
    assert_eq!(checks, [("build", "pass"), ("lint", "pass"), ("done-test", "pass"), ("audit", "pass")]);
    assert_eq!(entry.checks[2].detail, "5 passed, 0 failed");
    let steps = w.fake.steps();
    assert_eq!(steps.first().map(String::as_str), Some("merge"));
    assert_eq!(steps.get(1).map(String::as_str), Some("check2"), "the task done-test runs before configured checks");
    assert_eq!(steps.get(2).map(String::as_str), Some("diff"), "the diff is computed before the audit starts");
    let at = |needle: &str| steps.iter().position(|s| s == needle).unwrap_or(usize::MAX);
    assert!(at("check2") < at("check0") && at("check0") < at("check1"), "{steps:?}");
    assert!(at("audit1.pwd") < usize::MAX, "the audit ran alongside the configured checks: {steps:?}");
    let read = w.fake.ran.lock().unwrap().iter().find(|c| c.tool == "read").cloned().unwrap();
    let cwd = read.cwd.as_deref().unwrap_or_default();
    assert!(cwd.starts_with("gate-attempts/demo/"), "the audit reads the attempt's checkout: {cwd}");
    assert!(cwd.contains(&format!("/{}.0.", w.gate_id)), "{cwd}");
    assert!(read.id.starts_with(&w.id(0, "audit1.")), "{}", read.id);
    assert!(!w.has_branch("task/T-001"), "the task branch is gone");
    let answer = Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() };
    assert_eq!(
        *w.models.used.lock().unwrap(),
        [(UsageRole::Audit, answer); 2],
        "each of the audit's two answers counts once, as reported, as the audit's"
    );
    let seen = w.seen();
    assert!(seen.contains(&RunEvent::Task { id: "T-001".into() }));
    assert!(seen.contains(&RunEvent::Task { id: "T-002".into() }));
    assert!(seen.contains(&RunEvent::Gate));
    assert_eq!(w.ctx.store.gate_progress(w.gate_id).await.unwrap(), None);
    assert!(w.ctx.store.active_gate_attempt_for(w.gate_id).await.unwrap().is_none());
    let attempts = w.ctx.store.gate_attempts(w.gate_id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!((attempts[0].attempt_no, attempts[0].state), (0, andaime_store::AttemptState::Merged));
    assert_eq!(w.gate().step().await.unwrap(), Step::Idle);
}

#[tokio::test]
async fn when_main_moves_during_the_checks_the_gate_merges_again() {
    let w = world(None, 3).await;
    w.fake.move_main.store(true, Ordering::SeqCst);
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let ran = w.fake.ran();
    assert!(ran.contains(&w.id(0, "merge")) && ran.contains(&w.id(1, "merge")), "{ran:?}");
    let main = w.main();
    assert!(w.bare.contains(&w.task_commit, &main));
    assert!(w.bare.git(&["log", "--format=%s", &main]).contains("someone else's merge"), "nothing is lost");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    let audit = w.entry().await.checks.into_iter().last().unwrap();
    assert_eq!(audit.state, "skipped", "no audit model: merged on its checks alone");
    assert_eq!(w.bare.git(&["branch", "--list", "gate/*"]), "", "both rounds' gate branches are gone");
}

#[tokio::test]
async fn a_restart_asks_for_the_same_execs_and_runs_none_twice() {
    let w = world(None, 3).await;
    let gate_branch = format!("gate/T-001.{}.0.before", w.gate_id);
    let dir = format!("gate-attempts/demo/{}.0.before", w.gate_id);
    let task = w.task("T-001").await;
    let fp = andaime_controller::run::repo::plan_fingerprint(&w.ctx.settings, &task);
    assert!(
        w.ctx
            .store
            .claim_gate_attempt(
                w.gate_id,
                0,
                0,
                "w-01",
                &dir,
                &gate_branch,
                &fp,
                "",
                andaime_store::AttemptCarry::default()
            )
            .await
            .unwrap()
            .is_some()
    );
    let merge = ExecCall {
        worker: "w-01".into(),
        id: w.id(0, "merge"),
        tool: "repo".into(),
        input: json!({"action": "merge", "project": "demo", "dir": dir, "branch": "task/T-001", "into": "main",
                      "gate_branch": gate_branch, "message": "Merge task/T-001: task a"}),
        cwd: None,
        timeout: Duration::from_secs(1),
    };
    w.fake.exec(merge, &CancellationToken::new()).await.unwrap();
    w.fake.ran.lock().unwrap().clear();

    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(
        w.fake.steps(),
        ["check2", "diff", "check0", "check1"],
        "the merge was answered, not run again; the done-test runs first"
    );
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert!(!w.has_branch(&gate_branch), "the round's gate branch is gone");
}

#[tokio::test]
async fn a_restart_after_main_moved_only_writes_the_books() {
    let w = world(None, 3).await;
    let (_, commit) = w.bare.merge("task/T-001", "gate/T-001.x");
    w.bare.git(&["update-ref", "refs/heads/main", &commit]);
    w.ctx.store.gate_update(w.gate_id, GateState::Checking, &[], "", Some(&commit)).await.unwrap();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert!(w.fake.ran().is_empty(), "nothing ran again");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert_eq!(w.task("T-002").await.state, TaskState::Ready);
}

#[tokio::test]
async fn without_a_gate_worker_the_entry_waits() {
    let w = world(None, 3).await;
    *w.fake.workers.lock().unwrap() = vec!["controller-box".into()];
    assert!(matches!(w.gate().step().await.unwrap(), Step::Wait(_)));
    assert!(w.fake.ran().is_empty());
    assert_eq!(w.task("T-001").await.state, TaskState::Gate);
}

#[tokio::test]
async fn the_gate_loop_merges_what_enters_and_stops_on_shutdown() {
    let mut w = world(None, 3).await;
    let ctx = w.ctx.clone();
    let exec = Arc::clone(&w.fake) as Arc<dyn GateExec>;
    let gate = tokio::spawn(run_gate_with(ctx, exec));
    // The entry from the setup is merged at once.
    let merged = async {
        loop {
            if let Ok(RunEvent::Task { id }) = w.events.recv().await
                && id == "T-001"
            {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), merged).await.expect("T-001 was not merged");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    w.ctx.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(60), gate).await.expect("the gate did not stop").unwrap();
}

#[tokio::test]
async fn a_draining_worker_is_left_at_once_for_another_worker() {
    let w = world(None, 3).await;
    *w.fake.workers.lock().unwrap() = vec!["controller-box".into(), "w-01".into(), "w-02".into()];
    // The gate's preferred worker starts draining: this merge is the last call it takes.
    *w.fake.drain_on.lock().unwrap() = Some(("merge".into(), "w-01".into()));
    let before = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done, "the entry did not wait for the drain");
    assert_ne!(w.main(), before);
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    let ran = w.fake.ran.lock().unwrap().clone();
    let on_first: Vec<&ExecCall> = ran.iter().filter(|c| c.worker == "w-01").collect();
    assert_eq!(on_first.len(), 1, "no new call went to the draining worker");
    assert!(on_first[0].id.contains(".0.merge"), "{}", on_first[0].id);
    assert!(ran.iter().any(|c| c.worker == "w-02" && c.id.contains(".1.merge")), "the next round merged on w-02");
    assert!(ran.iter().filter(|c| c.worker == "w-02").count() >= 5, "the checks, diff and audit ran on w-02");
    assert!(ran.iter().all(|c| c.worker != "controller-box"));
}

/// The merge gate works queued entries by task priority, then by how many ready tasks their
/// lease blocks, then by age. A queued entry that holds up ready work merges sooner, freeing
/// the lease for builders instead of waiting behind older unrelated entries.
#[tokio::test]
async fn the_gate_merges_priority_and_lease_blocking_entries_before_older_ones() {
    let w = world(None, 3).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done, "T-001 merges first");
    let main = w.main();
    let new = |key: &str, priority: &str, files: &[&str]| NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: key.into(),
        kind: "build".into(),
        priority: priority.into(),
        deps: Vec::new(),
        data: TaskData {
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            done_test: "cargo test".into(),
            ..TaskData::default()
        },
    };
    let ids = w
        .ctx
        .store
        .add_tasks(
            w.ctx.run_id,
            vec![
                new("prio", "path", &["src/x.rs"]),
                new("older", "normal", &["docs/other.md"]),
                new("holder", "normal", &["docs/guides/README.md"]),
                new("wait1", "normal", &["docs/guides/README.md"]),
                new("wait2", "normal", &["docs/guides/README.md"]),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids, ["T-003", "T-004", "T-005", "T-006", "T-007"]);
    // T-003 (path), T-004 (older normal) and T-005 (newer normal, holds the shared lease).
    for (id, files) in [
        ("T-003", vec!["src/x.rs".to_owned()]),
        ("T-004", vec!["docs/other.md".to_owned()]),
        ("T-005", vec!["docs/guides/README.md".to_owned()]),
    ] {
        w.bare.commit_on(&format!("task/{id}"), &main, "work");
        let data =
            TaskData { branch: format!("task/{id}"), done_test: "cargo test".into(), files, ..TaskData::default() };
        assert!(w.ctx.store.claim_task(id, "builder-01", data).await.unwrap());
        w.ctx.store.gate_enter(w.ctx.run_id, id).await.unwrap();
    }
    // T-003 has the higher priority.
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-003").await.state, TaskState::Merged);
    // Now T-005 is newer than T-004, but it blocks T-002, T-006 and T-007; T-004 blocks only
    // T-002 (whose empty lease overlaps everything). The blocking holder goes first.
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-005").await.state, TaskState::Merged, "the blocking holder merged before older T-004");
    assert_eq!(w.task("T-004").await.state, TaskState::Gate);
}
