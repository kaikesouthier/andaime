//! One attempt per entry and per place, each with a number of its own.

use super::*;
use crate::gate_attempts::AttemptState;
use crate::gate_attempts::testkit::{claim, fixture};
use crate::{GateState, TaskState};

#[tokio::test]
async fn claim_is_atomic_unique_and_enforces_one_active_entry_and_slot() {
    let (_d, s, run, gate) = fixture().await;
    let first = claim(&s, gate, 0, "w-01", "gate-attempts/p/1.0.a", "gate/T-001.1.0.a", "fp").await.expect("claimed");
    assert_eq!((first.attempt_no, first.slot, first.state), (0, 0, AttemptState::Running));
    assert!(first.started_at.is_some());
    assert_eq!(s.gate_attempt_next_no(gate).await.unwrap(), 1);
    assert!(claim(&s, gate, 1, "w-02", "d", "b", "fp").await.is_none(), "one active attempt per entry");

    let gate2 = s.gate_enter(run, "T-002").await.unwrap();
    assert!(claim(&s, gate2, 0, "w-02", "d", "b", "fp").await.is_none(), "the active slot is taken");
    assert!(claim(&s, gate2, 1, "w-02", "d", "b", "fp").await.is_some());

    // A raw duplicate active insert is refused by the partial unique indexes.
    let raw =
        s.db.write(move |c| {
            c.execute(
                "INSERT INTO gate_attempt (gate_id, run_id, task_id, attempt_no, slot, checkout_dir, gate_branch,
                                               plan_fp, state, created_at)
                     VALUES (?1, ?2, 'T-001', 77, 0, 'd', 'b', 'fp', 'running', 1)",
                params![gate, run],
            )
            .ctx("raw duplicate attempt")
            .map(drop)
        })
        .await;
    assert!(raw.is_err(), "one active attempt per gate is enforced in SQL: {raw:?}");
}

#[tokio::test]
async fn claim_refuses_a_non_gate_task_and_a_terminal_entry() {
    let (_d, s, run, gate) = fixture().await;
    let gate2 = s.gate_enter(run, "T-002").await.unwrap();
    s.set_task_state("T-002", TaskState::Ready, None).await.unwrap();
    assert!(claim(&s, gate2, 0, "w-01", "d", "b", "fp").await.is_none(), "task is not in the gate");
    s.gate_update(gate, GateState::Merged, &[], "", Some("abc")).await.unwrap();
    assert!(claim(&s, gate, 0, "w-01", "d", "b", "fp").await.is_none(), "entry is terminal");
}

#[tokio::test]
async fn claim_carries_legacy_progress_and_bumps_past_its_round() {
    let (_d, s, _run, gate) = fixture().await;
    s.set_meta(&format!("gate_progress.{gate}"), r#"{"round":2,"failures":1,"moves":2,"audits":3,"no_verdicts":1}"#)
        .await
        .unwrap();
    assert_eq!(s.gate_attempt_next_no(gate).await.unwrap(), 3);
    let wrong = s.claim_gate_attempt(gate, 2, 0, "w-01", "d", "b", "fp", "", AttemptCarry::default()).await.unwrap();
    assert!(wrong.is_none(), "a mismatched attempt number is refused");
    let row = s
        .claim_gate_attempt(gate, 3, 0, "w-01", "d", "b", "fp", "", AttemptCarry::default())
        .await
        .unwrap()
        .expect("claimed as attempt 3");
    assert_eq!(
        (row.attempt_no, row.failures, row.moves, row.external_moves, row.audits, row.no_verdicts),
        (3, 1, 2, 2, 3, 1)
    );
    assert_eq!(s.gate_progress(gate).await.unwrap(), None, "the legacy progress key is dropped");
    assert_eq!(s.gate_attempt_next_no(gate).await.unwrap(), 4, "never reuses the legacy round");
}

#[tokio::test]
async fn attempt_numbers_are_monotonic_and_superseded_numbers_are_never_reused() {
    let (_d, s, _run, gate) = fixture().await;
    let a0 = claim(&s, gate, 0, "w-01", "d0", "b0", "fp").await.unwrap();
    assert!(s.attempt_supersede(a0.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    assert!(s.attempt_supersede(a0.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_none());
    let a1 = claim(&s, gate, 0, "w-01", "d1", "b1", "fp").await.unwrap();
    assert_eq!((a0.attempt_no, a1.attempt_no), (0, 1));
    let history = s.gate_attempts(gate).await.unwrap();
    assert_eq!(history.iter().map(|r| r.attempt_no).collect::<Vec<_>>(), [1, 0]);
    assert!(
        s.claim_gate_attempt(gate, 0, 1, "w-02", "d", "b", "fp", "", AttemptCarry::default()).await.unwrap().is_none()
    );
}
