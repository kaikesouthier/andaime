//! Where a call goes, and what goes with it.

use super::*;
use crate::hub::testing::hub_with_worker;
use crate::hub::tests::{call, caps, sandbox};
use andaime_proto::{Capabilities, Network};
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

/// Finished tasks are cleared away from a quarantined worker too (its disk is what needs the
/// room), while normal work still waits for it to be repaired and undrained.
#[tokio::test]
async fn finished_tasks_are_cleared_from_a_quarantined_worker_but_normal_work_waits() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    hub.stop_operations();
    let mut capabilities = caps(true, true);
    capabilities.task_cleanup_draining = true;
    let mut rx = hub.attach(&id, capabilities);
    hub.record_worker_fault(&id, "git_unreadable", true, "a", "broken reflog").await;
    hub.record_worker_fault(&id, "checkout_corrupt", true, "b", "no usable git directory").await;
    assert!(hub.worker_quarantined(&id).await);
    let tidy = NewExec {
        id: Some("tidy.list.1".into()),
        worker_id: id.clone(),
        tool: "repo".into(),
        input: serde_json::json!({"action": "task_checkouts", "min_age_secs": 300}),
        cwd: None,
        timeout_secs: 60,
        requested_by: "gate".into(),
    };
    let row = hub.exec(tidy).await.unwrap();
    assert!(row.is_open());
    let sent = std::iter::from_fn(|| rx.try_recv().ok()).find(|m| matches!(m, ControllerMsg::Exec { .. }));
    assert!(matches!(&sent, Some(ControllerMsg::Exec { tool, .. }) if tool == "repo"), "tidy reaches it: {sent:?}");
    let normal = hub.exec_in(call(&id, "builder-01.1.1.0", "shell"), Some(sandbox(Network::Disabled))).await.unwrap();
    assert!(normal.is_open());
    let leaked = std::iter::from_fn(|| rx.try_recv().ok()).find(|m| matches!(m, ControllerMsg::Exec { .. }));
    assert!(leaked.is_none(), "normal work is not sent to a quarantined worker, got {leaked:?}");
    hub.store.close().await;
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
async fn tidying_and_guarded_cleanup_reach_a_quarantined_worker_while_other_work_waits() {
    fn received(rx: &mut mpsc::Receiver<ControllerMsg>) -> Option<String> {
        while let Ok(msg) = rx.try_recv() {
            if let ControllerMsg::Exec { input, .. } = msg {
                return Some(input["action"].as_str().unwrap_or_default().to_owned());
            }
        }
        None
    }
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let mut rx = hub.attach(
        &id,
        Capabilities {
            tools: vec!["repo".into()],
            task_cleanup: true,
            task_cleanup_draining: true,
            gate_cleanup: true,
            ..caps(true, true)
        },
    );
    hub.record_worker_fault(&id, "git_unreadable", true, "gate", "broken reflog").await;
    hub.record_worker_fault(&id, "checkout_corrupt", true, "builder-01", "no usable git directory").await;
    assert!(hub.worker_quarantined(&id).await, "two hard faults quarantine it");
    let tidy = NewExec {
        id: Some("tidy.1".into()),
        worker_id: id.clone(),
        tool: "repo".into(),
        input: serde_json::json!({"action": "task_checkouts", "min_age_secs": 300}),
        cwd: None,
        timeout_secs: 60,
        requested_by: "controller".into(),
    };
    hub.exec(tidy).await.unwrap();
    assert_eq!(received(&mut rx).as_deref(), Some("task_checkouts"), "tidy still runs on a quarantined worker");
    let clean = NewExec {
        id: Some("clean.1".into()),
        worker_id: id.clone(),
        tool: "repo".into(),
        input: serde_json::json!({"action": "clean_gate", "dir": "gate-attempts/demo/1.0.a", "min_age_secs": 60}),
        cwd: None,
        timeout_secs: 60,
        requested_by: "gate".into(),
    };
    hub.exec(clean).await.unwrap();
    assert_eq!(received(&mut rx).as_deref(), Some("clean_gate"), "gate cleanup still runs too");
    let clean_one = NewExec {
        id: Some("clean.2".into()),
        worker_id: id.clone(),
        tool: "repo".into(),
        input: serde_json::json!({"action": "clean_checkout", "dir": "agents/builder-01/T-001", "min_age_secs": 60}),
        cwd: None,
        timeout_secs: 60,
        requested_by: "controller".into(),
    };
    hub.exec(clean_one).await.unwrap();
    assert_eq!(received(&mut rx).as_deref(), Some("clean_checkout"), "one guarded clean_checkout still runs");
    // Ordinary gate work still waits on a quarantined worker.
    let shell = call(&id, "gate.T-001.shell", "shell");
    let row = hub.exec(shell).await.unwrap();
    assert!(row.is_open());
    assert_eq!(received(&mut rx), None, "ordinary work is not sent while quarantined");
    hub.store.close().await;
}

