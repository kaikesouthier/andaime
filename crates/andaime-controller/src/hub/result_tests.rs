//! Everyone who waits for a call hears how it ended.

use super::*;
use crate::hub::testing::hub_with_worker;
use crate::hub::tests::{call, caps, sandbox};
use crate::pictures::Pictures;
use andaime_proto::Network;
use andaime_store::NewExec;
use serde_json::json;

#[tokio::test]
async fn an_abandoned_exec_fails_and_is_never_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let new = NewExec {
        id: Some("gate.T-001.1.0.check0".into()),
        worker_id: id.clone(),
        tool: "shell".into(),
        input: serde_json::json!({"command": "cargo test"}),
        cwd: None,
        timeout_secs: 5,
        requested_by: "gate".into(),
    };
    let row = hub.exec(new.clone()).await.unwrap();
    assert!(row.is_open());
    hub.abandon_exec(&row.id, "the gate gave up on it").await.unwrap();
    let done = hub.wait_exec(&row.id, Duration::from_millis(1)).await.unwrap().expect("it ended");
    let output = done.output.unwrap();
    assert!(output.is_error && output.content.contains("the gate gave up on it"), "{}", output.content);
    // Asked again, it is answered as it ended, not queued for the worker.
    assert!(!hub.exec(new).await.unwrap().is_open());
    assert!(hub.store.open_execs(&id).await.unwrap().is_empty());
    // An exec that ended stays as it ended.
    hub.abandon_exec(&row.id, "again").await.unwrap();
    assert!(hub.store.exec(&row.id).await.unwrap().unwrap().output.unwrap().content.contains("gave up"));
    hub.store.close().await;
}

#[tokio::test]
async fn a_call_that_waits_for_its_tools_is_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let _session = hub.attach(&id, caps(true, true));
    let row = hub.exec(call(&id, "builder-01.r1.c1", "shell")).await.unwrap();
    let short = Duration::from_millis(50);
    assert!(hub.wait_exec(&row.id, short).await.unwrap().is_none());
    // Only the worker that has it may say so.
    hub.exec_waits("w-99", &row.id, 660).await;
    assert!(hub.wait_exec(&row.id, short).await.unwrap().is_none());
    hub.exec_waits(&id, &row.id, 660).await;
    let late = hub.wait_exec(&row.id, short);
    tokio::pin!(late);
    assert!(tokio::time::timeout(Duration::from_millis(500), &mut late).await.is_err(), "still waits");
    assert_eq!(hub.expire_execs(Duration::from_secs(120), Duration::ZERO).await.unwrap(), 0);
    hub.exec_done(&id, row.id.clone(), ToolOutput::ok("done"), 5).await;
    assert!(late.await.unwrap().is_some());
    assert!(hub.live().ends_by.is_empty());
    hub.store.close().await;
}

/// All who wait get the result as it is stored, from memory: here the store is told nothing of a
/// wait, and one that began after the end finds it there.
#[tokio::test]
async fn a_result_is_handed_to_everyone_who_waits() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let mut session = hub.attach(&id, caps(true, true));
    let row = hub.exec(call(&id, "builder-01.1.1.0", "shell")).await.unwrap();
    assert_eq!(row.state, ExecState::Sent);
    assert_eq!(hub.store.exec(&row.id).await.unwrap().unwrap(), row, "stored as sent, in one write");
    assert!(session.try_recv().is_ok() && session.try_recv().is_err(), "it goes once");

    let long = Duration::from_secs(30);
    let (one, two) = (hub.wait_exec(&row.id, long), hub.wait_exec(&row.id, long));
    let finish = async {
        while hub.live().waiting.get(&row.id).map_or(0, Vec::len) < 2 {
            tokio::task::yield_now().await;
        }
        hub.exec_done(&id, row.id.clone(), ToolOutput::ok("hi"), 7).await;
    };
    let (one, two, ()) = tokio::join!(one, two, finish);
    let (one, two) = (one.unwrap().unwrap(), two.unwrap().unwrap());
    assert_eq!(one, two);
    let stored = hub.store.exec(&row.id).await.unwrap().unwrap();
    assert_eq!((one.state, one.duration_ms, &one.output), (ExecState::Done, Some(7), &stored.output));
    assert_eq!(hub.wait_exec(&row.id, long).await.unwrap().unwrap(), stored, "it was over before");
    assert!(hub.live().flights.is_empty() && hub.live().waiting.is_empty());
    hub.store.close().await;
}

