//! A worker with a fault is emptied, mended and let back in.

use super::testing::hub_with_worker;
use super::tests::{call, caps, sandbox};
use super::*;
use andaime_core::ToolOutput;
use andaime_proto::Network;
use andaime_store::NewExec;
use serde_json::{Value, json};

#[tokio::test]
async fn repeated_hard_faults_quarantine_and_drain_a_worker_and_queue_a_repair() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    assert!(!hub.worker_quarantined(&id).await);
    // One hard fault is recorded but does not quarantine yet.
    hub.record_worker_fault(&id, "git_unreadable", true, "master-reads", "broken reflog").await;
    assert!(!hub.worker_quarantined(&id).await);
    // The second hard fault inside the window quarantines and drains it, and queues a repair.
    hub.record_worker_fault(&id, "checkout_corrupt", true, "builder-01", "no usable git directory").await;
    assert!(hub.worker_quarantined(&id).await);
    let stored = hub.store.worker(&id).await.unwrap().unwrap();
    assert!(stored.draining, "the durable drain flag is set");
    let record = hub.worker_quarantine(&id).await.unwrap().unwrap();
    assert!(record["until_ms"].as_i64().unwrap() > andaime_store::now_ms(), "{record}");
    assert!(record["reason"].as_str().unwrap().contains("git_unreadable"), "{record}");
    let ledger = hub.worker_faults(&id).await.unwrap();
    assert_eq!(ledger.len(), 2);
    let ops = hub.worker_operations(&id).await.unwrap();
    assert!(
        ops.iter().any(|op| op["kind"] == "repair" && op["state"] == "pending"),
        "a repair operation is queued automatically: {ops:?}"
    );
    // A quarantined worker is excluded from work like a draining one, but maintenance gets through.
    let mut rx = hub.attach(&id, caps(true, true));
    assert!(hub.live_workers().iter().all(|w| w.id != id || w.draining));
    let row = hub.exec_in(call(&id, "builder-01.1.9.0", "shell"), Some(sandbox(Network::Disabled))).await.unwrap();
    assert!(row.is_open());
    // The repair that the quarantine queued runs on its own and sends its drain when it likes.
    let work = |msg: &ControllerMsg| !matches!(msg, ControllerMsg::Drain | ControllerMsg::Undrain);
    let normal = std::iter::from_fn(|| rx.try_recv().ok()).find(work);
    assert!(normal.is_none(), "normal work is not sent to a quarantined worker, got {normal:?}");
    let doctor = NewExec {
        id: Some("controller.repo.test.doctor".into()),
        worker_id: id.clone(),
        tool: "repo".into(),
        input: json!({"action": "doctor"}),
        cwd: None,
        timeout_secs: 60,
        requested_by: "controller".into(),
    };
    hub.exec_in(doctor, None).await.unwrap();
    match std::iter::from_fn(|| rx.try_recv().ok()).find(work) {
        Some(ControllerMsg::Exec { tool, .. }) => assert_eq!(tool, "repo"),
        other => panic!("expected the maintenance doctor exec, got {other:?}"),
    }

    // The quarantine is durable: a fresh hub over the same store sees it before any reconnect.
    let fresh = Hub::new(
        hub.store.clone(),
        Arc::new(Ca::generate().unwrap()),
        Duration::from_secs(10),
        CancellationToken::new(),
    );
    assert!(fresh.worker_quarantined(&id).await, "quarantine survives a controller restart");
    fresh.clear_worker_quarantine(&id, "test repair").await;
    assert!(!fresh.worker_quarantined(&id).await);
    hub.clear_worker_quarantine(&id, "test repair").await;
    assert!(!hub.worker_quarantined(&id).await);
    hub.store.close().await;
}