#[tokio::test]
async fn revoking_a_connected_worker_fails_its_open_call_and_refuses_new_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let mut rx = hub.attach(&id, caps(true, true));
    let open = hub.exec_in(call(&id, "builder-01.1.1.0", "shell"), None).await.unwrap();
    assert!(open.is_open());
    assert!(matches!(rx.try_recv(), Ok(ControllerMsg::Exec { .. })), "it went out while connected");
    assert!(hub.revoke(&id).await.unwrap());
    assert!(rx.try_recv().is_err(), "the revoked connection gets nothing more");
    let failed = hub.store.exec(&open.id).await.unwrap().unwrap();
    assert_eq!(failed.state, andaime_store::ExecState::Failed);
    assert!(failed.output.unwrap().content.contains("revoked"));
    assert!(hub.store.open_execs(&id).await.unwrap().is_empty());
    let refused = hub.exec_in(call(&id, "builder-01.1.2.0", "shell"), None).await;
    assert!(matches!(refused, Err(HubError::Revoked(_))), "{refused:?}");
    assert!(rx.try_recv().is_err(), "nothing is sent to a revoked worker");
    assert!(hub.store.open_execs(&id).await.unwrap().is_empty());
    hub.store.close().await;
}

#[tokio::test]
async fn a_revoked_worker_is_refused_in_the_store_write_even_with_a_live_looking_connection() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    assert!(hub.revoke(&id).await.unwrap());
    // A connection that slipped in after the revocation, as a cloned sender could: the check
    // inside the insert refuses the exec, so nothing goes out and no row is left open.
    let mut rx = hub.attach(&id, caps(true, true));
    let err = hub.exec_in(call(&id, "builder-01.1.1.0", "shell"), None).await;
    assert!(matches!(err, Err(HubError::Revoked(_))), "{err:?}");
    assert!(rx.try_recv().is_err(), "never sent");
    assert!(hub.store.open_execs(&id).await.unwrap().is_empty());
    hub.store.close().await;
}

#[tokio::test]
async fn an_exec_racing_a_revoke_leaves_no_open_exec() {
    for i in 0..6 {
        let dir = tempfile::tempdir().unwrap();
        let (hub, id) = hub_with_worker(dir.path()).await;
        let _rx = hub.attach(&id, caps(true, true));
        let (hub1, id1) = (Arc::clone(&hub), id.clone());
        let exec =
            tokio::spawn(async move { hub1.exec_in(call(&id1, &format!("builder-01.1.{i}.0"), "shell"), None).await });
        let (hub2, id2) = (Arc::clone(&hub), id.clone());
        let revoke = tokio::spawn(async move { hub2.revoke(&id2).await });
        let (made, revoked) = if i % 2 == 0 {
            let made = exec.await.unwrap();
            let revoked = revoke.await.unwrap();
            (made, revoked)
        } else {
            let revoked = revoke.await.unwrap();
            let made = exec.await.unwrap();
            (made, revoked)
        };
        assert!(revoked.unwrap(), "the worker was there to revoke");
        assert!(hub.store.open_execs(&id).await.unwrap().is_empty(), "no open exec after the race (iteration {i})");
        match made {
            Ok(row) => {
                let stored = hub.store.exec(&row.id).await.unwrap().unwrap();
                assert!(!stored.is_open(), "whatever was accepted is failed by the revoke");
            }
            Err(HubError::Revoked(_)) => {}
            other => panic!("unexpected: {other:?}"),
        }
        hub.store.close().await;
    }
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
