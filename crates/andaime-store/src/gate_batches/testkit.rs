//! Tasks that passed and a batch of them, for the tests of this folder.

use super::{BatchTimings, GateBatchRow, NewGateBatchEntry};
use crate::testing::store;
use crate::{AttemptCarry, GateCheck, NewTask, Store, TaskData, TestCounts};

fn new_task(key: &str) -> NewTask {
    NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: key.into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    }
}

pub(super) async fn fixture(n: usize) -> (tempfile::TempDir, Store, i64, Vec<i64>) {
    let (dir, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let tasks: Vec<NewTask> = (0..n).map(|i| new_task(&format!("t{i}"))).collect();
    s.add_tasks(run, tasks).await.unwrap().unwrap();
    let mut gates = Vec::new();
    for i in 0..n {
        gates.push(s.gate_enter(run, &format!("T-00{}", i + 1)).await.unwrap());
    }
    (dir, s, run, gates)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn ready_attempt(
    s: &Store,
    gate_id: i64,
    task_id: &str,
    slot: u32,
    worker: &str,
    base: &str,
    head: &str,
    merged: &str,
    tree: &str,
    checks: &[GateCheck],
    tests: Option<TestCounts>,
    audits: u32,
) -> crate::GateAttemptRow {
    let no = s.gate_attempt_next_no(gate_id).await.unwrap();
    let dir = format!("gate-attempts/p/{gate_id}.{no}.x");
    let branch = format!("gate/{task_id}.{gate_id}.{no}.x");
    let attempt = s
        .claim_gate_attempt(gate_id, no, slot, worker, &dir, &branch, "fp", "", AttemptCarry::default())
        .await
        .unwrap()
        .expect("claimed");
    assert!(s.attempt_record_candidate(attempt.id, base, head, merged, tree).await.unwrap());
    if audits > 0 {
        assert!(
            s.attempt_progress(attempt.id, checks, audits, 0, &BatchTimings::default().into_attempt()).await.unwrap()
        );
    }
    assert!(
        s.attempt_ready(attempt.id, checks, tests, None, None, &BatchTimings::default().into_attempt()).await.unwrap()
    );
    s.gate_attempt(attempt.id).await.unwrap().unwrap()
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn make_batch(
    s: &Store,
    run_id: i64,
    gates: &[i64],
    attempts: &[crate::GateAttemptRow],
) -> GateBatchRow {
    let entries: Vec<NewGateBatchEntry> = gates
        .iter()
        .zip(attempts)
        .enumerate()
        .map(|(i, (gate, attempt))| NewGateBatchEntry {
            gate_id: *gate,
            attempt_id: attempt.id,
            task_id: attempt.task_id.clone(),
            rank: u32::try_from(i).unwrap(),
        })
        .collect();
    s.create_gate_batch(run_id, "base", "fp", "w-01", "gate-batches/p/", "ulid", &entries)
        .await
        .unwrap()
        .expect("a batch")
}

pub(super) fn pass_check(name: &str) -> GateCheck {
    GateCheck { name: name.into(), state: "pass".into(), ..GateCheck::default() }
}

trait ToAttempt {
    fn into_attempt(self) -> crate::AttemptTimings;
}
impl ToAttempt for BatchTimings {
    fn into_attempt(self) -> crate::AttemptTimings {
        crate::AttemptTimings {
            merge_ms: self.merge_ms,
            checks_ms: self.checks_ms,
            done_test_ms: self.done_test_ms,
            audit_ms: 0,
            landing_ms: self.landing_ms,
        }
    }
}
