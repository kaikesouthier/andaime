//! Six workers in the middle of an update, when one fails, the owner stops it or the controller starts again.

use crate::machine::{BINARY_BYTES, NEW, OLD};
use crate::proxy::Link;
use crate::rig::{Rig, merge_check, states, texts, until};
use andaime_controller::hub::{RolloutState, WorkerUpdate};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;

pub(super) const RUNS_NEW: &str = "Runs 0.1.0 (build 2000)";
const INSTALLS: &str = "Installing: its machine checks the release and restarts the worker";
const CHECKS: &str = "Waits for its check to end";
pub(super) const WAITS: &str = "Waits for its turn";

/// Six workers in the middle of an update: the first has the release, the second installs it for as
/// long as its root waits, the next two have a check that must end, and two have not started. Says
/// which checks they are, with those of the last two.
async fn in_the_middle(rig: &Rig) -> Vec<i64> {
    rig.release("0.1.0", NEW, "");
    let mut checks = Vec::new();
    for (n, worker) in (0..).zip(["w-03", "w-04", "w-05", "w-05", "w-06", "w-06"]) {
        checks.push(merge_check(&rig.ctl().store, worker, n).await);
    }
    rig.vms[1].root_waits.store(true, Ordering::SeqCst);
    rig.update(json!({})).await;
    still_in_the_middle(rig).await;
    checks
}

async fn still_in_the_middle(rig: &Rig) {
    until(&rig.ctl().hub, "the middle of the update", async |h| {
        texts(&h.rollout().await.unwrap().unwrap()) == [RUNS_NEW, INSTALLS, CHECKS, CHECKS, WAITS, WAITS]
    })
    .await;
}

/// One that is past stopping when another fails goes on, and is told of as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_stops_the_others_that_can_still_be_stopped() {
    let rig = Rig::new(6).await;
    in_the_middle(&rig).await;
    assert_eq!(rig.post("/api/workers/w-03/revoke", None, Value::Null).await.0, 200);
    let stopped = "Stopped before it was installed: w-03 failed";
    let not_started = "Not started: w-03 failed";
    until(&rig.ctl().hub, "the others to stop", async |h| {
        texts(&h.rollout().await.unwrap().unwrap())
            == [RUNS_NEW, INSTALLS, "The worker was revoked", stopped, not_started, not_started]
    })
    .await;
    let page = rig.get("/api/updates").await;
    assert_eq!(page["rollout"]["state"], "stopping", "one is still under way");

    rig.vms[1].root_waits.store(false, Ordering::SeqCst);
    let rollout = rig.ended().await;
    assert_eq!((rollout.state, texts(&rollout)[1]), (RolloutState::Failed, RUNS_NEW), "{rollout:?}");
    for worker in ["w-02", "w-04", "w-05", "w-06"] {
        rig.in_service(worker).await;
    }
    assert_eq!(rig.builds(), [NEW, NEW, OLD, OLD, OLD]);
    let events = rig.ctl().store.recent_events(30).await.unwrap();
    for title in ["The update of worker w-03 failed", "Worker w-02 was updated"] {
        assert!(events.iter().any(|e| e.title == title), "the owner is told: {title}");
    }
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_ends_what_can_still_be_stopped() {
    let rig = Rig::new(6).await;
    in_the_middle(&rig).await;
    assert_eq!(rig.post("/api/updates/stop", None, Value::Null).await.0, 200);
    let stopped = "Stopped before it was installed";
    let not_started = "Not started: the update was stopped";
    until(&rig.ctl().hub, "the others to stop", async |h| {
        texts(&h.rollout().await.unwrap().unwrap()) == [RUNS_NEW, INSTALLS, stopped, stopped, not_started, not_started]
    })
    .await;
    rig.vms[1].root_waits.store(false, Ordering::SeqCst);
    let rollout = rig.ended().await;
    assert_eq!((rollout.state, texts(&rollout)[1]), (RolloutState::Stopped, RUNS_NEW), "{rollout:?}");
    assert_eq!(rig.builds(), [NEW, NEW, OLD, OLD, OLD, OLD]);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_reaches_every_download_under_way() {
    let rig = Rig::new(4).await;
    rig.release("0.1.0", NEW, "");
    // The first has its download behind it when the next ones are held.
    rig.vms[0].root_waits.store(true, Ordering::SeqCst);
    rig.update(json!({})).await;
    until(&rig.ctl().hub, "the first to install", async |h| texts(&h.rollout().await.unwrap().unwrap())[0] == INSTALLS)
        .await;
    rig.proxy.link.send_replace(Link::HoldAt(BINARY_BYTES / 2));
    rig.vms[0].root_waits.store(false, Ordering::SeqCst);
    until(&rig.ctl().hub, "two downloads", async |h| {
        texts(&h.rollout().await.unwrap().unwrap()).iter().filter(|t| t.starts_with("Downloading: ")).count() == 2
    })
    .await;
    assert_eq!(rig.post("/api/updates/stop", None, Value::Null).await.0, 200);
    let rollout = rig.ended().await;
    let stopped = "Stopped before it was installed";
    assert_eq!(texts(&rollout), [RUNS_NEW, stopped, stopped, "Not started: the update was stopped"]);
    for (vm, worker) in rig.vms[1..3].iter().zip(["w-02", "w-03"]) {
        rig.in_service(worker).await;
        assert!(!vm.paths.worker_data.join("update/andaime.part").exists(), "what had arrived is gone");
    }
    assert_eq!(rig.builds(), [NEW, OLD, OLD, OLD]);
    rig.proxy.link.send_replace(Link::Open);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_controller_restart_finds_every_worker_where_it_was() {
    let mut rig = Rig::new(6).await;
    let checks = in_the_middle(&rig).await;
    rig.restart_controller().await;
    still_in_the_middle(&rig).await;
    until(&rig.ctl().hub, "all to be back", async |h| h.live_workers().len() == 6).await;
    let rollout = rig.ctl().hub.rollout().await.unwrap().unwrap();
    let under_way = states(&rollout).iter().filter(|s| **s == WorkerUpdate::Updating).count();
    assert_eq!((rollout.state, under_way), (RolloutState::Running, 3), "{rollout:?}");

    rig.vms[1].root_waits.store(false, Ordering::SeqCst);
    for check in checks {
        rig.ctl().store.attempt_supersede(check, "done", "it ended", 0, 0, 0).await.unwrap().unwrap();
    }
    let rollout = rig.ended().await;
    assert_eq!((rollout.state, texts(&rollout)), (RolloutState::Done, vec![RUNS_NEW; 6]), "{rollout:?}");
    for vm in &rig.vms {
        assert_eq!((vm.installed(), vm.unit.lock().unwrap().starts), (NEW, 2), "each restarted once");
    }
    rig.end().await;
}