/// Whoever stops waiting is forgotten, and one that waits for a call that is given up hears it.
#[tokio::test]
async fn who_waits_for_a_call_that_is_given_up_hears_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let _session = hub.attach(&id, caps(true, true));
    let row = hub.exec(call(&id, "builder-01.1.1.0", "shell")).await.unwrap();
    assert!(hub.wait_exec(&row.id, Duration::from_millis(1)).await.unwrap().is_none());
    assert!(hub.live().waiting.is_empty(), "nobody waits any more");
    let give_up = async {
        while hub.live().waiting.is_empty() {
            tokio::task::yield_now().await;
        }
        hub.abandon_exec(&row.id, "the task was taken away").await.unwrap();
    };
    let (waited, ()) = tokio::join!(hub.wait_exec(&row.id, Duration::from_secs(30)), give_up);
    assert!(waited.unwrap().unwrap().output.unwrap().content.contains("taken away"));
    // Its result comes after all: it changes nothing, and nothing stays behind.
    hub.exec_done(&id, row.id.clone(), ToolOutput::ok("late"), 5).await;
    assert!(hub.store.exec(&row.id).await.unwrap().unwrap().output.unwrap().is_error);
    assert!(hub.live().flights.is_empty() && hub.live().waiting.is_empty());
    hub.store.close().await;
}

#[tokio::test]
async fn blocked_requests_of_a_sandboxed_call_are_recorded_for_its_agent() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let run = hub.store.current_run("linkshort").await.unwrap().id;
    let agent = andaime_store::NewAgent {
        id: "builder-01".into(),
        run_id: run,
        cluster: "build".into(),
        role: "builder".into(),
    };
    hub.store.upsert_agent(agent).await.unwrap();
    let _rx = hub.attach(&id, caps(true, true));
    let egress = |blocked: u64| {
        json!({"exit_code": 0, "egress": {
            "profile": "builders", "allowed": 4, "blocked": blocked, "blocked_hosts": ["evil.example:443"]
        }})
    };
    let done = |blocked: u64| ToolOutput::ok("ok").with_metadata(egress(blocked));
    for n in 1..=2 {
        hub.exec_in(call(&id, &format!("builder-01.1.{n}.0"), "shell"), Some(sandbox(Network::Proxy))).await.unwrap();
    }
    hub.exec_done(&id, "builder-01.1.1.0".into(), done(2), 5).await;
    hub.exec_done(&id, "builder-01.1.2.0".into(), done(0), 5).await;
    // A repeat of a result changes nothing.
    hub.exec_done(&id, "builder-01.1.1.0".into(), done(7), 5).await;
    // The owner's call runs as the worker: whatever it says, no agent's profile refused it.
    hub.exec(call(&id, "x_owner", "shell")).await.unwrap();
    hub.exec_done(&id, "x_owner".into(), done(9), 5).await;

    let rows = hub.store.blocked_requests(run, 10).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!(
        (row.exec_id.as_str(), row.agent_id.as_str(), row.profile.as_str()),
        ("builder-01.1.1.0", "builder-01", "builders")
    );
    assert_eq!((row.allowed, row.blocked, row.hosts.as_slice()), (4, 2, &["evil.example:443".to_owned()][..]));
    hub.store.close().await;
}

#[tokio::test]
async fn the_store_and_the_caller_get_a_results_pictures_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let _rx = hub.attach(&id, caps(false, false));
    hub.exec(call(&id, "x.1", "browse")).await.unwrap();
    hub.exec(call(&id, "x.2", "browse")).await.unwrap();
    let png = "iVBORw0KGgoAAAANSUhEUg==";
    let out = || {
        let picture = andaime_core::Picture::new("example.org", "image/png", png);
        ToolOutput::ok("The page.").with_images(vec![picture])
    };
    hub.exec_done(&id, "x.1".into(), out(), 5).await;
    let row = hub.wait_exec("x.1", Duration::from_secs(5)).await.unwrap().unwrap();
    let output = row.output.unwrap();
    assert!(output.images.is_empty() && output.content.contains("keeps no pictures"), "{output:?}");

    hub.set_pictures(Pictures::new(dir.path()));
    hub.exec_done(&id, "x.2".into(), out(), 5).await;
    let row = hub.wait_exec("x.2", Duration::from_secs(5)).await.unwrap().unwrap();
    let output = row.output.unwrap();
    assert_eq!(output.content, "The page.");
    let picture = &output.images[0];
    assert!(!picture.has_data() && picture.bytes == 16, "{picture:?}");
    let kept = hub.pictures().unwrap().read(picture.file.as_ref().unwrap()).await.unwrap();
    assert_eq!(kept.mime, "image/png");
    assert!(!serde_json::to_string(&output).unwrap().contains(png));
    hub.store.close().await;
}
