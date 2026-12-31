//! Workers of an older version and a roll-out to them, for the tests of this folder.

use super::Next;
use super::look::LEAVE;
use super::rollout::{Phase, Rollout, RolloutState, RolloutWorker, Step, Stored, WorkerUpdate};
use super::turn::WAITS;
use crate::hub::Hub;
use crate::hub::ops::Findings;
use crate::hub::testing::{enroll_as, hub_with_worker};
use andaime_proto::{BuildInfo, Capabilities, ControllerMsg};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

impl Hub {
    /// Has `worker` be under way.
    pub(crate) fn begins_to_leave(&self, worker: &str) {
        self.at_turn(&step(worker, Phase::Checks), |_| ());
    }

    /// Has the agents of `worker` leave it for an update, and says what is next.
    pub(crate) async fn leaves_for_an_update(self: &Arc<Self>, worker: &str) -> String {
        loop {
            return match self.look_at_calls(&step(worker, Phase::Finish)).await.unwrap() {
                Next::Wait(why) if why == LEAVE => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    continue;
                }
                Next::Wait(why) => why,
                Next::Phase(Phase::Settle) => "they left".into(),
                Next::Failed { reason, .. } => format!("failed: {reason}"),
                _ => "something else".into(),
            };
        }
    }

    /// What one look at `worker` comes to while its agents may still leave.
    pub(crate) async fn waits_for_an_update(self: &Arc<Self>, worker: &str) -> Option<String> {
        match self.look_at_calls(&step(worker, Phase::Finish)).await.unwrap() {
            Next::Wait(why) => Some(why),
            _ => None,
        }
    }
}

fn old_build() -> Capabilities {
    let build = BuildInfo { build: 1, updates: true, ..BuildInfo::default() };
    Capabilities { build, ..Capabilities::default() }
}

pub(super) fn step(worker: &str, phase: Phase) -> Step {
    Step {
        worker: worker.to_owned(),
        request: format!("wup_{worker}"),
        phase,
        drained_before: false,
        known: Findings::default(),
        sandboxes: false,
    }
}

/// A roll-out to `workers` that has just begun.
pub(super) fn rolling(workers: &[String]) -> Stored {
    let waiting = |id: &String| RolloutWorker { id: id.clone(), state: WorkerUpdate::Waiting, text: WAITS.into() };
    let rollout = Rollout {
        id: "000001".into(),
        state: RolloutState::Running,
        version: "0.2.0".into(),
        commit: "abc".into(),
        build: 2,
        sha256: "ab".into(),
        started_at: 1,
        ended_at: None,
        workers: workers.iter().map(waiting).collect(),
    };
    Stored { rollout, steps: Vec::new(), proven: false }
}

/// Starts as many workers as may go now, and says which are under way.
pub(super) async fn fill(hub: &Arc<Hub>, it: &mut Stored) -> Vec<String> {
    while it.rollout.ended_at.is_none() && hub.next_worker(it, false).await.unwrap() {}
    it.steps.iter().map(|s| s.worker.clone()).collect()
}

/// Connects `worker` with a healthy doctor.
pub(super) fn connect(hub: &Arc<Hub>, worker: &str) {
    let (hub, id, mut session) = (Arc::clone(hub), worker.to_owned(), hub.attach(worker, old_build()));
    tokio::spawn(async move {
        while let Some(msg) = session.recv().await {
            if let ControllerMsg::Exec { exec_id, .. } = msg {
                let report = json!({"workspace": true, "ok": true, "problems": [], "problem_count": 0});
                hub.answered(&id, &exec_id, andaime_core::ToolOutput::ok(report.to_string())).await;
            }
        }
    });
}

/// A hub with `count` workers, all connected.
pub(super) async fn fleet(dir: &std::path::Path, count: usize) -> (Arc<Hub>, Vec<String>) {
    let (hub, first) = hub_with_worker(dir).await;
    let mut ids = vec![first];
    for n in 1..count {
        ids.push(enroll_as(&hub.store, &format!("vm-{n}")).await);
    }
    for id in &ids {
        connect(&hub, id);
    }
    (hub, ids)
}

/// Ends the update of the one under way, as one that worked.
pub(super) fn first_is_done(it: &mut Stored) {
    let first = it.steps.remove(0).worker;
    it.set(&first, WorkerUpdate::Done, "Runs 0.2.0");
    it.proven = true;
}
