//! What is written once stays, and an attempt that is over writes nothing.

use super::*;
use crate::gate_attempts::AttemptState;
use crate::gate_attempts::testkit::{claim, fixture};

#[tokio::test]
async fn candidate_is_write_once_and_checks_progress_and_ready_are_conditional() {
    let (_d, s, _run, gate) = fixture().await;
    let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
    assert!(s.attempt_record_candidate(a.id, "base", "head", "commit", "tree").await.unwrap());
    assert!(!s.attempt_record_candidate(a.id, "base2", "head2", "commit2", "tree2").await.unwrap());
    let checks = vec![GateCheck { name: "build".into(), state: "pass".into(), ..GateCheck::default() }];
    assert!(s.attempt_checks(a.id, &checks).await.unwrap());
    assert_eq!(s.gate_row(gate).await.unwrap().unwrap().checks, checks, "checks are mirrored to the gate row");
    let timings = AttemptTimings { merge_ms: 5, ..AttemptTimings::default() };
    assert!(s.attempt_progress(a.id, &checks, 2, 1, &timings).await.unwrap());
    let row = s.gate_attempt(a.id).await.unwrap().unwrap();
    assert_eq!((row.audits, row.no_verdicts, row.timings.merge_ms), (2, 1, 5));
    assert!(
        s.attempt_ready(a.id, &checks, Some(TestCounts { passed: 3, failed: 0 }), None, None, &timings).await.unwrap()
    );
    assert_eq!(s.gate_attempt(a.id).await.unwrap().unwrap().state, AttemptState::Ready);
    assert!(!s.attempt_checks(a.id, &checks).await.unwrap(), "ready is no longer running");
    assert!(!s.attempt_progress(a.id, &checks, 3, 1, &timings).await.unwrap());
    assert!(!s.attempt_record_candidate(a.id, "x", "y", "z", "t").await.unwrap());
    assert!(s.attempt_landing(a.id).await.unwrap());
    assert!(!s.attempt_landing(a.id).await.unwrap());
    assert!(s.attempt_back_to_ready(a.id).await.unwrap());
    assert!(!s.attempt_back_to_ready(a.id).await.unwrap());
    let failed = s.attempt_supersede(a.id, "worker_gone", "why", 1, 1, 2).await.unwrap().expect("superseded");
    assert_eq!(
        (failed.state, failed.moves, failed.external_moves, failed.failures),
        (AttemptState::Superseded, 1, 1, 2)
    );
    assert!(!s.attempt_landing(a.id).await.unwrap());
}

#[tokio::test]
async fn failures_add_bumps_an_active_attempt_without_ending_it() {
    let (_d, s, _run, gate) = fixture().await;
    let a = claim(&s, gate, 0, "w-01", "d", "b", "fp").await.unwrap();
    let row = s.attempt_failures_add(a.id, 1).await.unwrap().expect("active");
    assert_eq!((row.state, row.failures), (AttemptState::Running, 1));
    let row = s.attempt_failures_add(a.id, 2).await.unwrap().expect("still active");
    assert_eq!(row.failures, 3);
    let failed = s.attempt_supersede(a.id, "infra", "why", 0, 0, 1).await.unwrap().expect("superseded");
    assert_eq!((failed.state, failed.failures), (AttemptState::Superseded, 4));
    assert!(s.attempt_failures_add(a.id, 1).await.unwrap().is_none(), "terminal attempts take nothing");
}
