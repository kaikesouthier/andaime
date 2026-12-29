//! Each step is written before it is done, and a batch that ends lets its members go.

use super::*;
use crate::AttemptState;
use crate::gate_batches::testkit::{fixture, make_batch, pass_check, ready_attempt};
use crate::gate_batches::{BatchState, NewGateBatchEntry};

/// Five ready members of one run, by their gate entry.
async fn five(s: &Store, gates: &[i64]) -> Vec<crate::GateAttemptRow> {
    let mut attempts = Vec::new();
    for (i, gate) in gates.iter().enumerate() {
        let (task, slot) = (format!("T-00{}", i + 1), u32::try_from(i).unwrap());
        let [head, merged, tree] = ["h", "m", "t"].map(|what| format!("{what}{}", i + 1));
        let ready = ready_attempt(s, *gate, &task, slot, "w-01", "base", &head, &merged, &tree, &[], None, 0);
        attempts.push(ready.await);
    }
    attempts
}

fn left(attempt: &crate::GateAttemptRow, with: &[&str]) -> BatchLeftOut {
    BatchLeftOut {
        task_id: attempt.task_id.clone(),
        gate_id: attempt.gate_id,
        attempt_id: attempt.id,
        with_main: with.is_empty(),
        with: with.iter().map(|task| (*task).to_owned()).collect(),
        files: vec!["app.py".into()],
    }
}

#[tokio::test]
async fn a_member_that_does_not_fit_leaves_and_a_spare_takes_its_place() {
    let (_d, s, run, gates) = fixture(5).await;
    let all = five(&s, &gates).await;
    let batch = make_batch(&s, run, &gates[..2], &all[..2]).await;
    let spare = |i: usize| NewGateBatchEntry {
        gate_id: gates[i],
        attempt_id: all[i].id,
        task_id: all[i].task_id.clone(),
        rank: 0,
    };
    assert!(s.gate_batch_spares(batch.id, &[spare(2), spare(3), spare(4)]).await.unwrap());
    // The spares are held for nobody: another batch has the first one by now.
    let other = make_batch(&s, run, &gates[2..3], &all[2..3]).await;

    assert!(s.gate_batch_begin_step(batch.id, 0, "gate/b.1.0.x").await.unwrap());
    assert!(!s.gate_batch_leave_out(batch.id, 0, left(&all[1], &[])).await.unwrap(), "it is not at this step");
    assert!(s.gate_batch_record_step(batch.id, 0, "c1", "gate/b.1.0.x", "t1", "w-01").await.unwrap());
    assert!(s.gate_batch_begin_step(batch.id, 1, "gate/b.1.1.x").await.unwrap());
    assert!(s.gate_batch_leave_out(batch.id, 1, left(&all[1], &["T-001"])).await.unwrap());
    assert!(!s.gate_batch_leave_out(batch.id, 1, left(&all[1], &["T-001"])).await.unwrap(), "it is gone");
    let members = async || {
        let entries = s.gate_batch_entries(batch.id).await.unwrap();
        entries.into_iter().map(|e| (e.task_id, e.rank)).collect::<Vec<_>>()
    };
    assert_eq!(members().await, [("T-001".to_owned(), 0), ("T-004".to_owned(), 2)]);
    let row = s.gate_batch(batch.id).await.unwrap().unwrap();
    assert_eq!((row.step, row.branch.as_str(), row.branch_pending), (1, "gate/b.1.0.x", false), "the step begins anew");
    assert_eq!(row.binding.members.iter().map(|m| m.attempt_id).collect::<Vec<_>>(), [all[0].id, all[3].id]);
    assert_eq!(row.binding.left_out, [left(&all[1], &["T-001"])]);

    // It is free for another batch, and it is not in this one twice.
    let next = make_batch(&s, run, &gates[1..2], &all[1..2]).await;
    assert!(s.gate_batch_begin_step(batch.id, 1, "gate/b.1.1.y").await.unwrap());
    assert!(s.gate_batch_leave_out(batch.id, 1, left(&all[3], &["T-001"])).await.unwrap());
    assert_eq!(members().await, [("T-001".to_owned(), 0), ("T-005".to_owned(), 3)], "no rank names two");
    // Without another spare the batch goes on with who is left, as long as somebody is.
    assert!(s.gate_batch_leave_out(batch.id, 1, left(&all[4], &["T-001"])).await.unwrap());
    assert_eq!(members().await, [("T-001".to_owned(), 0)]);
    assert!(!s.gate_batch_leave_out(next.id, 0, left(&all[1], &[])).await.unwrap(), "nobody would be left");
    assert_eq!(s.gate_batch_entries(next.id).await.unwrap().len(), 1);

    // Once it is checked nobody comes or goes, and it lands with those that are in it.
    assert!(s.gate_batch_begin_checks(batch.id, &[]).await.unwrap());
    assert!(!s.gate_batch_leave_out(batch.id, 1, left(&all[0], &[])).await.unwrap());
    assert!(!s.gate_batch_spares(batch.id, &[spare(3)]).await.unwrap());
    assert!(s.gate_batch_ready(batch.id, &[], "t1", None, None, &BatchTimings::default()).await.unwrap());
    assert!(s.gate_batch_merged(batch.id, "c1", None, None).await.unwrap().is_some());
    let state = async |i: usize| s.gate_attempt(all[i].id).await.unwrap().unwrap().state;
    assert_eq!((state(0).await, state(3).await), (crate::AttemptState::Merged, crate::AttemptState::Ready));
    let row = s.gate_batch(batch.id).await.unwrap().unwrap();
    assert_eq!(row.binding.left_out.len(), 3, "who left stays on record");
    assert_eq!(s.active_gate_batches(run).await.unwrap().iter().map(|b| b.id).collect::<Vec<_>>(), [other.id, next.id]);
}

