//! A download that is cut, held or no longer wanted, and a worker that is away.

use crate::machine::{BINARY_BYTES, NEW, OLD};
use crate::proxy::Link;
use crate::rig::{Rig, states, until};
use andaime_controller::hub::{RolloutState, WorkerUpdate};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_goes_on_after_a_cut_and_holds_up_nothing() {
    let rig = Rig::new(1).await;
    let release = rig.release("0.1.0", NEW, "");
    let before = rig.proxy.brought.load(Ordering::SeqCst);
    rig.proxy.link.send_replace(Link::HoldAt(BINARY_BYTES / 2));
    rig.update(json!({"worker": "w-01"})).await;
    rig.proxy.holds().await;

    // The download stands still, and the worker answers and reports as ever.
    let connected = rig.ctl().hub.live_workers()[0].clone();
    let (status, report) = rig.post("/api/workers/w-01/doctor", None, Value::Null).await;
    assert_eq!(status, 200, "{report}");
    until(&rig.ctl().hub, "progress to show", async |h| {
        h.rollout().await.unwrap().unwrap().workers[0].text.starts_with("Downloading: ")
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let now = rig.ctl().hub.live_workers()[0].clone();
    assert!(now.connected_secs >= connected.connected_secs + 2 && now.last_heartbeat_secs <= 2, "{now:?}");

    rig.proxy.link.send_replace(Link::CutAt(BINARY_BYTES * 3 / 4));
    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Done, "{rollout:?}");
    assert_eq!((rig.vms[0].installed(), rig.proxy.cuts.load(Ordering::SeqCst)), (NEW, 1));
    let brought = rig.proxy.brought.load(Ordering::SeqCst) - before;
    assert!(brought < release.size * 5 / 4, "it started over: {brought} bytes for {}", release.size);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_controller_restart_in_the_middle_changes_nothing() {
    let mut rig = Rig::new(2).await;
    let release = rig.release("0.1.0", NEW, "");
    let before = rig.proxy.brought.load(Ordering::SeqCst);
    rig.proxy.link.send_replace(Link::HoldAt(BINARY_BYTES / 2));
    rig.update(json!({})).await;
    rig.proxy.holds().await;
    rig.restart_controller().await;
    rig.proxy.link.send_replace(Link::Open);

    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Done, "{rollout:?}");
    assert_eq!(states(&rollout), [WorkerUpdate::Done, WorkerUpdate::Done]);
    assert_eq!(rig.builds(), [NEW, NEW]);
    let brought = rig.proxy.brought.load(Ordering::SeqCst) - before;
    assert!(brought < release.size * 9 / 4, "a download started over: {brought} bytes for 2 x {}", release.size);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_worker_gets_nothing_more_and_ends_the_roll_out() {
    let rig = Rig::new(2).await;
    let release = rig.release("0.1.0", NEW, "");
    assert_eq!(rig.fetch(&rig.vms[0], &release.sha256).await.unwrap(), 403, "before its turn");
    rig.proxy.link.send_replace(Link::HoldAt(BINARY_BYTES / 2));
    rig.update(json!({})).await;
    rig.proxy.holds().await;
    assert_eq!(rig.fetch(&rig.vms[0], &release.sha256).await.unwrap(), 200, "at its turn");
    assert_eq!(rig.fetch(&rig.vms[0], &"ab".repeat(32)).await.unwrap(), 403, "another file");
    assert_eq!(rig.fetch(&rig.vms[1], &release.sha256).await.unwrap(), 403, "another worker");

    assert_eq!(rig.post("/api/workers/w-01/revoke", None, Value::Null).await.0, 200);
    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Failed);
    assert_eq!(states(&rollout), [WorkerUpdate::Failed, WorkerUpdate::Skipped]);
    assert_eq!(rollout.workers[0].text, "The worker was revoked");
    assert!(!matches!(rig.fetch(&rig.vms[0], &release.sha256).await, Ok(200)), "a revoked worker");
    assert_eq!((rig.vms[0].installed(), rig.vms[1].installed()), (OLD, OLD));
    rig.proxy.link.send_replace(Link::Open);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_update_leaves_the_worker_as_it_was() {
    let rig = Rig::new(2).await;
    rig.release("0.1.0", NEW, "");
    assert_eq!(rig.post("/api/updates/stop", None, Value::Null).await.0, 409, "nothing to stop");
    rig.proxy.link.send_replace(Link::HoldAt(BINARY_BYTES / 2));
    rig.update(json!({})).await;
    rig.proxy.holds().await;
    let (status, answer) = rig.post("/api/updates/stop", None, Value::Null).await;
    assert_eq!((status, answer["rollout"]["state"].as_str()), (200, Some("stopping")));
    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Stopped, "{rollout:?}");
    assert_eq!(states(&rollout), [WorkerUpdate::Skipped, WorkerUpdate::Skipped]);
    rig.in_service("w-01").await;
    assert_eq!((rig.builds(), rig.vms[0].installed()), (vec![OLD, OLD], OLD));
    assert!(!rig.vms[0].paths.worker_data.join("update/andaime.part").exists(), "what had arrived is gone");
    rig.proxy.link.send_replace(Link::Open);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_away_at_its_turn_is_updated_when_it_comes_back() {
    let rig = Rig::new(2).await;
    rig.release("0.1.0", NEW, "");
    rig.proxy.link.send_replace(Link::HoldAt(BINARY_BYTES / 2));
    rig.update(json!({})).await;
    rig.proxy.holds().await;
    rig.vms[1].stop().await;
    rig.proxy.link.send_replace(Link::Open);
    until(&rig.ctl().hub, "the roll-out to wait for the second worker", async |h| {
        h.rollout().await.unwrap().unwrap().workers[1].text == "Offline: waits for it to come back"
    })
    .await;
    rig.vms[1].start();
    let rollout = rig.ended().await;
    assert_eq!(states(&rollout), [WorkerUpdate::Done, WorkerUpdate::Done], "{rollout:?}");
    assert_eq!(rig.builds(), [NEW, NEW]);
    rig.end().await;
}
