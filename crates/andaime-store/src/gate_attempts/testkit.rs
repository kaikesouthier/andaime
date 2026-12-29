//! A task at the gate and an attempt on it, for the tests of this folder.

use super::{AttemptCarry, GateAttemptRow};
use crate::testing::store;
use crate::{NewTask, Store, TaskData};

pub(super) fn new_task(key: &str) -> NewTask {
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

pub(super) async fn fixture() -> (tempfile::TempDir, Store, i64, i64) {
    let (dir, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![new_task("a"), new_task("b")]).await.unwrap().unwrap();
    let gate = s.gate_enter(run, "T-001").await.unwrap();
    (dir, s, run, gate)
}

pub(super) async fn claim(
    s: &Store,
    gate_id: i64,
    slot: u32,
    worker: &str,
    dir: &str,
    branch: &str,
    fp: &str,
) -> Option<GateAttemptRow> {
    let no = s.gate_attempt_next_no(gate_id).await.unwrap();
    s.claim_gate_attempt(gate_id, no, slot, worker, dir, branch, fp, "", AttemptCarry::default()).await.unwrap()
}
