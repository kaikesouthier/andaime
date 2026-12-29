//! An end is written whole and once, and only by the active attempt.

use super::*;
use crate::GateState;
use crate::gate_attempts::testkit::{claim, fixture, new_task};
use crate::gate_attempts::{AttemptState, AttemptTimings};

#[tokio::test]
async fn strict_merged_is_one_transaction_guarded_and_idempotent() {
    let (_d, s, run, gate) = fixture().await;
    let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
    assert!(s.attempt_record_candidate(a.id, "base", "head", "commit", "tree").await.unwrap());
    let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
    let tests = TestCounts { passed: 5, failed: 0 };
    let sample = TestCounts { passed: 7, failed: 0 };
    let main = MainTest {
        commit: "commit".into(),
        passed: true,
        tests: Some(sample),
        detail: String::new(),
        at: 1,
        env: String::new(),
    };
    assert!(
        s.attempt_ready(a.id, &checks, Some(tests), Some(sample), Some(&main), &AttemptTimings::default())
            .await
            .unwrap()
    );
    let data = TaskData { tests: Some(tests), ..TaskData::default() };
    let ready = s
        .gate_attempt_merged(a.id, gate, "T-001", &checks, "commit", &data, Some(sample), Some(&main))
        .await
        .unwrap()
        .expect("merged");
    assert!(ready.is_empty());
    assert_eq!(s.gate_attempt(a.id).await.unwrap().unwrap().state, AttemptState::Merged);
    let row = s.gate_row(gate).await.unwrap().unwrap();
    assert_eq!((row.state, row.commit_sha.as_deref()), (GateState::Merged, Some("commit")));
    let task = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((task.state, task.data.tests), (TaskState::Merged, Some(tests)));
    assert_eq!(s.main_test(run).await.unwrap(), Some(main.clone()));
    assert_eq!(s.test_samples(run).await.unwrap().len(), 1);
    // An idempotent retry adds nothing.
    let again = s
        .gate_attempt_merged(a.id, gate, "T-001", &checks, "commit", &data, Some(sample), Some(&main))
        .await
        .unwrap()
        .expect("idempotent");
    assert!(again.is_empty());
    assert_eq!(s.test_samples(run).await.unwrap().len(), 1, "no second sample");
}

#[tokio::test]
async fn strict_merged_refuses_when_task_or_gate_moved_and_writes_nothing() {
    let (_d, s, run, gate) = fixture().await;
    let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
    assert!(s.attempt_record_candidate(a.id, "base", "head", "commit", "tree").await.unwrap());
    let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
    let sample = TestCounts { passed: 1, failed: 0 };
    let main = MainTest {
        commit: "commit".into(),
        passed: true,
        tests: Some(sample),
        detail: String::new(),
        at: 1,
        env: String::new(),
    };
    assert!(s.attempt_ready(a.id, &checks, None, Some(sample), Some(&main), &AttemptTimings::default()).await.unwrap());
    s.set_task_state("T-001", TaskState::Ready, None).await.unwrap();
    let data = TaskData::default();
    assert!(
        s.gate_attempt_merged(a.id, gate, "T-001", &checks, "commit", &data, Some(sample), Some(&main))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(s.gate_attempt(a.id).await.unwrap().unwrap().state, AttemptState::Ready, "rolled back");
    assert_eq!(s.gate_row(gate).await.unwrap().unwrap().state, GateState::Checking);
    assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Ready, "task not overwritten");
    assert!(s.test_samples(run).await.unwrap().is_empty());
    assert_eq!(s.main_test(run).await.unwrap(), None);
}

#[tokio::test]
async fn unmerged_environment_cause_records_the_typed_class_in_task_data() {
    let (_d, s, _run, gate) = fixture().await;
    let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
    let data = TaskData::default();
    assert!(
        s.gate_attempt_unmerged(
            a.id,
            gate,
            "T-001",
            AttemptEnd::SentBack,
            None,
            "env_command_not_found",
            "python: command not found",
            &data,
        )
        .await
        .unwrap()
    );
    let task = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::SentBack, 0), "not charged by the store helper caller");
    assert_eq!(
        s.gate_failure_of_task("T-001").await.unwrap(),
        Some(("environment".into(), "env_command_not_found".into()))
    );
    assert_eq!(s.gate_failure_of_task("T-404").await.unwrap(), None, "unknown task has no typed failure");
}

