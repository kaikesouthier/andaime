//! A release goes from worker to worker, or no further than the first.

use crate::machine::{BROKEN, NEW, OLD, binary};
use crate::middle::{RUNS_NEW, WAITS};
use crate::rig::{Rig, states, texts, until};
use andaime_controller::hub::{RolloutState, WorkerUpdate};
use andaime_store::{GlobalRole, NewUser, Store};
use serde_json::{Value, json};
use std::fs;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_good_release_reaches_two_workers_in_turn() {
    let rig = Rig::new(2).await;
    let release = rig.release("0.1.0", NEW, "");

    // Watches the whole time: never two at once, and the second only once the first is back.
    let (hub, mut events) = (Arc::clone(&rig.ctl().hub), rig.ctl().hub.subscribe());
    let watch = tokio::spawn(async move {
        let mut seen: Vec<Vec<WorkerUpdate>> = Vec::new();
        while events.recv().await.is_ok() || !hub.live_workers().is_empty() {
            let Some(rollout) = hub.rollout().await.unwrap() else { continue };
            if rollout.workers[1].state == WorkerUpdate::Updating {
                let first = &hub.live_workers()[0];
                assert!(!first.draining && first.capabilities.build.build == NEW);
            }
            if seen.last() != Some(&states(&rollout)) {
                seen.push(states(&rollout));
            }
            if rollout.ended_at.is_some() {
                break;
            }
        }
        seen
    });

    rig.update(json!({})).await;
    let (status, second) = rig.post("/api/updates", None, json!({})).await;
    assert_eq!(status, 409, "{second}");
    let rollout = rig.ended().await;
    assert_eq!((rollout.state, rollout.build), (RolloutState::Done, NEW), "{rollout:?}");
    let order = watch.await.unwrap();
    for wrong in [WorkerUpdate::Updating, WorkerUpdate::Waiting] {
        assert!(!order.contains(&vec![wrong, WorkerUpdate::Updating]), "{order:?}");
    }
    assert_eq!(order.last().unwrap(), &[WorkerUpdate::Done, WorkerUpdate::Done]);

    assert_eq!(rig.builds(), [NEW, NEW]);
    for (vm, worker) in rig.vms.iter().zip(["w-01", "w-02"]) {
        assert_eq!(vm.installed(), NEW);
        rig.in_service(worker).await;
        assert!(!vm.paths.worker_data.join("update/andaime").exists(), "what was staged is gone");
        let ops = rig.ctl().hub.worker_operations(worker).await.unwrap();
        assert_eq!((ops[0]["kind"].as_str(), ops[0]["state"].as_str()), (Some("update"), Some("done")));
    }

    // Nothing is left to do, and the page says the same as the hub.
    let (status, again) = rig.post("/api/updates", None, json!({})).await;
    assert_eq!(status, 409, "{again}");
    let page = rig.get("/api/updates").await;
    assert_eq!((page["key"].as_bool(), page["rollout"]["state"].as_str()), (Some(true), Some("done")));
    assert_eq!(page["releases"][0]["sha256"], release.sha256);
    let audit = rig.ctl().store.audit_recent(10).await.unwrap();
    let row = audit.iter().find(|r| r.action == "worker.update").unwrap();
    assert!(row.detail.contains(&release.sha256), "{}", row.detail);

    // Both restarted for it, which is no news. One that goes away by itself is.
    let left = async || {
        let events = rig.ctl().store.recent_events(50).await.unwrap();
        events.into_iter().map(|e| e.title).filter(|title| title.contains("went offline")).collect::<Vec<_>>()
    };
    assert!(left().await.is_empty(), "{:?}", left().await);
    rig.vms[1].turn_off().await;
    until(&rig.ctl().hub, "it is gone", async |_| !left().await.is_empty()).await;
    assert_eq!(left().await, ["Worker w-02 went offline"]);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn six_workers_get_it_one_first_and_then_three_at_a_time() {
    let rig = Rig::new(6).await;
    rig.release("0.1.0", NEW, "");
    let (hub, mut events) = (Arc::clone(&rig.ctl().hub), rig.ctl().hub.subscribe());
    let watch = tokio::spawn(async move {
        let mut most = 0;
        while !matches!(events.recv().await, Err(RecvError::Closed)) {
            let Some(rollout) = hub.rollout().await.unwrap() else { continue };
            let count = |state| states(&rollout).iter().filter(|s| **s == state).count();
            let under_way = count(WorkerUpdate::Updating);
            most = most.max(under_way);
            assert!(under_way <= if count(WorkerUpdate::Done) == 0 { 1 } else { 3 }, "{rollout:?}");
            let at_work = hub.live_workers().iter().filter(|w| !w.draining).count();
            assert!(at_work >= 3, "{at_work} at work: {rollout:?}");
            if rollout.ended_at.is_some() {
                break;
            }
        }
        most
    });
    rig.update(json!({})).await;
    let rollout = rig.ended().await;
    assert_eq!((rollout.state, states(&rollout)), (RolloutState::Done, vec![WorkerUpdate::Done; 6]), "{rollout:?}");
    assert_eq!(watch.await.unwrap(), 3);
    assert_eq!(rig.builds(), [NEW; 6]);
    for vm in &rig.vms {
        assert_eq!(vm.unit.lock().unwrap().starts, 2, "each restarted once");
    }
    rig.end().await;
}

/// The controller itself is often updated while its workers are: what the version before stored has
/// one worker under way, as `step`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_roll_out_of_the_version_before_is_finished() {
    let mut rig = Rig::new(4).await;
    let release = rig.release("0.1.0", NEW, "");
    rig.ctl().hub.drain("w-01", true).await.unwrap();
    rig.stop_controller().await;
    let worker = |id: &str, state: &str, text: &str| json!({"id": id, "state": state, "text": text});
    let before = json!({
        "id": "000001", "state": "running", "version": "0.1.0", "commit": "abc", "build": NEW,
        "sha256": release.sha256, "started_at": 1, "ended_at": null,
        "workers": [
            worker("w-01", "updating", "Downloading"),
            worker("w-02", "waiting", WAITS),
            worker("w-03", "waiting", WAITS),
            worker("w-04", "waiting", WAITS),
        ],
        "step": {
            "worker": "w-01", "request": "wup_before", "phase": "download", "drained_before": false,
            "known": {"problems": [], "count": 0}, "sandboxes": false,
        },
    });
    let store = Store::open(&rig.dir.path().join("controller/andaime.db")).await.unwrap();
    store.set_meta("update.rollout.000001", &before.to_string()).await.unwrap();
    store.close().await;
    rig.start_controller().await;

    let rollout = rig.ended().await;
    assert_eq!((rollout.id.as_str(), rollout.state), ("000001", RolloutState::Done), "{rollout:?}");
    assert_eq!(texts(&rollout), [RUNS_NEW; 4]);
    assert_eq!(rig.builds(), [NEW; 4]);
    rig.in_service("w-01").await;
    let ops = rig.ctl().hub.worker_operations("w-01").await.unwrap();
    assert_eq!((ops[0]["id"].as_str(), ops[0]["state"].as_str()), (Some("wup_before"), Some("done")));
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_broken_release_is_undone_and_goes_no_further() {
    let rig = Rig::new(2).await;
    rig.release("0.1.0", NEW, BROKEN);
    rig.update(json!({})).await;
    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Failed);
    assert_eq!(states(&rollout), [WorkerUpdate::Failed, WorkerUpdate::Skipped]);
    assert!(rollout.workers[0].text.contains("did not reach the controller"), "{rollout:?}");

    // Both work on with the version before.
    rig.in_service("w-01").await;
    assert_eq!(rig.builds(), [OLD, OLD]);
    assert_eq!((rig.vms[0].installed(), rig.vms[1].installed()), (OLD, OLD));
    assert_eq!(rig.vms[1].unit.lock().unwrap().starts, 1, "the second worker was left alone");
    let events = rig.ctl().store.recent_events(20).await.unwrap();
    assert!(events.iter().any(|e| e.title == "The update of worker w-01 failed"), "the owner is told");
    rig.end().await;
}

