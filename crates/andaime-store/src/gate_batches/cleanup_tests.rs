//! Only what ended long ago is cleaned.

use crate::gate_batches::BatchState;
use crate::gate_batches::testkit::{fixture, make_batch, ready_attempt};

#[tokio::test]
async fn batches_to_clean_lists_only_aged_terminal_rows_and_marks_them() {
    let (_d, s, run, gates) = fixture(3).await;
    let a = ready_attempt(&s, gates[0], "T-001", 0, "w-01", "base", "h1", "m1", "t1", &[], None, 0).await;
    let b = ready_attempt(&s, gates[1], "T-002", 1, "w-02", "base", "h2", "m2", "t2", &[], None, 0).await;
    let c = ready_attempt(&s, gates[2], "T-003", 2, "w-03", "base", "h3", "m3", "t3", &[], None, 0).await;
    let failed = make_batch(&s, run, &gates[..2], &[a, b]).await;
    assert!(s.gate_batch_fail(failed.id, "failed").await.unwrap());
    let active = make_batch(&s, run, &[gates[2]], &[c]).await;
    let rows = s.gate_batches_to_clean("p", &["w-01".into()], &[], i64::MAX, 8).await.unwrap();
    assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), [failed.id]);
    assert!(s.gate_batches_to_clean("p", &["w-02".into()], &[], i64::MAX, 8).await.unwrap().is_empty());
    assert!(s.gate_batches_to_clean("p", &["w-01".into()], &[failed.id], i64::MAX, 8).await.unwrap().is_empty());
    assert!(s.gate_batches_to_clean("p", &["w-01".into()], &[], 0, 8).await.unwrap().is_empty(), "aged cutoff");
    s.gate_batch_mark_dir_clean(failed.id).await.unwrap();
    assert!(s.gate_batches_to_clean("p", &["w-01".into()], &[], i64::MAX, 8).await.unwrap().is_empty());
    assert_eq!(s.gate_batch(active.id).await.unwrap().unwrap().state, BatchState::Constructing);
}
