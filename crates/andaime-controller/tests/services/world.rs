//! A controller with the services in its settings.

use crate::stand_in::{Asked, log, service};
use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_pki::WorkerIdentity;
use andaime_store::NewExec;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(super) const PATIENCE: Duration = Duration::from_secs(40);
pub(super) const CENSUS_KEY: &str = "cen_live_7d1c5ecre7a94be0";
pub(super) const PVE_SECRET: &str = "5ecre7aa-0b1c-4d2e-9f3e-77aa88bb99cc";

// ---- the controller and the worker ---------------------------------------------------------------------

pub(super) struct World {
    dir: tempfile::TempDir,
    pub(super) ctl: Controller,
    pub(super) stop: CancellationToken,
    pub(super) census: Asked,
    pub(super) proxmox: Asked,
}

/// Both services as an owner would name them, with the addresses of those that stand in.
fn config(dir: &Path, census: &str, proxmox: &str, print: &str) -> Config {
    let header = dir.join("bookshop-proxmox.header");
    std::fs::write(&header, format!("Authorization: PVEAPIToken=tester@pve!andaime={PVE_SECRET}\n")).unwrap();
    let text = format!(
        r#"
        [services.census]
        url = "{census}"
        projects = ["fieldwork"]
        env = "CENSUS_URL"
        about = "Counts of companies."
        header = "X-API-Key"
        key_env = "CENSUS_API_KEY"
        allow = ["GET /api/v1/count"]
        at_once = 2
        per_day = 3

        [services.proxmox]
        url = "{proxmox}"
        projects = ["bookshop", "second"]
        env = "PROXMOX_URL"
        about = "A real Proxmox for tests."
        header_file = '{}'
        cert_sha256 = "{print}"
        allow = ["GET /api2/json/**", "* /api2/json/nodes/*/qemu/**", "POST /api2/json/nodes/*/storage/*/upload"]
        max_body_kb = 65536
        [[services.proxmox.places]]
        ids = "9100-9119"
        "#,
        header.display()
    );
    let mut cfg = Config::parse(&text).unwrap();
    cfg.controller.data_dir = dir.join("controller");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    // The scripted worker sends no heartbeat.
    cfg.controller.offline_after_secs = 600;
    cfg.validated().unwrap()
}

impl World {
    pub(super) async fn start() -> Self {
        log();
        let dir = tempfile::tempdir().unwrap();
        let (census_url, _, census) = service(false).await;
        let (proxmox_url, print, proxmox) = service(true).await;
        let cfg = config(dir.path(), &census_url, &proxmox_url, &print);
        let env = Env::new(HashMap::from([("CENSUS_API_KEY".to_owned(), CENSUS_KEY.to_owned())]));
        let stop = CancellationToken::new();
        let ctl = andaime_controller::start(cfg, env, stop.clone()).await.unwrap();
        Self { dir, ctl, stop, census, proxmox }
    }

    /// The settings of a worker `name`, with a token to enroll with.
    pub(super) async fn worker(&self, name: &str) -> andaime_worker::WorkerConfig {
        let http = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([reqwest::Certificate::from_pem(self.ctl.ca_pem.as_bytes()).unwrap()])
            .build()
            .unwrap();
        let asked = http
            .post(format!("https://127.0.0.1:{}/api/tokens", self.ctl.panel_addr.port()))
            .bearer_auth(&self.ctl.owner_token)
            .json(&json!({"uses": 1, "ttl_hours": 1}));
        let answer: Value = asked.send().await.unwrap().json().await.unwrap();
        andaime_worker::WorkerConfig {
            controller: format!("127.0.0.1:{}", self.ctl.worker_addr.port()),
            token: Some(answer["token"].as_str().unwrap().to_owned()),
            data_dir: self.dir.path().join(name).join("data"),
            workspace: self.dir.path().join(name).join("workspace"),
            name: name.to_owned(),
            labels: vec![],
            slots: 4,
            services_port: 0,
        }
    }

    pub(super) async fn enroll(&self, name: &str) -> WorkerIdentity {
        let cfg = self.worker(name).await;
        let executor = andaime_worker::executor::Executor::new(&cfg.data_dir, &cfg.workspace).unwrap();
        andaime_worker::enroll(&cfg, cfg.token.as_deref().unwrap(), &executor).await.unwrap()
    }

    /// Starts a command of `project`, as an agent or the gate does.
    pub(super) async fn command(&self, project: &str, worker: &str, id: &str, command: &str) {
        let run = self.ctl.store.current_run(project).await.unwrap().id;
        let new = NewExec {
            id: Some(id.to_owned()),
            worker_id: worker.to_owned(),
            tool: "shell".into(),
            input: json!({"command": command}),
            cwd: None,
            timeout_secs: 60,
            requested_by: "builder-01".into(),
        };
        self.ctl.hub.exec_of(Some(run), new, None).await.unwrap();
    }

    /// Stops the controller, then looks through all that it and the workers wrote and logged for
    /// the keys and `tokens`.
    pub(super) async fn nothing_leaked(self, tokens: &[&str]) {
        self.stop.cancel();
        tokio::time::timeout(PATIENCE, self.ctl.join()).await.expect("the controller stops");
        let mut dirs: Vec<PathBuf> = vec![self.dir.path().to_owned()];
        let mut looked = 0;
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if !path.ends_with("bookshop-proxmox.header") {
                    let bytes = std::fs::read(&path).unwrap();
                    looked += 1;
                    for secret in [CENSUS_KEY, PVE_SECRET].iter().chain(tokens) {
                        assert!(!holds(&bytes, secret), "{secret} is in {}", path.display());
                    }
                }
            }
        }
        assert!(looked >= 5, "the store, the keys and the certificates: {looked}");
        let logged = log().0.lock().unwrap().clone();
        assert!(holds(&logged, "relaying services"), "this sees what is logged");
        for secret in [CENSUS_KEY, PVE_SECRET].iter().chain(tokens) {
            assert!(!holds(&logged, secret), "{secret} is in the log");
        }
    }
}

pub(super) fn holds(all: &[u8], what: &str) -> bool {
    all.windows(what.len()).any(|w| w == what.as_bytes())
}
