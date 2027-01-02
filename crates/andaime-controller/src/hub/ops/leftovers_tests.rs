//! What nothing needs goes, and nothing else.

use super::*;
use crate::hub::testing::hub_with_worker;
use andaime_core::ToolOutput;
use andaime_proto::{Capabilities, ControllerMsg};
use tokio::sync::mpsc;

fn able() -> Capabilities {
    Capabilities { tools: vec!["repo".into()], gate_cleanup: true, gate_listing: true, ..Capabilities::default() }
}

/// Answers `worker`'s calls: it has `dirs`, and refuses to remove the one in `busy`. Ends with the folders it was
/// asked to remove once nothing more comes.
async fn answers(
    hub: Arc<Hub>,
    worker: String,
    mut calls: mpsc::Receiver<ControllerMsg>,
    dirs: Vec<&'static str>,
    busy: &'static str,
) -> Vec<(String, u64)> {
    let mut asked = Vec::new();
    while let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(500), calls.recv()).await {
        let ControllerMsg::Exec { exec_id, input, .. } = msg else { continue };
        let age = input["min_age_secs"].as_u64().unwrap();
        let out = match input["action"].as_str().unwrap() {
            "gate_checkouts" => ToolOutput::ok(json!({ "dirs": dirs }).to_string()),
            "clean_gate" => {
                let dir = input["dir"].as_str().unwrap().to_owned();
                let out = if dir == busy {
                    ToolOutput::error("Error: it is in use by a running call")
                } else {
                    ToolOutput::ok(json!({"cleaned": true, "existed": true}).to_string())
                };
                asked.push((dir, age));
                out
            }
            other => panic!("{other}"),
        };
        hub.answered(&worker, &exec_id, out).await;
    }
    asked
}

#[tokio::test]
async fn only_what_nothing_stored_needs_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = hub_with_worker(dir.path()).await;
    hub.store().set_meta("main_check.1", r#"{"dir":"gate-main/p/1.0.now"}"#).await.unwrap();
    let calls = hub.attach(&worker, able());
    let has = vec!["gate-main/p/1.0.now", "gate-main/p/1.0.old", "preflight/gone/T-1/a", "preflight/p/T-2/b"];
    let other = tokio::spawn(answers(Arc::clone(&hub), worker.clone(), calls, has, "preflight/gone/T-1/a"));
    hub.clear_leftovers(vec![(worker, CALM.untouched)]).await;
    let asked = other.await.unwrap();
    let old = |dir: &str| (dir.to_owned(), 6 * 3600);
    // The second one is in use, and does not hold the third one up.
    assert_eq!(asked, [old("gate-main/p/1.0.old"), old("preflight/gone/T-1/a"), old("preflight/p/T-2/b")]);
}

#[tokio::test]
async fn a_worker_that_runs_out_of_room_is_asked_sooner_and_one_that_cannot_answer_never() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = hub_with_worker(dir.path()).await;
    let pace = |hub: &Hub| Pace::of(&hub.live_workers().remove(0));
    let _calls = hub.attach_with_load(&worker, able(), Hub::disk(120 * 1024));
    assert_eq!(pace(&hub), CALM);
    let _calls = hub.attach_with_load(&worker, able(), Hub::disk(2 * 1024));
    assert_eq!(pace(&hub), SHORT);

    let mut calls = hub.attach(&worker, Capabilities { gate_listing: false, ..able() });
    tokio::time::pause();
    let stop = CancellationToken::new();
    let going = tokio::spawn(leftovers_loop(Arc::clone(&hub), stop.clone()));
    tokio::time::sleep(LOOK * 3).await;
    assert!(calls.try_recv().is_err(), "an older worker does not know the question");
    stop.cancel();
    going.await.unwrap();
}
