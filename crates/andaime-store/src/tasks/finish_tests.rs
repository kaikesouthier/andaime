//! Only the owner ends a task, and only with files that are its own.

use super::*;
use crate::GateState;
use crate::tasks::PreflightState;
use crate::tasks::lease::LeasePatch;
use crate::tasks::testkit::{leased_task, task};
use crate::testing::store;

#[tokio::test]
async fn only_the_owner_of_a_running_task_finishes_it() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![task("a", &[]), task("b", &["a"])]).await.unwrap().unwrap();
    let done = TaskData { send_backs: 1, ..TaskData::default() };
    assert_eq!(
        s.finish_task(run, "T-001", "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
        FinishOutcome::NotYours,
        "ready"
    );
    s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap();
    assert_eq!(
        s.finish_task(run, "T-001", "builder-02", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
        FinishOutcome::NotYours
    );
    assert!(s.gate_next(run).await.unwrap().is_none(), "nothing entered the gate");
    assert_eq!(
        s.finish_task(run, "T-001", "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
        FinishOutcome::Done(Vec::new())
    );
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.state, t.data.send_backs), (TaskState::Gate, 1));
    assert_eq!(s.gate_next(run).await.unwrap().unwrap().task_id, "T-001");
    assert_eq!(
        s.finish_task(run, "T-001", "builder-01", &done, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
        FinishOutcome::NotYours,
        "once"
    );

    // A research task is merged at once, and frees its dependents.
    s.add_tasks(run, vec![task("r", &[]), task("after", &["r"])]).await.unwrap().unwrap();
    s.claim_task("T-003", "research-01", TaskData::default()).await.unwrap();
    let ready = s.finish_task(run, "T-003", "research-01", &done, FinishTo::Merged, LeasePolicy::Legacy).await.unwrap();
    assert_eq!(ready, FinishOutcome::Done(vec!["T-004".to_owned()]));
    assert_eq!(s.task("T-003").await.unwrap().unwrap().state, TaskState::Merged);
}

#[tokio::test]
async fn an_entry_checking_when_the_controller_stopped_comes_first() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![task("a", &[]), task("b", &[])]).await.unwrap().unwrap();
    let first = s.gate_enter(run, "T-001").await.unwrap();
    let second = s.gate_enter(run, "T-002").await.unwrap();
    s.gate_update(second, GateState::Checking, &[], "", None).await.unwrap();
    assert_eq!(s.gate_next(run).await.unwrap().unwrap().id, second);
    s.gate_update(second, GateState::SentBack, &[], "conflict", None).await.unwrap();
    assert_eq!(s.gate_next(run).await.unwrap().unwrap().id, first);
}

#[tokio::test]
async fn finish_keeps_a_lease_narrowed_while_the_commit_ran_and_refuses_outside_files() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![leased_task("a", "build", &["docs/**"], &[], &[])]).await.unwrap().unwrap();
    let claimed = TaskData { branch: "task/T-001".into(), files: vec!["docs/**".into()], ..TaskData::default() };
    assert!(s.claim_task("T-001", "builder-01", claimed).await.unwrap());
    s.narrow_lease(
        run,
        "T-001",
        0,
        &LeasePatch { files: Some(vec!["docs/a.md".into()]), ..Default::default() },
        LeasePolicy::Legacy,
    )
    .await
    .unwrap()
    .unwrap();
    // The stale finish snapshot still says docs/**; the stored narrowed lease wins.
    let stale = TaskData {
        branch: "task/T-001".into(),
        files: vec!["docs/**".into()],
        actual_files: vec!["docs/a.md".into()],
        ..TaskData::default()
    };
    assert_eq!(
        s.finish_task(run, "T-001", "builder-01", &stale, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
        FinishOutcome::Done(Vec::new())
    );
    let stored = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(
        (stored.data.files.clone(), stored.data.lease_rev, stored.data.actual_files.clone()),
        (vec!["docs/a.md".to_owned()], 1, vec!["docs/a.md".to_owned()])
    );

    // A serial commit outside the merged lease is refused inside the transaction.
    s.add_tasks(run, vec![leased_task("b", "build", &["src/**"], &[], &[])]).await.unwrap().unwrap();
    let claimed = TaskData { branch: "task/T-002".into(), files: vec!["src/**".into()], ..TaskData::default() };
    assert!(s.claim_task("T-002", "builder-01", claimed).await.unwrap());
    s.narrow_lease(
        run,
        "T-002",
        0,
        &LeasePatch { files: Some(vec!["src/a.rs".into()]), ..Default::default() },
        LeasePolicy::Legacy,
    )
    .await
    .unwrap()
    .unwrap();
    let outside = TaskData {
        branch: "task/T-002".into(),
        files: vec!["src/**".into()],
        actual_files: vec!["src/b.rs".into()],
        ..TaskData::default()
    };
    let err =
        s.finish_task(run, "T-002", "builder-01", &outside, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap_err();
    assert!(matches!(err, StoreError::LeaseOutside { ref files } if files == "src/b.rs"), "{err:?}");
    assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Running);
    let entries = s.gate_rows(run, 10).await.unwrap();
    assert!(entries.iter().all(|g| g.task_id != "T-002"), "no gate row for the refused finish");
}

