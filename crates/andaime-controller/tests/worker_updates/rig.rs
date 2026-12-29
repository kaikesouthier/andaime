//! A controller with workers to update.

use crate::machine::{OLD, Vm, binary};
use crate::proxy::Proxy;
use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_controller::hub::{Hub, Rollout, WorkerUpdate};
use andaime_controller::releases::Releases;
use andaime_pki::WorkerIdentity;
use andaime_release::{Manifest, SecretKey, sign_release};
use andaime_store::{AttemptCarry, NewTask, Store, TaskData, WorkerState};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

pub(super) const PATIENCE: Duration = Duration::from_secs(60);

// ---- the controller ---------------------------------------------------------------------------------

pub(super) struct Rig {
    pub(super) dir: tempfile::TempDir,
    pub(super) public_key: PathBuf,
    key: SecretKey,
    pub(super) proxy: Arc<Proxy>,
    /// `None` only while it restarts.
    ctl: Option<Controller>,
    shutdown: CancellationToken,
    pub(super) vms: Vec<Arc<Vm>>,
}

async fn start(dir: &Path) -> (Controller, CancellationToken) {
    let mut cfg = Config::default();
    cfg.controller.data_dir = dir.join("controller");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.heartbeat_secs = 1;
    cfg.controller.offline_after_secs = 5;
    cfg.controller.release_key = dir.join("release.pub");
    let shutdown = CancellationToken::new();
    let cfg = cfg.validated().unwrap();
    (andaime_controller::start(cfg, Env::default(), shutdown.clone()).await.unwrap(), shutdown)
}

/// Waits until `ok` holds, checking again after every hub event.
pub(super) async fn until(hub: &Hub, what: &str, ok: impl AsyncFn(&Hub) -> bool) {
    let mut events = hub.subscribe();
    let wait = async {
        while !ok(hub).await {
            match events.recv().await {
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => panic!("the hub closed while waiting for {what}"),
            }
        }
    };
    let waited = tokio::time::timeout(PATIENCE, wait).await;
    assert!(waited.is_ok(), "timed out waiting for {what}: {:?}", hub.rollout().await);
}

impl Rig {
    /// A controller with `workers` connected through the proxy, all on the old build.
    pub(super) async fn new(workers: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let key = SecretKey::create(&dir.path().join("release.key")).unwrap();
        let public_key = dir.path().join("release.pub");
        fs::write(&public_key, key.public().to_string()).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&public_key, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        let (ctl, shutdown) = start(dir.path()).await;
        let proxy = Proxy::start(ctl.worker_addr).await;
        let mut rig = Self { dir, public_key, key, proxy, ctl: Some(ctl), shutdown, vms: Vec::new() };
        for n in 1..=workers {
            let (_, token) = rig.post("/api/tokens", None, json!({"uses": 1, "ttl_hours": 1})).await;
            let vm = Vm::new(&rig, &format!("vm-{n}"), token["token"].as_str().unwrap().to_owned());
            rig.vms.push(vm);
            until(&rig.ctl().hub, "a new worker", async |h| h.live_workers().len() == n).await;
        }
        assert_eq!(rig.builds(), vec![OLD; workers]);
        rig
    }

    /// Signs a release and stores it, as `andaime release sign` and `add` do.
    pub(super) fn release(&self, version: &str, build: u64, more: &str) -> Manifest {
        let built = self.dir.path().join(format!("built-{build}"));
        fs::write(&built, binary(version, build, more)).unwrap();
        let out = self.dir.path().join(format!("signed-{build}"));
        sign_release(&self.key, &built, &out, build).unwrap();
        Releases::new(&self.ctl().data_dir, &self.public_key).add(&out).unwrap()
    }

    /// The build each connected worker says it runs, by id.
    pub(super) fn builds(&self) -> Vec<u64> {
        self.ctl().hub.live_workers().iter().map(|w| w.capabilities.build.build).collect()
    }

    pub(super) async fn restart_controller(&mut self) {
        self.stop_controller().await;
        self.start_controller().await;
    }

    pub(super) async fn start_controller(&mut self) {
        let (ctl, shutdown) = start(self.dir.path()).await;
        // It has another port now: the workers find it through the proxy.
        self.proxy.controller.send_replace(ctl.worker_addr);
        (self.ctl, self.shutdown) = (Some(ctl), shutdown);
    }