#[tokio::test]
async fn strict_unmerged_is_guarded_and_writes_gate_reason() {
    let (_d, s, run, gate) = fixture().await;
    let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
    let checks = vec![GateCheck { name: "build".into(), state: "fail".into(), ..GateCheck::default() }];
    let data = TaskData { send_backs: 1, ..TaskData::default() };
    assert!(
        s.gate_attempt_unmerged(
            a.id,
            gate,
            "T-001",
            AttemptEnd::SentBack,
            Some(&checks),
            "check",
            "the build failed",
            &data
        )
        .await
        .unwrap()
    );
    let row = s.gate_row(gate).await.unwrap().unwrap();
    assert_eq!((row.state, row.reason.as_str(), &row.checks), (GateState::SentBack, "the build failed", &checks));
    let attempt = s.gate_attempt(a.id).await.unwrap().unwrap();
    assert_eq!(
        (attempt.state, attempt.cause.as_str(), attempt.reason.as_str()),
        (AttemptState::SentBack, "check", "the build failed")
    );
    assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::SentBack);
    let raw: String =
        s.db.read(move |c| {
            crate::query::query_one(c, "SELECT data FROM tasks WHERE id = 'T-001'", [], |r| r.get(0), "read task data")?
                .ok_or(StoreError::Refused("missing task"))
        })
        .await
        .unwrap();
    let value: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(value.get("gate_reason").and_then(Value::as_str), Some("the build failed"));
    assert_eq!(value.get("send_backs").and_then(Value::as_u64), Some(1));
    assert_eq!(value.get("gate_cause").and_then(Value::as_str), Some("check"));
    assert_eq!(value.get("gate_failure_class").and_then(Value::as_str), Some("task_code"));
    assert_eq!(s.gate_failure_of_task("T-001").await.unwrap(), Some(("task_code".into(), "check".into())));

    // A superseded attempt can never write books.
    let gate2 = s.gate_enter(run, "T-002").await.unwrap();
    let b = claim(&s, gate2, 0, "w-01", "d", "b", "fp").await.unwrap();
    assert!(s.attempt_supersede(b.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    assert!(
        !s.gate_attempt_unmerged(
            b.id,
            gate2,
            "T-002",
            AttemptEnd::SentBack,
            None,
            "check",
            "late",
            &TaskData::default()
        )
        .await
        .unwrap()
    );
    assert_eq!(s.gate_row(gate2).await.unwrap().unwrap().state, GateState::Checking);
    assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Gate);

    // A task that moved is not overwritten.
    let gate3 = {
        s.add_tasks(run, vec![new_task("c")]).await.unwrap().unwrap();
        s.gate_enter(run, "T-003").await.unwrap()
    };
    let c = claim(&s, gate3, 1, "w-01", "d", "b", "fp").await.unwrap();
    // An attempt of another entry cannot write books for this gate id.
    assert!(
        !s.gate_attempt_unmerged(
            c.id,
            gate2,
            "T-002",
            AttemptEnd::SentBack,
            None,
            "check",
            "wrong gate",
            &TaskData::default()
        )
        .await
        .unwrap()
    );
    assert_eq!(s.gate_attempt(c.id).await.unwrap().unwrap().state, AttemptState::Running);
    assert_eq!(
        (s.gate_row(gate2).await.unwrap().unwrap().state, s.task("T-002").await.unwrap().unwrap().state),
        (GateState::Checking, TaskState::Gate)
    );
    s.set_task_state("T-003", TaskState::Ready, None).await.unwrap();
    assert!(
        !s.gate_attempt_unmerged(
            c.id,
            gate3,
            "T-003",
            AttemptEnd::Held,
            None,
            "audit_no_verdict",
            "held",
            &TaskData::default()
        )
        .await
        .unwrap()
    );
    assert_eq!(s.gate_attempt(c.id).await.unwrap().unwrap().state, AttemptState::Running);
    assert_eq!(s.gate_row(gate3).await.unwrap().unwrap().state, GateState::Checking);
    assert_eq!(s.task("T-003").await.unwrap().unwrap().state, TaskState::Ready);
}

#[tokio::test]
async fn hold_entry_is_conditional_and_records_the_reason() {
    let (_d, s, _run, gate) = fixture().await;
    assert!(
        !s.gate_hold_entry(gate, "T-002", "wrong task", &TaskData::default()).await.unwrap(),
        "a hold cannot name another task of the entry"
    );
    assert!(s.gate_hold_entry(gate, "T-001", "too many failures", &TaskData::default()).await.unwrap());
    assert_eq!(s.gate_row(gate).await.unwrap().unwrap().reason, "too many failures");
    let task = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Paused);
    assert!(!s.gate_hold_entry(gate, "T-001", "again", &TaskData::default()).await.unwrap());
}

#[tokio::test]
async fn legacy_recovered_merge_records_a_synthetic_attempt_and_books() {
    let (_d, s, run, gate) = fixture().await;
    assert!(
        s.gate_attempt_legacy_merged(
            gate,
            "T-001",
            2,
            "gate/p",
            "gate/T-001.1.2.old",
            "commit",
            &[],
            &TaskData::default(),
            None,
            None
        )
        .await
        .unwrap()
        .is_some()
    );
    let row = s.gate_row(gate).await.unwrap().unwrap();
    assert_eq!((row.state, row.commit_sha.as_deref()), (GateState::Merged, Some("commit")));
    assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);
    let attempts = s.gate_attempts(gate).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!((attempts[0].attempt_no, attempts[0].state, attempts[0].dir_clean), (2, AttemptState::Merged, true));
    assert!(attempts[0].reason.contains("recovered legacy landing"));
    assert!(
        s.gate_attempt_legacy_merged(gate, "T-001", 2, "gate/p", "b", "commit", &[], &TaskData::default(), None, None)
            .await
            .unwrap()
            .is_none()
    );
    // A legacy merge writes no new verdict when the caller passes none.
    assert_eq!(s.main_test(run).await.unwrap(), None);
}
