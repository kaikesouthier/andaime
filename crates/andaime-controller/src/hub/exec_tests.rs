//! Where a call goes, and what goes with it.

use super::*;
use crate::hub::testing::hub_with_worker;
use crate::hub::tests::{call, caps, sandbox};
use andaime_proto::Network;
use std::time::Duration;

#[tokio::test]
async fn an_exec_for_an_unknown_worker_is_refused_and_a_queued_one_waits() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let new = |worker_id: &str| NewExec {
        id: None,
        worker_id: worker_id.to_owned(),
        tool: "list".into(),
        input: serde_json::json!({}),
        cwd: None,
        timeout_secs: 5,
        requested_by: "test".into(),
    };
    assert!(matches!(hub.exec(new("w-99")).await, Err(HubError::NoSuchWorker(_))));
    // The worker is offline: the exec is stored, queued, and waits for it.
    let row = hub.exec(new(&id)).await.unwrap();
    assert!(row.is_open());
    let waited = hub.wait_exec(&row.id, Duration::from_millis(1)).await.unwrap();
    assert!(waited.is_none(), "no result yet");
    hub.store.close().await;
}

#[tokio::test]
async fn a_sandboxed_call_runs_in_the_workers_own_build_of_the_image() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let own = "andaime-sandbox:0.1.0-0123456789ab";
    let mut capabilities = caps(true, true);
    capabilities.sandbox.image = own.into();
    let mut session = hub.attach(&id, capabilities);
    let run = Sandbox { image: "andaime-sandbox:0.1.0".into(), ..sandbox(Network::Default) };
    hub.exec_in(call(&id, "builder-01.r1.c1", "shell"), Some(run)).await.unwrap();
    let sent = session.try_recv().unwrap();
    assert!(matches!(sent, ControllerMsg::Exec { sandbox: Some(s), .. } if s.image == own));
    hub.store.close().await;
}

/// The exec the worker got next: its sandbox and working directory.
fn sent(rx: &mut mpsc::Receiver<ControllerMsg>) -> (Option<Sandbox>, Option<String>) {
    match rx.try_recv() {
        Ok(ControllerMsg::Exec { sandbox, cwd, .. }) => (sandbox, cwd),
        other => panic!("expected an exec, got {other:?}"),
    }
}

#[tokio::test]
async fn an_agents_exec_goes_out_with_its_sandbox_every_time_and_the_owners_without() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let mut rx = hub.attach(&id, caps(true, true));
    let proxied = sandbox(Network::Proxy);
    let row = hub.exec_in(call(&id, "builder-01.1.1.0", "shell"), Some(proxied.clone())).await.unwrap();
    assert!(row.is_open());
    assert_eq!(sent(&mut rx), (Some(proxied.clone()), Some("agents/builder-01/T-001".into())));
    // The agent's repo call carries the sandbox too, and no working directory.
    hub.exec_in(call(&id, "builder-01.1.2.0", "repo"), Some(proxied.clone())).await.unwrap();
    assert_eq!(sent(&mut rx), (Some(proxied.clone()), None));
    // After a reconnect, what is open goes out again with its sandbox.
    hub.resend_open(&id, &[], false).await;
    assert_eq!(sent(&mut rx).0, Some(proxied.clone()));
    assert_eq!(sent(&mut rx).0, Some(proxied));
    // The owner's calls run as the worker.
    hub.exec(call(&id, "x_owner", "shell")).await.unwrap();
    assert_eq!(sent(&mut rx).0, None);
    hub.store.close().await;
}

#[tokio::test]
async fn a_worker_that_cannot_run_the_sandbox_gets_nothing_and_the_call_fails_unrun() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    // Sandboxes not ready: nothing goes out, and the agent hears why.
    let mut rx = hub.attach(&id, caps(false, false));
    let row = hub.exec_in(call(&id, "builder-01.1.1.0", "shell"), Some(sandbox(Network::Disabled))).await.unwrap();
    assert!(!row.is_open(), "it ended at once");
    let out = row.output.unwrap();
    assert!(out.is_error && out.content.contains("cannot run this agent's sandbox"), "{}", out.content);
    assert!(out.content.contains("not run"), "{}", out.content);
    assert!(rx.try_recv().is_err(), "never sent, so never run as the worker");
    // Ready without the egress proxy: a `proxy` sandbox waits for none, a `none` one goes.
    let mut rx = hub.attach(&id, caps(true, false));
    let row = hub.exec_in(call(&id, "builder-01.1.2.0", "shell"), Some(sandbox(Network::Proxy))).await.unwrap();
    assert!(row.output.unwrap().content.contains("egress proxy"));
    assert!(rx.try_recv().is_err());
    hub.exec_in(call(&id, "builder-01.1.3.0", "shell"), Some(sandbox(Network::Disabled))).await.unwrap();
    assert_eq!(sent(&mut rx).0, Some(sandbox(Network::Disabled)));
    // Queued while the worker was away, then it comes back unable: failed, not sent.
    hub.drop_connection(&id);
    let row = hub.exec_in(call(&id, "builder-01.1.4.0", "shell"), Some(sandbox(Network::Default))).await.unwrap();
    assert!(row.is_open(), "it waits for its worker");
    let mut rx = hub.attach(&id, caps(false, false));
    hub.resend_open(&id, &[], false).await;
    assert!(rx.try_recv().is_err());
    let row = hub.store.exec("builder-01.1.4.0").await.unwrap().unwrap();
    assert!(row.output.unwrap().content.contains("cannot run this agent's sandbox"));
    hub.store.close().await;
}