#[tokio::test]
async fn step_branch_is_durable_conditional_and_before_record() {
    let (_d, s, run, gates) = fixture(2).await;
    let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
    let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
    let batch = make_batch(&s, run, &gates, &[a.clone(), b.clone()]).await;

    // Recording a step before its branch is durably stored is refused.
    assert!(!s.gate_batch_record_step(batch.id, 0, "m1", "gate/b.1.0.x", "t1", "w-01").await.unwrap());
    // Wrong step or wrong branch is refused by begin_step.
    assert!(!s.gate_batch_begin_step(batch.id, 1, "gate/b.1.0.x").await.unwrap());
    assert!(s.gate_batch_begin_step(batch.id, 0, "gate/b.1.0.x").await.unwrap());
    let row = s.gate_batch(batch.id).await.unwrap().unwrap();
    assert_eq!((row.branch.as_str(), row.branch_pending, row.step), ("gate/b.1.0.x", true, 0));
    // The pending branch cannot be replaced by a different branch.
    assert!(!s.gate_batch_begin_step(batch.id, 0, "gate/b.1.0.y").await.unwrap());
    // Record with a different branch/step fails; the right one advances the step and clears pending.
    assert!(!s.gate_batch_record_step(batch.id, 0, "m1", "gate/b.1.0.y", "t1", "w-01").await.unwrap());
    assert!(!s.gate_batch_record_step(batch.id, 1, "m1", "gate/b.1.0.x", "t1", "w-01").await.unwrap());
    assert!(s.gate_batch_record_step(batch.id, 0, "m1", "gate/b.1.0.x", "t1", "w-01").await.unwrap());
    let row = s.gate_batch(batch.id).await.unwrap().unwrap();
    assert_eq!(
        (row.step, row.head_sha.as_deref(), row.tree_sha.as_deref(), row.branch_pending),
        (1, Some("m1"), Some("t1"), false)
    );
    // The next step begins a fresh branch and records the next commit.
    assert!(s.gate_batch_begin_step(batch.id, 1, "gate/b.1.1.y").await.unwrap());
    assert!(s.gate_batch_record_step(batch.id, 1, "m2", "gate/b.1.1.y", "t2", "w-01").await.unwrap());
    let row = s.gate_batch(batch.id).await.unwrap().unwrap();
    assert_eq!((row.step, row.head_sha.as_deref(), row.branch.as_str()), (2, Some("m2"), "gate/b.1.1.y"));
    // Checks begin only when no step is pending; checks/ready are conditional.
    assert!(s.gate_batch_begin_checks(batch.id, &[pass_check("build")]).await.unwrap());
    let row = s.gate_batch(batch.id).await.unwrap().unwrap();
    assert_eq!((row.state, row.step), (BatchState::Checking, 2));
    assert!(!s.gate_batch_begin_checks(batch.id, &[]).await.unwrap(), "checks start only once");
    assert!(s.gate_batch_checks(batch.id, &[pass_check("build")]).await.unwrap());
    let timings = BatchTimings { merge_ms: 7, ..BatchTimings::default() };
    assert!(s.gate_batch_ready(batch.id, &[pass_check("build")], "t2", None, None, &timings).await.unwrap());
    let ready = s.gate_batch(batch.id).await.unwrap().unwrap();
    assert_eq!((ready.state, ready.tree_sha.as_deref(), ready.timings.merge_ms), (BatchState::Ready, Some("t2"), 7));
    assert_eq!(ready.binding.checks_commit_sha.as_deref(), Some("m2"));
    assert_eq!(ready.binding.checks_tree_sha.as_deref(), Some("t2"));
    assert!(!s.gate_batch_checks(batch.id, &[]).await.unwrap(), "not checking anymore");
    assert!(!s.gate_batch_ready(batch.id, &[], "t2", None, None, &timings).await.unwrap());
    // Landing transition and back-to-ready are conditional.
    assert!(s.gate_batch_landing(batch.id).await.unwrap());
    assert!(!s.gate_batch_landing(batch.id).await.unwrap());
    assert!(s.gate_batch_back_to_ready(batch.id).await.unwrap());
    assert!(!s.gate_batch_back_to_ready(batch.id).await.unwrap());
}

