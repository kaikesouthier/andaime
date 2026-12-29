//! All land or none.

use super::*;
use crate::gate_batches::testkit::{fixture, make_batch, pass_check, ready_attempt};
use crate::gate_batches::{BatchState, BatchTimings};
use crate::{AttemptState, GateState, NewTask, TaskData, TaskState};

#[tokio::test]
async fn gate_batch_merged_marks_all_entries_atomically_and_is_idempotent() {
    let (_d, s, run, gates) = fixture(2).await;
    let a = ready_attempt(
        &s,
        gates[0],
        "T-001",
        0,
        "w-01",
        "base",
        "h1",
        "m1",
        "tree1",
        &[pass_check("build")],
        Some(TestCounts { passed: 3, failed: 0 }),
        1,
    )
    .await;
    let b =
        ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "tree2", &[pass_check("build")], None, 1)
            .await;
    // T-003 waits on T-001: it becomes ready when the batch lands.
    let dep = NewTask {
        key: "dep".into(),
        cluster: "build".into(),
        title: "dep".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: vec!["T-001".into()],
        data: TaskData::default(),
    };
    s.add_tasks(run, vec![dep]).await.unwrap().unwrap();
    let batch = make_batch(&s, run, &gates, &[a.clone(), b.clone()]).await;
    assert!(s.gate_batch_begin_step(batch.id, 0, "gate/b.x.0.a").await.unwrap());
    assert!(s.gate_batch_record_step(batch.id, 0, "m1", "gate/b.x.0.a", "tree1", "w-01").await.unwrap());
    assert!(s.gate_batch_begin_step(batch.id, 1, "gate/b.x.1.b").await.unwrap());
    assert!(s.gate_batch_record_step(batch.id, 1, "m2", "gate/b.x.1.b", "tree2", "w-01").await.unwrap());
    assert!(s.gate_batch_begin_checks(batch.id, &[pass_check("build")]).await.unwrap());
    let timings = BatchTimings { merge_ms: 4, checks_ms: 5, done_test_ms: 6, landing_ms: 0 };
    let sample = TestCounts { passed: 5, failed: 0 };
    let wrong_verdict = MainTest {
        commit: "another".into(),
        passed: true,
        tests: Some(sample),
        detail: String::new(),
        at: 1,
        env: String::new(),
    };
    assert!(
        s.gate_batch_ready(batch.id, &[pass_check("build")], "tree2", Some(sample), Some(&wrong_verdict), &timings)
            .await
            .unwrap()
    );
    // A main verdict for another commit is never written.
    let ready = s.gate_batch_merged(batch.id, "m2", Some(sample), Some(&wrong_verdict)).await.unwrap().expect("merged");
    assert_eq!(ready, vec!["T-003".to_owned()], "the dependent task became ready in the merge transaction");
    assert_eq!(s.gate_batch(batch.id).await.unwrap().unwrap().state, BatchState::Merged);
    assert_eq!(s.main_test(run).await.unwrap(), None, "a verdict for another commit is dropped");
    assert_eq!(s.gate_batch(batch.id).await.unwrap().unwrap().state, BatchState::Merged);

    for (gate, task, attempt, merged, tree) in
        [(&gates[0], "T-001", &a, "m1", "tree1"), (&gates[1], "T-002", &b, "m2", "tree2")]
    {
        let attempt_row = s.gate_attempt(attempt.id).await.unwrap().unwrap();
        assert_eq!(
            (attempt_row.state, attempt_row.merged_sha.as_deref(), attempt_row.tree_sha.as_deref()),
            (AttemptState::Merged, Some(merged), Some(tree)),
            "the attempt keeps its individually checked candidate"
        );
        let gate_row = s.gate_row(*gate).await.unwrap().unwrap();
        assert_eq!(gate_row.state, GateState::Merged);
        assert_eq!(gate_row.commit_sha.as_deref(), Some("m2"), "the gate row records the batch head");
        assert_eq!(gate_row.checks_commit_sha.as_deref(), Some(merged), "verdict commit binding kept");
        assert_eq!(gate_row.checks_tree_sha.as_deref(), Some(tree), "verdict tree binding kept");
        assert_eq!(gate_row.checks, vec![pass_check("build")], "per-entry checks stay on the gate row");
        let task_row = s.task(task).await.unwrap().unwrap();
        assert_eq!(task_row.state, TaskState::Merged);
    }
    assert_eq!(
        s.task("T-001").await.unwrap().unwrap().data.tests,
        Some(TestCounts { passed: 3, failed: 0 }),
        "each task keeps its own done-test counts"
    );
    assert_eq!(s.task("T-002").await.unwrap().unwrap().data.tests, None);
    let samples = s.test_samples(run).await.unwrap();
    assert_eq!(samples.len(), 1, "one batch landing writes one test sample: {samples:?}");
    assert_eq!((samples[0].passing, samples[0].defined), (5, 5));

    // Idempotent retry at the same commit adds nothing.
    let good = MainTest {
        commit: "m2".into(),
        passed: true,
        tests: Some(sample),
        detail: String::new(),
        at: 1,
        env: String::new(),
    };
    let replay = s.gate_batch_merged(batch.id, "m2", Some(sample), Some(&good)).await.unwrap();
    assert_eq!(replay, Some(Vec::new()));
    assert_eq!(s.test_samples(run).await.unwrap().len(), 1, "no duplicate test sample");
    assert_eq!(s.main_test(run).await.unwrap(), None, "an idempotent retry never writes a late verdict");
    // Merging at another commit is refused.
    assert!(s.gate_batch_merged(batch.id, "other", None, None).await.unwrap().is_none());

    // Verdict bound to the head is written on a fresh batch.
    let (_d2, s2, run2, gates2) = fixture(2).await;
    let a2 = ready_attempt(&s2, gates2[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
    let b2 = ready_attempt(&s2, gates2[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
    let batch2 = make_batch(&s2, run2, &gates2, &[a2, b2]).await;
    assert!(s2.gate_batch_begin_step(batch2.id, 0, "gate/b.y.0.a").await.unwrap());
    assert!(s2.gate_batch_record_step(batch2.id, 0, "m1", "gate/b.y.0.a", "t1", "w-01").await.unwrap());
    assert!(s2.gate_batch_begin_step(batch2.id, 1, "gate/b.y.1.b").await.unwrap());
    assert!(s2.gate_batch_record_step(batch2.id, 1, "m2", "gate/b.y.1.b", "t2", "w-01").await.unwrap());
    assert!(s2.gate_batch_begin_checks(batch2.id, &[]).await.unwrap());
    assert!(s2.gate_batch_ready(batch2.id, &[], "t2", Some(sample), Some(&good), &timings).await.unwrap());
    assert!(s2.gate_batch_merged(batch2.id, "m2", Some(sample), Some(&good)).await.unwrap().is_some());
    assert_eq!(s2.main_test(run2).await.unwrap(), Some(good));
}

#[tokio::test]
async fn gate_batch_merged_refuses_and_rolls_back_if_any_member_state_changed() {
    let (_d, s, run, gates) = fixture(2).await;
    let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
    let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
    let batch = make_batch(&s, run, &gates, &[a.clone(), b.clone()]).await;
    assert!(s.gate_batch_begin_step(batch.id, 0, "gate/b.z.0.a").await.unwrap());
    assert!(s.gate_batch_record_step(batch.id, 0, "m1", "gate/b.z.0.a", "t1", "w-01").await.unwrap());
    assert!(s.gate_batch_begin_step(batch.id, 1, "gate/b.z.1.b").await.unwrap());
    assert!(s.gate_batch_record_step(batch.id, 1, "m2", "gate/b.z.1.b", "t2", "w-01").await.unwrap());
    assert!(s.gate_batch_begin_checks(batch.id, &[]).await.unwrap());
    assert!(
        s.gate_batch_ready(
            batch.id,
            &[],
            "t2",
            Some(TestCounts { passed: 1, failed: 0 }),
            None,
            &BatchTimings::default()
        )
        .await
        .unwrap()
    );
    // The second member's task moves before the store merge: the whole merge rolls back.
    s.set_task_state("T-002", TaskState::Paused, None).await.unwrap();
    assert!(s.gate_batch_merged(batch.id, "m2", None, None).await.unwrap().is_none());
    let batch_row = s.gate_batch(batch.id).await.unwrap().unwrap();
    assert_eq!(batch_row.state, BatchState::Ready, "the batch stays ready after a refused merge");
    for attempt in [&a, &b] {
        assert_eq!(s.gate_attempt(attempt.id).await.unwrap().unwrap().state, AttemptState::Ready);
    }
    assert_eq!(s.gate_row(gates[0]).await.unwrap().unwrap().state, GateState::Checking);
    assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Gate);
    assert_eq!(s.test_samples(run).await.unwrap().len(), 0);
    assert_eq!(s.main_test(run).await.unwrap(), None);

    // A changed binding (attempt tree moved) also refuses the whole merge.
    s.set_task_state("T-002", TaskState::Gate, None).await.unwrap();
    s.db.write({
        let attempt_id = a.id;
        move |c| {
            c.execute("UPDATE gate_attempt SET tree_sha = 'drifted' WHERE id = ?1", [attempt_id])
                .ctx("drift attempt tree")
                .map(drop)
        }
    })
    .await
    .unwrap();
    assert!(s.gate_batch_merged(batch.id, "m2", None, None).await.unwrap().is_none());
    assert_eq!(s.gate_batch(batch.id).await.unwrap().unwrap().state, BatchState::Ready);
    assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Gate);
}

#[tokio::test]
async fn gate_owned_commit_recognizes_batch_landing_and_merged_heads() {
    let (_d, s, run, gates) = fixture(2).await;
    let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
    let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
    let batch = make_batch(&s, run, &gates, &[a, b]).await;
    assert!(s.gate_batch_begin_step(batch.id, 0, "gate/b.o.0.a").await.unwrap());
    assert!(s.gate_batch_record_step(batch.id, 0, "m1", "gate/b.o.0.a", "t1", "w-01").await.unwrap());
    assert!(s.gate_batch_begin_step(batch.id, 1, "gate/b.o.1.b").await.unwrap());
    assert!(s.gate_batch_record_step(batch.id, 1, "m2", "gate/b.o.1.b", "t2", "w-01").await.unwrap());
    assert!(s.gate_batch_begin_checks(batch.id, &[]).await.unwrap());
    assert!(s.gate_batch_ready(batch.id, &[], "t2", None, None, &BatchTimings::default()).await.unwrap());
    assert!(!s.gate_owned_commit(run, "m2").await.unwrap(), "a ready batch has not moved main");
    assert!(s.gate_batch_landing(batch.id).await.unwrap());
    assert!(s.gate_owned_commit(run, "m2").await.unwrap(), "a landing batch head is owned");
    assert!(s.gate_batch_merged(batch.id, "m2", None, None).await.unwrap().is_some());
    assert!(s.gate_owned_commit(run, "m2").await.unwrap(), "a merged batch head is owned");
    assert!(!s.gate_owned_commit(run, "other").await.unwrap());
}
