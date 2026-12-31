//! End-to-end worker recovery: version capture, live doctor, self-healing workspace repair
//! through the durable operation state machine, and automatic quarantine after repeated faults
//! with an automatic repair + verified undrain. Runs a real controller and a real worker over
//! loopback; no SSH, no Docker.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_controller::hub::Hub;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(30);

fn config(dir: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.controller.data_dir = dir.join("controller");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.heartbeat_secs = 1;
    cfg.controller.offline_after_secs = 5;
    cfg.validated().unwrap()
}

async fn start(dir: &Path) -> (Controller, CancellationToken) {
    let shutdown = CancellationToken::new();
    (andaime_controller::start(config(dir), Env::default(), shutdown.clone()).await.unwrap(), shutdown)
}

async fn stop(ctl: Controller, shutdown: &CancellationToken) {
    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.unwrap();
}

/// Waits until `ok` holds, checking again after every hub event.
async fn until(hub: &Hub, what: &str, ok: impl AsyncFn(&Hub) -> bool) {
    let mut events = hub.subscribe();
    let wait = async {
        while !ok(hub).await {
            match events.recv().await {
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => panic!("the hub closed while waiting for {what}"),
            }
        }
    };
    tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

struct Panel {
    http: reqwest::Client,
    base: String,
    auth: String,
}

impl Panel {
    fn new(ctl: &Controller) -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([reqwest::Certificate::from_pem(ctl.ca_pem.as_bytes()).unwrap()])
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        Self {
            http,
            base: format!("https://127.0.0.1:{}", ctl.panel_addr.port()),
            auth: format!("Bearer {}", ctl.owner_token),
        }
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r = self
            .http
            .post(format!("{}{path}", self.base))
            .header("authorization", &self.auth)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    async fn token(&self) -> String {
        let (_, t) = self.post("/api/tokens", json!({"uses": 1, "ttl_hours": 1})).await;
        t["token"].as_str().unwrap().to_owned()
    }
}

fn worker_config(ctl: &Controller, dir: &Path, name: &str, token: &str) -> andaime_worker::WorkerConfig {
    andaime_worker::WorkerConfig {
        controller: format!("127.0.0.1:{}", ctl.worker_addr.port()),
        token: Some(token.to_owned()),
        data_dir: dir.join(name).join("data"),
        workspace: dir.join(name).join("workspace"),
        name: name.to_owned(),
        labels: vec![],
        slots: 2,
        services_port: 0,
    }
}

fn find_named(root: &Path, name: &str) -> Option<std::path::PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.filter_map(Result::ok) {
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_file() && entry.file_name() == name {
                return Some(entry.path());
            }
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    None
}

async fn wait_online(ctl: &Controller) {
    until(&ctl.hub, "worker online", async |h| h.live_workers().len() == 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_version_doctor_and_repair_operation_preserve_and_heal_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let token = panel.token().await;
    let wcfg = worker_config(&ctl, dir.path(), "w", &token);
    let workspace = wcfg.workspace.clone();
    let worker = tokio::spawn(andaime_worker::run(wcfg, shutdown.clone()));
    wait_online(&ctl).await;
    let id = ctl.hub.live_workers()[0].id.clone();

    // The worker's version is captured and stored (not discarded).
    until(&ctl.hub, "worker version stored", async |_| {
        ctl.store.worker_version(&id).await.ok().flatten().as_deref() == Some(env!("CARGO_PKG_VERSION"))
    })
    .await;

    // A corrupt/unreadable agent checkout (files, no git directory) is reported by the doctor.
    let checkout = workspace.join("agents/a/T-9");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(checkout.join("mine.txt"), "unpushed work\n").unwrap();
    let report = ctl.hub.worker_doctor(&id).await.unwrap();
    assert_eq!(report["workspace"], true, "{report}");
    assert_eq!(report["ok"], false, "{report}");
    assert!(
        report["problems"].as_array().unwrap().iter().any(|p| p.as_str().unwrap().contains("agents/a/T-9")),
        "{report}"
    );
    assert_eq!(report["toolchain"]["git"]["present"], true, "{report}");
    let stored = ctl.store.worker_doctor(&id).await.unwrap().unwrap();
    assert!(stored["at"].as_i64().is_some(), "{stored}");

    // The durable repair lifecycle: drain -> evacuate -> repair workspace -> verify -> undrain.
    let op = ctl.hub.request_worker_operation(&id, "repair", json!({"reason": "test"})).await.unwrap();
    let op_id = op["id"].as_str().unwrap().to_owned();
    until(&ctl.hub, "repair operation done", async |_| {
        ctl.hub.worker_operation(&op_id).await.ok().flatten().is_some_and(|o| o["state"] == "done")
    })
    .await;
    let done = ctl.hub.worker_operation(&op_id).await.unwrap().unwrap();
    let steps: Vec<&str> = done["steps"].as_array().unwrap().iter().filter_map(|s| s["step"].as_str()).collect();
    for step in ["drain", "evacuate", "repair_workspace", "verify", "undrain"] {
        assert!(steps.contains(&step), "missing step {step}: {done}");
    }
    // No work was deleted: the corrupt checkout was quarantined with its files and a manifest.
    assert!(!checkout.exists(), "the corrupt checkout was moved aside");
    assert!(find_named(&workspace.join(".andaime-quarantine"), "mine.txt").is_some(), "quarantined files kept");
    assert!(find_named(&workspace.join(".andaime-quarantine"), "T-9.manifest.json").is_some(), "manifest kept");
    // The worker is undrained and healthy after the verified repair.
    let w = ctl.store.worker(&id).await.unwrap().unwrap();
    assert!(!w.draining, "{w:?}");
    let after = ctl.hub.worker_doctor(&id).await.unwrap();
    assert_eq!(after["ok"], true, "{after}");
    assert!(!ctl.hub.worker_quarantined(&id).await);

    stop(ctl, &shutdown).await;
    tokio::time::timeout(PATIENCE, worker).await.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_hard_faults_auto_quarantine_and_auto_repair_restore_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (ctl, shutdown) = start(dir.path()).await;
    let panel = Panel::new(&ctl);
    let token = panel.token().await;
    let worker = tokio::spawn(andaime_worker::run(worker_config(&ctl, dir.path(), "w", &token), shutdown.clone()));
    wait_online(&ctl).await;
    let id = ctl.hub.live_workers()[0].id.clone();

    // One hard fault is recorded; the second quarantines, drains and queues an automatic repair.
    ctl.hub.record_worker_fault(&id, "git_unreadable", true, "test", "broken reflog").await;
    assert!(!ctl.hub.worker_quarantined(&id).await);
    ctl.hub.record_worker_fault(&id, "checkout_corrupt", true, "builder-01", "no usable git directory").await;
    assert!(ctl.hub.worker_quarantined(&id).await, "two hard faults quarantine");
    let faults = ctl.hub.worker_faults(&id).await.unwrap();
    assert_eq!(faults.len(), 2, "{faults:?}");
    let events = ctl.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("quarantined: 2 worker faults")), "{events:?}");

    // The background operation pass repairs, verifies, clears the quarantine and undrains it.
    until(&ctl.hub, "automatic repair undrains the worker", async |_| {
        !ctl.hub.worker_quarantined(&id).await
            && ctl.store.worker(&id).await.ok().flatten().is_some_and(|w| !w.draining)
            && ctl
                .hub
                .worker_operations(&id)
                .await
                .ok()
                .is_some_and(|ops| ops.iter().any(|o| o["kind"] == "repair" && o["state"] == "done"))
    })
    .await;
    let events = ctl.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("quarantine cleared")), "{events:?}");
    assert!(
        ctl.hub.worker_faults(&id).await.unwrap().is_empty(),
        "the faults the verified repair fixed are cleared, so the worker starts with a fresh window"
    );

    stop(ctl, &shutdown).await;
    tokio::time::timeout(PATIENCE, worker).await.unwrap().unwrap().unwrap();
}
