//! Who is let in, and what the hub tells of its workers.

use super::output::{LIVE_OUTPUT_BYTES, LIVE_OUTPUT_EXECS};
use super::testing::hub_with_worker;
use super::*;
use crate::sandbox::DEFAULT_IMAGE;
use crate::serve::Peer;
use andaime_proto::{EgressProfile, Network, PROTOCOL_VERSION, Sandbox, SandboxCaps};
use andaime_store::NewExec;
use serde_json::json;

#[test]
fn live_output_keeps_the_tail_of_a_bounded_number_of_execs() {
    let mut live = LiveOutput::default();
    live.push("x", &"é".repeat(LIVE_OUTPUT_BYTES));
    live.push("x", "end");
    let tail = &live.tails["x"];
    assert!(tail.len() <= LIVE_OUTPUT_BYTES && tail.ends_with("end"));
    for i in 0..LIVE_OUTPUT_EXECS + 5 {
        live.push(&format!("e{i}"), "x");
    }
    assert_eq!(live.tails.len(), LIVE_OUTPUT_EXECS);
    assert!(!live.tails.contains_key("x"), "the oldest exec goes first");
    live.remove("e10");
    assert_eq!(live.order.len(), LIVE_OUTPUT_EXECS - 1);
}

fn peer(fingerprint: Option<&str>) -> Peer {
    Peer { addr: "127.0.0.1:9".parse().unwrap(), cert_fingerprint: fingerprint.map(str::to_owned), cert_key: None }
}

#[tokio::test]
async fn only_an_enrolled_unrevoked_certificate_is_admitted() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let fp = format!("fp-{id}");
    assert_eq!(hub.admit(PROTOCOL_VERSION, &peer(Some(&fp))).await, Ok(id.clone()));
    assert!(hub.admit(PROTOCOL_VERSION, &peer(None)).await.unwrap_err().contains("certificate is required"));
    assert!(hub.admit(PROTOCOL_VERSION, &peer(Some("fp-x"))).await.unwrap_err().contains("does not belong"));
    assert!(hub.admit(PROTOCOL_VERSION + 1, &peer(Some(&fp))).await.unwrap_err().contains("not supported"));
    assert!(hub.revoke(&id).await.unwrap());
    assert!(!hub.revoke("w-99").await.unwrap());
    assert!(hub.admit(PROTOCOL_VERSION, &peer(Some(&fp))).await.unwrap_err().contains("revoked"));
    hub.store.close().await;
}

pub(super) fn sandbox(network: Network) -> Sandbox {
    let egress =
        (network == Network::Proxy).then(|| EgressProfile { name: "builders".into(), allow: vec!["pypi.org".into()] });
    Sandbox {
        name: "builder-01".into(),
        dir: "agents/builder-01".into(),
        image: DEFAULT_IMAGE.into(),
        cpus: 2.0,
        memory_mb: 4096,
        pids: 512,
        network,
        egress,
    }
}

pub(super) fn caps(ready: bool, egress: bool) -> Capabilities {
    let sandbox = SandboxCaps { ready, image: DEFAULT_IMAGE.into(), egress, ..SandboxCaps::default() };
    Capabilities { sandbox, ..Capabilities::default() }
}

pub(super) fn call(worker_id: &str, id: &str, tool: &str) -> NewExec {
    NewExec {
        id: Some(id.into()),
        worker_id: worker_id.to_owned(),
        tool: tool.into(),
        input: json!({"command": "pytest"}),
        cwd: (tool != "repo").then(|| "agents/builder-01/T-001".into()),
        timeout_secs: 60,
        requested_by: "builder-01".into(),
    }
}

#[tokio::test]
async fn a_heartbeat_does_not_wake_the_scheduler_but_a_drain_does() {
    use crate::run::host::{HubLink, WorkerLink};
    use futures::{FutureExt, StreamExt};
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let _session = hub.attach(&id, Capabilities::default());
    let mut changes = HubLink::new(Arc::clone(&hub)).changes();
    // What a heartbeat sends.
    hub.emit(HubEvent::Workers);
    assert!(changes.next().now_or_never().is_none(), "the same workers can do the same");
    hub.drain(&id, true).await.unwrap();
    assert!(changes.next().now_or_never().is_some(), "it takes no new work now");
    hub.store.close().await;
}

#[tokio::test]
async fn draining_and_undraining_an_offline_worker_updates_its_state_and_wakes_listeners() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let mut events = hub.subscribe();
    assert!(!hub.drain(&id, true).await.unwrap(), "not connected");
    let w = hub.store.worker(&id).await.unwrap().unwrap();
    assert!(w.draining);
    assert_eq!(w.state, WorkerState::Draining, "its stored state is no longer stale");
    assert!(matches!(events.try_recv(), Ok(HubEvent::Workers)), "subscribers are woken");
    assert!(!hub.drain(&id, false).await.unwrap(), "still not connected");
    let w = hub.store.worker(&id).await.unwrap().unwrap();
    assert!(!w.draining);
    assert_eq!(w.state, WorkerState::Offline, "an offline worker is not shown online");
    assert!(matches!(events.try_recv(), Ok(HubEvent::Workers)));
    hub.store.close().await;
}

#[tokio::test]
async fn sandboxes_are_removed_only_on_workers_that_run_them() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    assert!(!hub.remove_sandbox(&id, "builder-01").await, "not connected");
    let mut rx = hub.attach(&id, caps(false, false));
    assert!(!hub.remove_sandbox(&id, "builder-01").await, "an older worker cannot read the message");
    assert!(rx.try_recv().is_err());
    let mut rx = hub.attach(&id, caps(true, false));
    assert!(hub.remove_sandbox(&id, "builder-01").await);
    assert_eq!(rx.try_recv().unwrap(), ControllerMsg::RemoveSandbox { name: "builder-01".into() });
    hub.store.close().await;
}

#[tokio::test]
async fn egress_totals_add_up_the_connected_workers_heartbeats() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, id) = hub_with_worker(dir.path()).await;
    let _a = hub.attach(&id, caps(true, true));
    let _b = hub.attach("w-other", caps(true, true));
    for (w, allowed, blocked) in [(id.as_str(), 5, 1), ("w-other", 2, 3)] {
        if let Some(c) = hub.conns().get_mut(w) {
            c.load.egress = EgressTotals { allowed, blocked };
        }
    }
    assert_eq!(hub.egress_totals(), EgressTotals { allowed: 7, blocked: 4 });
    hub.drop_connection("w-other");
    assert_eq!(hub.egress_totals(), EgressTotals { allowed: 5, blocked: 1 });
    hub.store.close().await;
}

#[test]
fn names_are_cleaned_and_fall_back_to_the_host_name() {
    let caps = Capabilities { hostname: "host-1".into(), ..Capabilities::default() };
    assert_eq!(clean_name("  ", &caps), "host-1");
    assert_eq!(clean_name("a\u{7}b", &caps), "ab");
    assert_eq!(clean_name(&"n".repeat(200), &caps).len(), MAX_NAME_CHARS);
}