/// An agent left a folder that is no checkout: the doctor has complained since, and the worker
/// works. Neither a good release nor one that is undone changes that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_wrong_before_an_update_is_not_held_against_it() {
    let rig = Rig::new(1).await;
    fs::create_dir_all(rig.vms[0].cfg.workspace.join("agents/builder-01/scratch")).unwrap();
    let (_, report) = rig.post("/api/workers/w-01/doctor", None, Value::Null).await;
    assert!(report.to_string().contains("agents/builder-01/scratch: no usable git directory"), "{report}");

    rig.release("0.1.0", NEW, BROKEN);
    rig.update(json!({})).await;
    assert_eq!(rig.ended().await.state, RolloutState::Failed);
    rig.in_service("w-01").await;
    assert_eq!(rig.builds(), [OLD]);

    rig.release("0.1.0", NEW + 1, "");
    rig.update(json!({})).await;
    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Done, "{rollout:?}");
    rig.in_service("w-01").await;
    assert_eq!(rig.builds(), [NEW + 1]);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_an_admin_updates_workers() {
    let rig = Rig::new(1).await;
    rig.release("0.1.0", NEW, "");
    let user = async |name: &str, role| {
        let new =
            NewUser { id: name, username: name, display_name: name, email: None, global_role: role, metadata: "{}" };
        rig.ctl().store.create_user(new).await.unwrap();
        let session = format!("{name}-session");
        let ttl = Duration::from_secs(600);
        rig.ctl().store.create_session_for_user(name, &session, ttl, "password", "password").await.unwrap();
        format!("andaime_session={session}")
    };
    let member = user("member", GlobalRole::Member).await;
    let auditor = user("auditor", GlobalRole::Auditor).await;
    for (who, reads) in [(member.as_str(), 403), (auditor.as_str(), 200), ("andaime_session=nobody", 401)] {
        let changes = if reads == 401 { 401 } else { 403 };
        assert_eq!(rig.call(reqwest::Method::GET, "/api/updates", Some(who), None).await.0, reads, "{who}");
        assert_eq!(rig.post("/api/updates", Some(who), json!({})).await.0, changes, "{who}");
        assert_eq!(rig.post("/api/updates/stop", Some(who), json!({})).await.0, changes, "{who}");
    }
    assert_eq!(rig.ctl().hub.rollout().await.unwrap(), None);
    assert_eq!(rig.builds(), [OLD]);
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_is_not_set_up_works_on_and_is_left_out() {
    let rig = Rig::new(2).await;
    let release = rig.release("0.1.0", NEW, "");
    // As before `install-worker.sh --release-key`.
    let bare = &rig.vms[1];
    fs::remove_file(&bare.paths.updater).unwrap();
    bare.stop().await;
    bare.start();
    until(&rig.ctl().hub, "the worker to say so", async |h| {
        h.live_workers().iter().any(|w| w.id == "w-02" && !w.capabilities.build.updates)
    })
    .await;

    let (status, refused) = rig.post("/api/updates", None, json!({"worker": "w-02"})).await;
    assert_eq!(status, 409);
    assert!(refused["error"].as_str().unwrap().contains("needs a manual update once"), "{refused}");
    rig.update(json!({})).await;
    let rollout = rig.ended().await;
    assert_eq!((rollout.state, rollout.workers.len()), (RolloutState::Done, 1), "{rollout:?}");
    assert_eq!(rig.builds(), [NEW, OLD]);
    let call = json!({"tool": "list", "input": {}, "wait": true});
    let (status, listed) = rig.post("/api/workers/w-02/exec", None, call).await;
    assert_eq!((status, listed["output"]["is_error"].as_bool()), (200, Some(false)), "{listed}");

    // And nobody goes back, whoever asks for it.
    let older = rig.release("0.1.0", OLD + 1, "");
    for body in [json!({"worker": "w-01", "sha256": older.sha256}), json!({"worker": "w-01", "sha256": release.sha256})]
    {
        assert_eq!(rig.post("/api/updates", None, body).await.0, 409);
    }
    rig.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_takes_only_the_bytes_the_owner_signed() {
    let rig = Rig::new(1).await;
    let release = rig.release("0.1.0", NEW, "");
    // Someone on the controller puts another binary in its place, of the same size.
    let stored = rig.ctl().data_dir.join("releases").join(&release.sha256).join("andaime");
    fs::write(&stored, binary("0.1.0", NEW, "[someone else's]")).unwrap();
    rig.update(json!({})).await;
    let rollout = rig.ended().await;
    assert_eq!(rollout.state, RolloutState::Failed, "{rollout:?}");
    assert_eq!((rig.vms[0].installed(), rig.vms[0].unit.lock().unwrap().starts), (OLD, 1));
    rig.in_service("w-01").await;
    rig.end().await;
}
