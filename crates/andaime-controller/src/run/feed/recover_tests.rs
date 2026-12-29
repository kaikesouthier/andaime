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