#[tokio::test]
async fn a_failed_batch_leaves_its_members_ready_for_the_next() {
    let (_d, s, run, gates) = fixture(2).await;
    let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
    let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
    let batch = make_batch(&s, run, &gates, &[a.clone(), b.clone()]).await;
    assert!(s.gate_batch_fail(batch.id, "the combined check failed").await.unwrap());
    let failed = s.gate_batch(batch.id).await.unwrap().unwrap();
    assert_eq!((failed.state, failed.reason.as_str()), (BatchState::Failed, "the combined check failed"));
    let at = failed.ended_at.unwrap();
    let why = (at, "the combined check failed".to_owned());
    assert_eq!(s.failed_since_landing(run, 0).await.unwrap(), (None, vec![why]));
    assert_eq!(s.failed_since_landing(run, at).await.unwrap(), (None, vec![]), "it failed before");
    assert!(!s.gate_batch_fail(batch.id, "again").await.unwrap(), "terminal batches are not failed twice");
    assert!(!s.gate_batch_supersede(batch.id, "again").await.unwrap());
    for id in [a.id, b.id] {
        assert_eq!(s.gate_attempt(id).await.unwrap().unwrap().state, AttemptState::Ready);
    }
    assert_ne!(make_batch(&s, run, &gates[..1], &[a]).await.id, batch.id, "one of them alone");
}

/// Batches are checked beside one another, on the same main too, and nobody is in two of them. Those
/// that end tell how many of the changes were at fault.
#[tokio::test]
async fn batches_run_beside_one_another_and_count_their_faults() {
    let (_d, s, run, gates) = fixture(2).await;
    let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
    let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
    let first = make_batch(&s, run, &gates[..1], std::slice::from_ref(&a)).await;
    let member = |a: &crate::GateAttemptRow| {
        vec![NewGateBatchEntry { gate_id: a.gate_id, attempt_id: a.id, task_id: a.task_id.clone(), rank: 0 }]
    };
    let create = async |a: &crate::GateAttemptRow| {
        s.create_gate_batch(run, "base", "plan", "w-01", "gate-batches/demo/", "ulid", &member(a)).await.unwrap()
    };
    assert!(create(&a).await.is_none(), "nobody in two of them");
    let second = create(&b).await.unwrap();
    let ids: Vec<i64> = s.active_gate_batches(run).await.unwrap().iter().map(|b| b.id).collect();
    assert_eq!(ids, [first.id, second.id]);

    assert!(s.gate_batch_fail(first.id, "the combined check failed").await.unwrap());
    assert_eq!(s.gate_batch_faults(run, 0).await.unwrap(), (1, 0), "it was alone");
    assert!(s.gate_batch_supersede(second.id, "over").await.unwrap());
    let both = make_batch(&s, run, &gates, &[a, b]).await;
    assert!(s.gate_batch_fail(both.id, "the combined check failed").await.unwrap());
    assert_eq!(s.gate_batch_faults(run, 0).await.unwrap(), (1, 0), "one of two, and nobody knows which");
    assert_eq!(s.gate_batch_faults(run, crate::now_ms() + 1_000).await.unwrap(), (0, 0));
}

#[tokio::test]
async fn gate_batch_supersede_frees_the_active_slot_and_keeps_attempts_ready() {
    let (_d, s, run, gates) = fixture(2).await;
    let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
    let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
    let batch = make_batch(&s, run, &gates, &[a.clone(), b.clone()]).await;
    assert!(s.gate_batch_supersede(batch.id, "main moved externally").await.unwrap());
    let row = s.gate_batch(batch.id).await.unwrap().unwrap();
    assert_eq!((row.state, row.reason.as_str()), (BatchState::Superseded, "main moved externally"));
    assert_eq!(s.active_gate_batch(run).await.unwrap(), None);
    for attempt in [&a, &b] {
        let now = s.gate_attempt(attempt.id).await.unwrap().unwrap();
        assert_eq!(now.state, AttemptState::Ready);
    }
    // A new batch may be created once the old one is terminal.
    let again = make_batch(&s, run, &gates, &[a, b]).await;
    assert_ne!(again.id, batch.id);
    assert_eq!(s.active_gate_batch(run).await.unwrap().unwrap().id, again.id);
}
