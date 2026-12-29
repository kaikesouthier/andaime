//! Only what ended long ago is cleaned.

use crate::gate_attempts::AttemptTimings;
use crate::gate_attempts::testkit::{claim, fixture, new_task};
use crate::{NewTask, TaskData, TaskState, now_ms};

#[tokio::test]
async fn owned_commit_recognizes_only_landing_or_merged_attempts() {
    let (_d, s, _run, gate) = fixture().await;
    let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
    assert!(s.attempt_record_candidate(a.id, "base", "head", "commit", "tree").await.unwrap());
    assert!(!s.gate_owned_commit(a.run_id, "commit").await.unwrap(), "running is not landed");
    assert!(s.attempt_ready(a.id, &[], None, None, None, &AttemptTimings::default()).await.unwrap());
    assert!(!s.gate_owned_commit(a.run_id, "commit").await.unwrap(), "ready is not landed");
    assert!(s.attempt_landing(a.id).await.unwrap());
    assert!(s.gate_owned_commit(a.run_id, "commit").await.unwrap(), "landing is owned");
    assert!(s.attempt_back_to_ready(a.id).await.unwrap());
    assert!(s.attempt_landing(a.id).await.unwrap());
    assert!(
        s.gate_attempt_merged(a.id, gate, "T-001", &[], "commit", &TaskData::default(), None, None)
            .await
            .unwrap()
            .is_some()
    );
    assert!(s.gate_owned_commit(a.run_id, "commit").await.unwrap(), "merged is owned");
    assert!(!s.gate_owned_commit(a.run_id, "other").await.unwrap());
}

/// Research documents land in groups, without an attempt. The run moved main itself, so an
/// attempt that loses main to them lost it to a sibling.
#[tokio::test]
async fn owned_commit_recognizes_the_landing_of_research_documents() {
    let (_d, s, run, _gate) = fixture().await;
    let research = NewTask {
        key: "notes".into(),
        cluster: "build".into(),
        title: "notes".into(),
        kind: "research".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    };
    let id = s.add_tasks(run, vec![research]).await.unwrap().unwrap().remove(0);
    let data = TaskData { result: Some(serde_json::json!({"summary": "s"})), ..TaskData::default() };
    assert!(s.claim_task(&id, "researcher-01", data).await.unwrap());
    s.set_task_state(&id, TaskState::Gate, None).await.unwrap();
    assert!(!s.gate_owned_commit(run, "c0ffee").await.unwrap(), "it waits for its landing");
    assert!(s.research_landed(run, &id, "c0ffee").await.unwrap().is_some());
    assert!(s.gate_owned_commit(run, "c0ffee").await.unwrap());
    assert!(!s.gate_owned_commit(run, "other").await.unwrap());
    assert!(!s.gate_owned_commit(run + 1, "c0ffee").await.unwrap(), "another run's landing is not ours");
}

#[tokio::test]
async fn cleanup_lists_only_aged_terminal_rows_of_the_project_on_workers_and_marks_them() {
    let (_d, s, _run, gate) = fixture().await;
    let a = claim(&s, gate, 0, "w-01", "dir0", "b0", "fp").await.unwrap();
    let future = now_ms() + 60_000;
    let workers = ["w-01".to_owned()];
    assert!(
        s.gate_attempts_to_clean("p", &workers, &[], future, 8).await.unwrap().is_empty(),
        "active rows are never cleaned"
    );
    assert!(s.attempt_supersede(a.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    let ended = s.gate_attempt(a.id).await.unwrap().unwrap().ended_at.expect("ended_at set");
    assert!(
        s.gate_attempts_to_clean("p", &workers, &[], ended.saturating_sub(1), 8).await.unwrap().is_empty(),
        "not yet aged"
    );
    assert!(
        s.gate_attempts_to_clean("p", &["w-02".to_owned()], &[], ended, 8).await.unwrap().is_empty(),
        "rows on another worker do not fill the page"
    );
    assert!(
        s.gate_attempts_to_clean("p", &workers, &[a.id], ended, 8).await.unwrap().is_empty(),
        "a cooled-down row is excluded"
    );
    assert!(
        s.gate_attempts_to_clean("other", &workers, &[], ended, 8).await.unwrap().is_empty(),
        "another project's rows are not returned"
    );
    let aged = s.gate_attempts_to_clean("p", &workers, &[], future, 8).await.unwrap();
    assert_eq!(aged.iter().map(|r| r.id).collect::<Vec<_>>(), [a.id]);

    // A terminal row of an older run of the same project is drained too.
    let older = s.new_run("p").await.unwrap();
    let ids = s.add_tasks(older.id, vec![new_task("b")]).await.unwrap().unwrap();
    let gate2 = s.gate_enter(older.id, &ids[0]).await.unwrap();
    let b = claim(&s, gate2, 0, "w-01", "gate-attempts/p/older", "b-old", "fp").await.unwrap();
    assert!(s.attempt_supersede(b.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    let both = s.gate_attempts_to_clean("p", &workers, &[], future, 8).await.unwrap();
    assert_eq!(both.iter().map(|r| r.id).collect::<Vec<_>>(), [a.id, b.id], "across runs of the project");

    s.attempt_mark_dir_clean(a.id).await.unwrap();
    s.attempt_mark_dir_clean(b.id).await.unwrap();
    assert!(s.gate_attempts_to_clean("p", &workers, &[], future, 8).await.unwrap().is_empty());
}