    pub(super) async fn stop_controller(&mut self) {
        self.shutdown.cancel();
        tokio::time::timeout(PATIENCE, self.ctl.take().unwrap().join()).await.unwrap();
    }

    pub(super) fn ctl(&self) -> &Controller {
        self.ctl.as_ref().unwrap()
    }

    pub(super) async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let http = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([reqwest::Certificate::from_pem(self.ctl().ca_pem.as_bytes()).unwrap()])
            .build()
            .unwrap();
        let request = http.request(method, format!("https://127.0.0.1:{}{path}", self.ctl().panel_addr.port()));
        let request = match cookie {
            Some(cookie) => request.header("cookie", cookie),
            None => request.header("authorization", format!("Bearer {}", self.ctl().owner_token)),
        };
        let request = if let Some(body) = body { request.json(&body) } else { request };
        let answer = request.send().await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap_or(Value::Null))
    }

    pub(super) async fn get(&self, path: &str) -> Value {
        let (status, answer) = self.call(reqwest::Method::GET, path, None, None).await;
        assert_eq!(status, 200, "{path}: {answer}");
        answer
    }

    pub(super) async fn post(&self, path: &str, cookie: Option<&str>, body: Value) -> (u16, Value) {
        self.call(reqwest::Method::POST, path, cookie, Some(body)).await
    }

    pub(super) async fn update(&self, body: Value) {
        let (status, answer) = self.post("/api/updates", None, body).await;
        assert_eq!(status, 200, "{answer}");
    }

    /// The roll-out, once it has ended.
    pub(super) async fn ended(&self) -> Rollout {
        until(&self.ctl().hub, "the end of the roll-out", async |h| {
            h.rollout().await.unwrap().is_some_and(|r| r.ended_at.is_some())
        })
        .await;
        self.ctl().hub.rollout().await.unwrap().unwrap()
    }

    pub(super) async fn in_service(&self, worker: &str) {
        until(&self.ctl().hub, "the worker to be back in service", async |h| {
            let row = self.ctl().store.worker(worker).await.unwrap().unwrap();
            !row.draining && row.state == WorkerState::Online && h.live_workers().iter().any(|w| w.id == worker)
        })
        .await;
    }

    /// Asks the worker port for a release's binary with `vm`'s certificate.
    pub(super) async fn fetch(&self, vm: &Vm, sha256: &str) -> Result<u16, reqwest::Error> {
        let identity = WorkerIdentity::load(&vm.paths.worker_data).unwrap().unwrap();
        let pem = format!("{}{}", identity.cert_pem, identity.key_pem);
        let http = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([reqwest::Certificate::from_pem(self.ctl().ca_pem.as_bytes()).unwrap()])
            .identity(reqwest::Identity::from_pem(pem.as_bytes()).unwrap())
            .build()
            .unwrap();
        let url = format!("https://127.0.0.1:{}/v1/release/{sha256}", self.ctl().worker_addr.port());
        Ok(http.get(url).send().await?.status().as_u16())
    }

    pub(super) async fn end(mut self) {
        for vm in &self.vms {
            vm.turn_off().await;
        }
        self.stop_controller().await;
    }
}

pub(super) fn states(rollout: &Rollout) -> Vec<WorkerUpdate> {
    rollout.workers.iter().map(|w| w.state).collect()
}

pub(super) fn texts(rollout: &Rollout) -> Vec<&str> {
    rollout.workers.iter().map(|w| w.text.as_str()).collect()
}

/// Has the `n`th merge check run on `worker`, and says which it is.
pub(super) async fn merge_check(store: &Store, worker: &str, n: u32) -> i64 {
    let run = store.current_run("p").await.unwrap().id;
    let task = NewTask {
        key: format!("change-{n}"),
        cluster: "core".into(),
        title: "A change".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    };
    let task = store.add_tasks(run, vec![task]).await.unwrap().unwrap().remove(0);
    let gate = store.gate_enter(run, &task).await.unwrap();
    let (dir, branch) = (format!("dir-{n}"), format!("branch-{n}"));
    let claimed =
        store.claim_gate_attempt(gate, 0, n, worker, &dir, &branch, "plan", "", AttemptCarry::default()).await;
    claimed.unwrap().unwrap().id
}