#[tokio::test]
async fn a_fault_the_caller_does_not_blame_on_the_worker_never_quarantines_it() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    for n in 0..4 {
        let source = format!("caller-{n}");
        // A hard code, from a caller that knows it was its own mistake.
        hub.record_worker_fault(&id, "io_error", false, &source, "not the worker's").await;
        // A lost link or network, whatever the caller says.
        hub.record_worker_fault(&id, "worker_lost", true, &source, "the link closed").await;
        hub.record_worker_fault(&id, "network_error", true, &source, "connection reset").await;
    }
    assert!(!hub.worker_quarantined(&id).await);
    assert_eq!(hub.worker_faults(&id).await.unwrap().len(), 12, "all are kept for diagnosis");
    // One failure, reported by the hub and by the caller that asked for the call.
    hub.record_worker_fault(&id, "io_error", true, "builder-01", "cannot write a").await;
    hub.record_worker_fault(&id, "io_error", true, "builder-01", "Error: cannot write a").await;
    assert!(!hub.worker_quarantined(&id).await, "one failure is one fault");
    hub.record_worker_fault(&id, "io_error", true, "builder-02", "cannot write b").await;
    assert!(hub.worker_quarantined(&id).await);
    hub.store.close().await;
}

/// The operations of `worker` once `ok` holds for them.
async fn ops_when(hub: &Hub, worker: &str, ok: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let mut events = hub.subscribe();
    let wait = async {
        loop {
            let ops = hub.worker_operations(worker).await.unwrap();
            if ok(&ops) {
                return ops;
            }
            let _ = events.recv().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait).await.expect("the operations did not get there")
}

fn in_state<'a>(ops: &'a [Value], state: &str) -> Vec<&'a Value> {
    ops.iter().filter(|op| op["state"] == state).collect()
}

/// Connects `worker`, which answers every call with an error.
fn attach_failing(hub: &Arc<Hub>, worker: &str) {
    let mut rx = hub.attach(worker, caps(true, true));
    let (hub, worker) = (Arc::clone(hub), worker.to_owned());
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if let ControllerMsg::Exec { exec_id, .. } = msg {
                hub.exec_done(&worker, exec_id, ToolOutput::error("Error: the disk is busy"), 1).await;
            }
        }
    });
}

#[tokio::test]
async fn a_failed_automatic_repair_is_tried_again_after_a_pause_a_few_times() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    attach_failing(&hub, &id);
    assert!(hub.ensure_repair_operation(&id, "auto-quarantine").await.unwrap());
    for tries in 1..3 {
        let ops =
            ops_when(&hub, &id, |ops| in_state(ops, "failed").len() == tries && in_state(ops, "pending").len() == 1)
                .await;
        let mut next = in_state(&ops, "pending")[0].clone();
        assert!(next["not_before"].as_i64().unwrap() > andaime_store::now_ms() + 60_000, "it pauses: {next}");
        hub.process_worker_operations().await;
        assert_eq!(in_state(&hub.worker_operations(&id).await.unwrap(), "failed").len(), tries, "not yet due");
        assert!(!hub.ensure_repair_operation(&id, "auto-quarantine").await.unwrap(), "one is queued already");
        next["not_before"] = json!(0);
        hub.store.put_worker_operation(&id, &next).await.unwrap();
    }
    // The last try leaves it to the owner.
    ops_when(&hub, &id, |ops| in_state(ops, "failed").len() == 3).await;
    hub.process_worker_operations().await;
    let ops = hub.worker_operations(&id).await.unwrap();
    assert_eq!((ops.len(), in_state(&ops, "failed").len()), (3, 3), "{ops:?}");
    hub.store.close().await;
}

