//! What becomes of a paused task.

use super::*;

#[tokio::test]
async fn paused_recovery_normalizes_requeues_and_requests_repair() {
    use crate::run::plan::{PlanKind, testkit::Kit};
    use andaime_store::{FailureClass, NewTask, TaskData, TaskState};
    let kit = Kit::new().await;
    let task = |title: &str, done_test: &str, files: &[&str]| NewTask {
        key: String::new(),
        cluster: "core".into(),
        title: title.into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            description: "Do it.".into(),
            done_test: done_test.into(),
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            ..TaskData::default()
        },
    };
    let ids = kit
        .ctx
        .store
        .add_tasks(
            kit.ctx.run_id,
            vec![
                task("Env task", "python -m unittest tests.test_a", &["src/a.py", "tests/test_a.py"]),
                task("Bad packet", "python -c \"print('ok')\"", &["src/b.py"]),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    kit.ctx
        .store
        .mark_task_failure(
            kit.ctx.run_id,
            &ids[0],
            "done_test_failed",
            "python: command not found",
            1,
            None,
            true,
            None,
        )
        .await
        .unwrap();
    kit.ctx
        .store
        .mark_task_failure(kit.ctx.run_id, &ids[1], "done_test_failed", "No module named pytest", 1, None, true, None)
        .await
        .unwrap();
    let limits = FlowLimits::default();
    let (tx, mut rx) = mpsc::channel(4);
    assert!(recover_paused(&kit.ctx, &limits, &tx).await);
    let repaired = kit.ctx.store.task(&ids[0]).await.unwrap().unwrap();
    assert_eq!(repaired.state, TaskState::Ready);
    assert_eq!(repaired.data.done_test, "python3 -m unittest tests.test_a");
    assert!(repaired.data.last_failure.is_none());
    let bad = kit.ctx.store.task(&ids[1]).await.unwrap().unwrap();
    assert_eq!(bad.state, TaskState::Paused);
    assert!(bad.data.repair_pending);
    assert_eq!(bad.data.auto_reissues, 1);
    let req = rx.try_recv().expect("a repair request was queued").request;
    assert_eq!(req.kind, PlanKind::Reissue { targets: vec![ids[1].clone()] });
    let events = kit.ctx.store.recent_events(20).await.unwrap();
    assert!(events.iter().any(|e| e.subject == ids[0] && e.title.contains("repaired automatically")), "{events:?}");
    assert!(events.iter().any(|e| e.title == format!("The feeder asked to repair {}", ids[1])), "{events:?}");
    // The repair-pending task is skipped by the next recovery scan.
    assert!(recover_paused(&kit.ctx, &limits, &tx).await);
    assert!(rx.try_recv().is_err(), "no duplicate repair request for a pending task");
    assert_eq!(
        kit.ctx.store.task(&ids[1]).await.unwrap().unwrap().data.last_failure.as_ref().map(|f| f.class),
        Some(FailureClass::Environment)
    );
}

/// A task the gate held for a bounded non-task fault keeps its pause and counters across a
/// feeder recovery pass; an ordinary transient pause in the same run still recovers.
#[tokio::test]
async fn gate_held_task_stays_paused_while_transient_pauses_recover() {
    use crate::run::plan::testkit::Kit;
    use andaime_store::{AttemptCarry, AttemptState, FailureClass, NewTask, TaskData, TaskState};
    let kit = Kit::new().await;
    let store = &kit.ctx.store;
    let run = kit.ctx.run_id;
    let task = |title: &str, done_test: &str, files: &[&str]| NewTask {
        key: String::new(),
        cluster: "core".into(),
        title: title.into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            description: "Do it.".into(),
            done_test: done_test.into(),
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            ..TaskData::default()
        },
    };
    let ids = store
        .add_tasks(
            run,
            vec![
                task("Held at gate", "python3 -m unittest tests.test_a", &["src/a.py", "tests/test_a.py"]),
                task("Transient", "pytest", &["src/b.py", "tests/test_b.py"]),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    let (held_id, transient_id) = (&ids[0], &ids[1]);
    let data = store.task(held_id).await.unwrap().unwrap().data;
    assert!(store.claim_task(held_id, "builder-01", data.clone()).await.unwrap());
    let gate = store.gate_enter(run, held_id).await.unwrap();
    let attempt = store
        .claim_gate_attempt(gate, 0, 0, "w-01", "gate-attempts/demo/a", "gate/T-001", "fp", "", AttemptCarry::default())
        .await
        .unwrap()
        .unwrap();
    let row = store
        .attempt_supersede(attempt.id, "worker_gone", "the gate worker went away", 0, 0, 5)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, AttemptState::Superseded);
    let held_data = TaskData { send_backs: 2, conflict_send_backs: 1, auto_reissues: 1, ..data };
    assert!(
        store
            .gate_hold_entry(
                gate,
                held_id,
                "worker_gone",
                "The merge gate could not check T-001 5 times in a row",
                Some(row.id),
                &held_data,
            )
            .await
            .unwrap()
    );
    store
        .mark_task_failure(run, transient_id, "done_test_failed", "assertion failed", 1, None, true, None)
        .await
        .unwrap();
    // Eligible immediately, so only the gate hold's own state keeps it from being requeued.
    let limits = FlowLimits { paused_repair_after_ms: 0, max_reissues_per_lineage: 5, ..FlowLimits::default() };
    let (tx, mut rx) = mpsc::channel(4);
    assert!(recover_paused(&kit.ctx, &limits, &tx).await);
    assert!(rx.try_recv().is_err(), "the held gate task asks the planner for nothing");
    let held = store.task(held_id).await.unwrap().unwrap();
    assert_eq!(held.state, TaskState::Paused, "the gate-held task stays paused");
    assert_eq!((held.data.send_backs, held.data.conflict_send_backs, held.data.auto_reissues), (2, 1, 1));
    assert!(held.data.recovery_escalated);
    assert!(held.data.paused_at.is_some());
    let failure = held.data.last_failure.clone().expect("the real failure is recorded");
    assert_eq!(
        (failure.class, failure.cause.as_str(), failure.attempt_id),
        (FailureClass::WorkerInfra, "worker_gone", Some(row.id))
    );
    assert_eq!(held.data.held_for, vec![failure]);
    assert_eq!(held.owner.as_deref(), Some("builder-01"), "the hold keeps its owner");
    assert!(store.claim_rows(run).await.unwrap().is_empty(), "no claim is active");
    let transient = store.task(transient_id).await.unwrap().unwrap();
    assert_eq!(transient.state, TaskState::Ready, "the ordinary pause recovered");
    assert_eq!(transient.data.auto_reissues, 1);
}