#[tokio::test]
async fn finish_task_enforces_the_effective_serial_mode_under_the_legacy_policy() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![leased_task("a", "build", &["docs/**"], &["migrations/**"], &[])]).await.unwrap().unwrap();
    let claimed = TaskData {
        branch: "task/T-001".into(),
        files: vec!["docs/**".into()],
        exclusive: vec!["migrations/**".into()],
        lease_mode: LeaseMode::Optimistic,
        ..TaskData::default()
    };
    assert!(s.claim_task("T-001", "builder-01", claimed).await.unwrap());
    // A planner/overseer narrows files and releases the exclusive scope while the commit runs.
    s.narrow_lease(
        run,
        "T-001",
        0,
        &LeasePatch { files: Some(vec!["docs/a.md".into()]), exclusive: Some(vec![]), ..Default::default() },
        LeasePolicy::Legacy,
    )
    .await
    .unwrap()
    .unwrap();
    // The stale finish snapshot still carries the wide lease; the stored optimistic row is
    // serial under Legacy, so the merged narrowed lease rejects the outside files.
    let stale = TaskData {
        branch: "task/T-001".into(),
        files: vec!["docs/**".into()],
        exclusive: vec!["migrations/**".into()],
        lease_mode: LeaseMode::Optimistic,
        actual_files: vec!["docs/b.md".into(), "migrations/001.sql".into()],
        ..TaskData::default()
    };
    let err = s.finish_task(run, "T-001", "builder-01", &stale, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap_err();
    assert!(matches!(err, StoreError::LeaseOutside { ref files } if files == "docs/b.md, migrations/001.sql"));
    assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Running);
    assert!(s.gate_rows(run, 10).await.unwrap().is_empty());

    // Under the optimistic policy the same stored row is optimistic and enters the gate.
    let allowed = TaskData { actual_files: vec!["docs/b.md".into()], ..stale.clone() };
    assert_eq!(
        s.finish_task(run, "T-001", "builder-01", &allowed, FinishTo::Gate, LeasePolicy::Optimistic).await.unwrap(),
        FinishOutcome::Done(Vec::new())
    );
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(
        (t.state, t.data.files.clone(), t.data.exclusive.clone(), t.data.lease_mode),
        (TaskState::Gate, vec!["docs/a.md".to_owned()], Vec::new(), LeaseMode::Optimistic)
    );
}

#[tokio::test]
async fn record_preflight_only_updates_the_running_owner() {
    let (_d, s) = store().await;
    let run = s.current_run("demo").await.unwrap().id;
    s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
    let data = TaskData { result: Some(serde_json::json!({"summary":"keep"})), send_backs: 2, ..TaskData::default() };
    assert!(s.claim_task("T-001", "builder-01", data).await.unwrap());
    let pf = Preflight {
        state: PreflightState::Failed,
        detail: "check `unit` failed".into(),
        at: 5,
        ..Preflight::default()
    };
    assert!(!s.record_preflight("T-001", "builder-02", &pf).await.unwrap(), "another owner is refused");
    assert!(s.task("T-001").await.unwrap().unwrap().data.preflight.is_none());
    assert!(s.record_preflight("T-001", "builder-01", &pf).await.unwrap());
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(t.data.preflight, Some(pf.clone()));
    assert_eq!(t.data.result, Some(serde_json::json!({"summary":"keep"})), "other fields stay intact");
    assert_eq!(t.data.send_backs, 2);
    s.set_task_state("T-001", TaskState::Gate, None).await.unwrap();
    let later = Preflight { detail: "later".into(), ..pf.clone() };
    assert!(!s.record_preflight("T-001", "builder-01", &later).await.unwrap(), "a task in the gate is not updated");
    assert_eq!(s.task("T-001").await.unwrap().unwrap().data.preflight, Some(pf));
}