#[tokio::test]
async fn the_owner_does_not_wait_for_an_automatic_repairs_next_try() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    attach_failing(&hub, &id);
    hub.ensure_repair_operation(&id, "auto-quarantine").await.unwrap();
    let waiting = ops_when(&hub, &id, |ops| in_state(ops, "pending").len() == 1 && ops.len() == 2).await;
    let waiting = in_state(&waiting, "pending")[0]["id"].clone();
    let asked = hub.request_worker_operation(&id, "doctor", json!({})).await.unwrap();
    assert_eq!(asked["kind"], "doctor", "the owner's operation, not the waiting repair");
    let ops = hub.worker_operations(&id).await.unwrap();
    let old = ops.iter().find(|op| op["id"] == waiting).unwrap();
    assert_eq!(old["detail"], "replaced by a requested doctor", "{old}");

    // A repair the owner asked for fails once and is over.
    ops_when(&hub, &id, |ops| in_state(ops, "pending").is_empty() && in_state(ops, "running").is_empty()).await;
    let asked = hub.request_worker_operation(&id, "repair", json!({})).await.unwrap();
    let ops = ops_when(&hub, &id, |ops| ops.iter().any(|op| op["id"] == asked["id"] && op["state"] == "failed")).await;
    assert!(in_state(&ops, "pending").is_empty(), "{ops:?}");

    // A worker the owner undrained in the pause is not drained again for the next try.
    hub.ensure_repair_operation(&id, "auto-quarantine").await.unwrap();
    let ops = ops_when(&hub, &id, |ops| in_state(ops, "pending").iter().any(|op| op["attempt"] == 2)).await;
    let mut next = in_state(&ops, "pending")[0].clone();
    hub.drain(&id, false).await.unwrap();
    next["not_before"] = json!(0);
    hub.store.put_worker_operation(&id, &next).await.unwrap();
    ops_when(&hub, &id, |ops| ops.iter().any(|op| op["id"] == next["id"] && op["state"] == "done")).await;
    assert!(!hub.store.worker(&id).await.unwrap().unwrap().draining);
    hub.store.close().await;
}

#[tokio::test]
async fn a_stopping_hub_starts_no_operation() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    hub.stop_operations();
    let _rx = hub.attach(&id, caps(true, true));
    hub.request_worker_operation(&id, "drain", json!({})).await.unwrap();
    hub.process_worker_operations().await;
    let ops = hub.worker_operations(&id).await.unwrap();
    assert_eq!(in_state(&ops, "pending").len(), 1, "it waits for the next start: {ops:?}");
    assert!(!hub.store.worker(&id).await.unwrap().unwrap().draining);
    hub.store.close().await;
}

#[tokio::test]
async fn doctor_is_stored_reported_and_verified_undrain_refuses_an_unhealthy_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let mut rx = hub.attach(&id, caps(true, true));
    let run_doctor = {
        let hub = Arc::clone(&hub);
        let id = id.clone();
        tokio::spawn(async move { hub.worker_doctor(&id).await })
    };
    let exec_id = match rx.recv().await {
        Some(ControllerMsg::Exec { exec_id, tool, .. }) => {
            assert_eq!(tool, "repo");
            let row = hub.store.exec(&exec_id).await.unwrap().unwrap();
            assert_eq!(row.requested_by, "controller");
            exec_id
        }
        other => panic!("expected a doctor exec, got {other:?}"),
    };
    let unhealthy = json!({
        "workspace": true, "ok": false, "problem_count": 1,
        "problems": ["agents/a/T-1: the git directory has a broken reflog"], "toolchain": {"git": {"present": true}},
    });
    hub.exec_done(&id, exec_id, ToolOutput::ok(unhealthy.to_string()), 3).await;
    let report = run_doctor.await.unwrap().unwrap();
    assert_eq!(report["ok"], false);
    let stored = hub.store.worker_doctor(&id).await.unwrap().unwrap();
    assert_eq!(stored["report"]["problems"][0], "agents/a/T-1: the git directory has a broken reflog");
    let events = hub.store.recent_events(20).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("workspace problems")), "{events:?}");

    // Drain it, then verified undrain asks the doctor first and refuses while problems remain.
    hub.drain(&id, true).await.unwrap();
    let undrain = {
        let hub = Arc::clone(&hub);
        let id = id.clone();
        tokio::spawn(async move { hub.verified_undrain(&id).await })
    };
    let exec_id = next_exec(&mut rx).await;
    hub.exec_done(&id, exec_id, ToolOutput::ok(unhealthy.to_string()), 3).await;
    let refused = undrain.await.unwrap();
    assert!(refused.is_err(), "undrain must refuse an unhealthy worker: {refused:?}");
    let row = hub.store.worker(&id).await.unwrap().unwrap();
    assert!(row.draining, "still draining after a refused undrain: {row:?}");

    // A healthy doctor clears the way and the worker takes work again.
    let undrain = {
        let hub = Arc::clone(&hub);
        let id = id.clone();
        tokio::spawn(async move { hub.verified_undrain(&id).await })
    };
    let exec_id = next_exec(&mut rx).await;
    let healthy = json!({"workspace": true, "ok": true, "problem_count": 0, "problems": [], "toolchain": {}});
    hub.exec_done(&id, exec_id, ToolOutput::ok(healthy.to_string()), 3).await;
    let done = undrain.await.unwrap().unwrap();
    assert_eq!(done["ok"], true);
    let w = hub.store.worker(&id).await.unwrap().unwrap();
    assert!(!w.draining);
    assert!(hub.live_workers().iter().any(|w| w.id == id && !w.draining));
    hub.store.close().await;
}

