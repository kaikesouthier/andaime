//! Who may be in a batch, and what is copied into it.

use super::*;
use crate::TestCounts;
use crate::gate_batches::BatchState;
use crate::gate_batches::testkit::{fixture, pass_check, ready_attempt};

#[tokio::test]
async fn one_active_batch_per_run_is_enforced_and_creation_copies_binding() {
    let (_d, s, run, gates) = fixture(2).await;
    let a = ready_attempt(
        &s,
        gates[0],
        "T-001",
        0,
        "w-01",
        "base",
        "head1",
        "merged1",
        "tree1",
        &[pass_check("build")],
        Some(TestCounts { passed: 2, failed: 0 }),
        1,
    )
    .await;
    let b = ready_attempt(
        &s,
        gates[1],
        "T-002",
        1,
        "w-02",
        "base",
        "head2",
        "merged2",
        "tree2",
        &[pass_check("build")],
        None,
        2,
    )
    .await;
    let entries = vec![
        NewGateBatchEntry { gate_id: gates[0], attempt_id: a.id, task_id: "T-001".into(), rank: 0 },
        NewGateBatchEntry { gate_id: gates[1], attempt_id: b.id, task_id: "T-002".into(), rank: 1 },
    ];
    let batch = s
        .create_gate_batch(run, "base", "fp", "w-01", "gate-batches/p/", "ulid", &entries)
        .await
        .unwrap()
        .expect("batch");
    assert_eq!(batch.state, BatchState::Constructing);
    assert_eq!(batch.checkout_dir, format!("gate-batches/p/{}.ulid", batch.id));
    assert_eq!(batch.branch, "");
    assert!(!batch.branch_pending);
    assert_eq!((batch.step, batch.base_sha.as_str()), (0, "base"));
    assert_eq!(batch.binding.mode, "separate");
    assert_eq!(batch.binding.members.len(), 2);
    assert_eq!(batch.binding.members[0].attempt_tree_sha, "tree1");
    assert_eq!(batch.binding.members[1].attempt_merged_sha, "merged2");
    assert_eq!(batch.binding.members[0].task_tests, Some(TestCounts { passed: 2, failed: 0 }));
    assert_eq!(batch.binding.members[1].audits, 2);
    let got = s.gate_batch_entries(batch.id).await.unwrap();
    assert_eq!(got.iter().map(|e| e.rank).collect::<Vec<_>>(), [0, 1]);
    assert_eq!((got[0].attempt_merged_sha.as_str(), got[0].attempt_tree_sha.as_str()), ("merged1", "tree1"));
    assert_eq!(got[0].task_head_sha, "head1");
    assert_eq!(s.active_gate_batch(run).await.unwrap().unwrap().id, batch.id);

    // Nobody is in two active batches.
    assert!(s.create_gate_batch(run, "base", "fp", "w-02", "gate-batches/p/", "x", &entries).await.unwrap().is_none());
}

/// What passed on an older main stays passed: the batch merges it onto its own base and checks
/// that. Only what is ready may join.
#[tokio::test]
async fn members_keep_the_base_they_passed_on_and_must_be_ready() {
    let (_d, s, run, gates) = fixture(2).await;
    let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
    let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "older", "h2", "m2", "t2", &[], None, 0).await;
    let entries = vec![
        NewGateBatchEntry { gate_id: gates[0], attempt_id: a.id, task_id: "T-001".into(), rank: 0 },
        NewGateBatchEntry { gate_id: gates[1], attempt_id: b.id, task_id: "T-002".into(), rank: 1 },
    ];
    let create =
        async |entries| s.create_gate_batch(run, "main", "fp", "w-01", "gate-batches/p/", "x", entries).await.unwrap();
    let batch = create(&entries).await.expect("neither was built on the batch's base");
    assert_eq!(batch.base_sha, "main");
    let base = async |id| s.gate_attempt(id).await.unwrap().unwrap().base_sha;
    assert_eq!((base(a.id).await.as_deref(), base(b.id).await.as_deref()), (Some("base"), Some("older")));
    assert!(s.gate_batch_supersede(batch.id, "again").await.unwrap());
    assert!(s.attempt_supersede(b.id, "main_moved_sibling", "moved", 1, 0, 0).await.unwrap().is_some());
    assert!(create(&entries).await.is_none(), "one of them ended");
}