#[tokio::test]
async fn clearing_a_quarantine_expires_old_faults_so_one_new_fault_does_not_quarantine_again() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    hub.record_worker_fault(&id, "git_unreadable", true, "builder-01", "broken reflog").await;
    hub.record_worker_fault(&id, "checkout_corrupt", true, "builder-02", "no usable git directory").await;
    assert!(hub.worker_quarantined(&id).await);
    // The owner undrains: the quarantine and the faults it was based on are cleared.
    hub.drain(&id, false).await.unwrap();
    assert!(!hub.worker_quarantined(&id).await);
    assert!(hub.worker_faults(&id).await.unwrap().is_empty(), "old faults expired with the quarantine");
    hub.record_worker_fault(&id, "git_unreadable", true, "builder-01", "another reflog").await;
    assert!(!hub.worker_quarantined(&id).await, "one fresh fault is not two");
    hub.record_worker_fault(&id, "checkout_corrupt", true, "builder-02", "another corrupt checkout").await;
    assert!(hub.worker_quarantined(&id).await, "two fresh faults quarantine again");
    hub.store.close().await;
}

#[tokio::test]
async fn repeated_full_disk_reports_are_one_episode_and_hold_the_worker_out_of_new_work() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let _rx = hub.attach_with_load(&id, caps(true, true), Hub::disk(120 * 1024));
    assert!(!hub.live_workers().iter().any(super::LiveWorker::short_of_disk));
    // Many queued calls on one full worker fail with fs_full: one episode, not two faults.
    for n in 0..4 {
        hub.record_worker_fault(&id, "fs_full", true, &format!("builder-{n:02}"), "No space left on device").await;
    }
    assert!(!hub.worker_quarantined(&id).await, "a disk-full burst does not quarantine the worker");
    assert_eq!(hub.worker_faults(&id).await.unwrap().len(), 4, "all kept for diagnosis");
    assert!(hub.worker_operations(&id).await.unwrap().is_empty(), "no drain or repair is queued");
    let live = hub.live_workers();
    assert!(
        live.iter().find(|w| w.id == id).is_some_and(super::LiveWorker::short_of_disk),
        "it takes no new work at once"
    );
    // The next heartbeat reporting room clears the early hold.
    hub.beat(&id, Hub::disk(120 * 1024));
    assert!(
        !hub.live_workers().iter().find(|w| w.id == id).is_some_and(super::LiveWorker::short_of_disk),
        "a healthy heartbeat lets the worker take work again"
    );
    hub.store.close().await;
}

async fn next_exec(rx: &mut mpsc::Receiver<ControllerMsg>) -> String {
    loop {
        match rx.recv().await {
            Some(ControllerMsg::Exec { exec_id, .. }) => return exec_id,
            Some(_) => {}
            None => panic!("the session closed before a doctor exec arrived"),
        }
    }
}
