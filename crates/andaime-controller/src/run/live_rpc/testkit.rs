//! A panel with a run, and a socket to it, for the tests of this folder.

use crate::auth::{Principal, Via};
use crate::config::Config;
use crate::git::Repos;
use crate::hub::Hub;
use crate::overview::OverviewSource;
use crate::panel::PanelState;
use crate::run::budget::utc_day;
use crate::run::{Check, Cluster, ModelRole, Models, RunCtx, RunSettings, Spend, SpendState, Unavailable};
use andaime_agent::{LadderConfig, Playbook, Role, Routes};
use andaime_core::{ChatMessage, Usage, UsageRole};
use andaime_store::{NewAgent, NewTask, Store, TaskData};
use axum::http::{Extensions, HeaderMap, header};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "test-owner-token-0123456789abcdef";

struct TestModels;

impl Models for TestModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }
    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}
    fn spend(&self) -> Vec<Spend> {
        vec![Spend {
            provider: "deepseek".into(),
            day: utc_day(0),
            dollars: 1.0,
            target: 2.0,
            cap: 3.0,
            balance: None,
            balance_shared: true,
            balance_floor: None,
            state: SpendState::Normal,
        }]
    }
}

fn settings() -> RunSettings {
    RunSettings {
        project: "demo".into(),
        goal: "a shop".into(),
        standards: None,
        pages: crate::run::pages::Pages::default(),
        done_test: None,
        checks: vec![Check {
            name: "Unit".into(),
            command: "cargo test".into(),
            timeout_secs: 600,
            ..Check::default()
        }],
        clusters: vec![Cluster {
            id: "store".into(),
            role: Role::Builder,
            agents: 1,
            playbook: Playbook { name: "build-web".into(), text: "Build it well.".into() },
            network_profile: "direct".into(),
        }],
        exclude_workers: vec![],
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate: crate::run::GateSettings::default(),
        pool: crate::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        critic: crate::config::CriticSection::default(),
        review_every: Duration::from_secs(900),
        max_turns: 200,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: crate::run::FlowSettings::default(),
    }
}

pub(crate) struct Rig {
    pub(crate) state: PanelState,
    pub(super) store: Store,
    pub(super) ctx: Option<RunCtx>,
    pub(crate) shutdown: CancellationToken,
    dir: tempfile::TempDir,
}

impl Rig {
    pub(crate) async fn start(with_run: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let shutdown = CancellationToken::new();
        let mut cfg = Config::default();
        cfg.controller.data_dir = dir.path().join("data");
        let cfg = Arc::new(cfg.validated().unwrap());
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let pki = dir.path().join("pki");
        andaime_pki::create_private_dir(&pki).unwrap();
        let ca = Arc::new(andaime_pki::Ca::load_or_create(&pki).unwrap());
        let hub = Hub::new(store.clone(), ca, Duration::from_secs(5), shutdown.clone());
        let repos = Arc::new(Repos::new(dir.path()).unwrap());
        let run_id = store.current_run(&cfg.project.name).await.unwrap().id;
        let (events, _) = broadcast::channel(256);
        let ctx = RunCtx {
            store: store.clone(),
            hub: Arc::clone(&hub),
            repos: Arc::clone(&repos),
            models: Arc::new(TestModels),
            settings: Arc::new(settings()),
            run_id,
            names: crate::run::names::Names::default(),
            events,
            shutdown: shutdown.clone(),
            live: Arc::default(),
            known: Arc::default(),
        };
        let projects = Arc::new(
            crate::project::ProjectRegistry::new(
                Arc::clone(&cfg),
                Arc::new(crate::config::Env::default()),
                store.clone(),
                Arc::clone(&hub),
                Arc::clone(&repos),
                crate::run::model_hub::ModelHub::in_memory(&cfg, &crate::config::Env::default()).unwrap(),
                shutdown.clone(),
            )
            .unwrap(),
        );
        if with_run {
            projects.install_runtime(
                &cfg.project.name,
                crate::project::ProjectRuntime::new(
                    ctx.clone(),
                    Arc::new(crate::run::gate::GateControl::new()),
                    None,
                    None,
                    shutdown.clone(),
                    None,
                ),
            );
        }
        let state = PanelState {
            store: store.clone(),
            hub: Arc::clone(&hub),
            overview: Arc::new(OverviewSource::new(Arc::clone(&cfg), store.clone(), hub, vec![])),
            repos,
            owner_token: Arc::from(TOKEN),
            ca_fingerprint: Arc::from("test"),
            secure_cookie: false,
            login_gate: Arc::default(),
            live_every: Duration::from_secs(3600),
            shutdown: shutdown.clone(),
            projects,
            pages: crate::pages::Pages::default(),
        };
        Self { state, store, ctx: with_run.then_some(ctx), shutdown, dir }
    }

    /// Breaks the store for good, as a failing disk does: every read fails from here on.
    /// ([`Store::close`] stops only the writes.)
    pub(super) async fn break_store(&self) {
        for file in ["andaime.db", "andaime.db-wal"] {
            let path = self.dir.path().join(file);
            let len = usize::try_from(std::fs::metadata(&path).unwrap().len()).unwrap();
            let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            std::io::Write::write_all(&mut f, &vec![0xff; len]).unwrap();
        }
        // The readers go by what they hold in memory until something is written.
        let _ = self.store.set_meta("broken", "yes").await;
        assert!(self.store.user_by_id("owner").await.is_err());
    }

    pub(super) async fn seed(&self) {
        let s = &self.store;
        let run = s.current_run("demo").await.unwrap().id;
        s.upsert_agent(NewAgent {
            id: "builder-01".into(),
            run_id: run,
            cluster: "store".into(),
            role: "builder".into(),
        })
        .await
        .unwrap();
        let task = |key: &str, title: &str, deps: &[&str]| NewTask {
            key: key.into(),
            cluster: "store".into(),
            title: title.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: deps.iter().map(|d| (*d).to_owned()).collect(),
            data: TaskData { description: format!("{title}, well"), ..TaskData::default() },
        };
        s.add_tasks(run, vec![task("a", "Checkout page", &[]), task("b", "Receipts", &["a"])]).await.unwrap().unwrap();
        s.set_agent_work("builder-01", Some("T-001"), Some("w-02")).await.unwrap();
        s.start_agent_session(
            "builder-01",
            "task",
            Some("T-001"),
            &serde_json::to_string(&ChatMessage::user_text("packet")).unwrap(),
        )
        .await
        .unwrap();
    }
}

/// A WebSocket client just big enough for the live socket: text frames only.
pub(super) struct LiveSocket {
    s: TcpStream,
}

impl LiveSocket {
    pub(super) async fn connect(port: u16) -> Self {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!(
            "GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
             Authorization: Bearer {TOKEN}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(s.read_u8().await.unwrap());
        }
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        Self { s }
    }

    pub(super) async fn connect_cookie(port: u16, cookie: &str) -> Self {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!(
            "GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\n\
             Upgrade: websocket\r\nConnection: Upgrade\r\nCookie: andaime_session={cookie}\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(s.read_u8().await.unwrap());
        }
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        Self { s }
    }

    /// Reads frames until the server's close frame and returns its close code.
    pub(super) async fn recv_close(&mut self) -> Option<u16> {
        loop {
            let op = self.s.read_u8().await.ok()? & 0x0f;
            let len = match self.s.read_u8().await.ok()? & 0x7f {
                126 => u64::from(self.s.read_u16().await.ok()?),
                127 => self.s.read_u64().await.ok()?,
                n => u64::from(n),
            };
            let mut payload = vec![0u8; usize::try_from(len).ok()?];
            self.s.read_exact(&mut payload).await.ok()?;
            if op == 8 {
                let hi = payload.first().copied().unwrap_or(0);
                let lo = payload.get(1).copied().unwrap_or(0);
                return Some(u16::from_be_bytes([hi, lo]));
            }
        }
    }

    pub(super) async fn send(&mut self, text: &str) {
        let payload = text.as_bytes();
        let mask = [7u8, 1, 9, 3];
        let mut frame = vec![0x81];
        match u8::try_from(payload.len()) {
            Ok(n) if n < 126 => frame.push(0x80 | n),
            _ => {
                frame.push(0x80 | 126);
                frame.extend(u16::try_from(payload.len()).unwrap().to_be_bytes());
            }
        }
        frame.extend(mask);
        frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
        self.s.write_all(&frame).await.unwrap();
    }

    pub(super) async fn recv(&mut self) -> Value {
        loop {
            let op = self.s.read_u8().await.unwrap() & 0x0f;
            let len = match self.s.read_u8().await.unwrap() & 0x7f {
                126 => u64::from(self.s.read_u16().await.unwrap()),
                127 => self.s.read_u64().await.unwrap(),
                n => u64::from(n),
            };
            let mut payload = vec![0u8; usize::try_from(len).unwrap()];
            self.s.read_exact(&mut payload).await.unwrap();
            if op == 1 {
                return serde_json::from_slice(&payload).unwrap();
            }
        }
    }

    pub(super) async fn until(&mut self, ok: impl Fn(&Value) -> bool) -> Value {
        let wait = async {
            loop {
                let msg = self.recv().await;
                if ok(&msg) {
                    return msg;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(30), wait).await.unwrap()
    }
}

pub(super) async fn principal_with(state: &PanelState, via: Via) -> Principal {
    let mut headers = HeaderMap::new();
    match via {
        Via::Bearer => {
            headers.insert(header::AUTHORIZATION, format!("Bearer {TOKEN}").parse().unwrap());
        }
        Via::Cookie => {
            let cookie = format!("test-cookie-{}", ulid::Ulid::new());
            state.store.create_session(&cookie, Duration::from_secs(600), "token").await.unwrap();
            headers.insert(header::COOKIE, format!("andaime_session={cookie}").parse().unwrap());
        }
    }
    Principal::load(state, &headers, &Extensions::new()).await.unwrap()
}

pub(super) async fn enroll(store: &Store, name: &str) {
    store
        .create_token(andaime_store::NewToken {
            id: "t1",
            secret: "s",
            label: "",
            max_uses: 1,
            ttl: Duration::from_secs(600),
        })
        .await
        .unwrap();
    let caps = json!({"os": "linux", "arch": "x86_64", "hostname": "vm", "cpus": 8, "memory_mb": 16_384,
                      "disk_free_mb": 1, "isolation": "vm", "tools": [], "labels": [], "slots": 1});
    let req =
        andaime_store::Enrollment { token_id: "t1".into(), secret: "s".into(), name: name.into(), capabilities: caps };
    store.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap();
}

pub(super) fn frame(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

pub(super) fn entry_seqs(frame: &Value) -> Vec<i64> {
    frame["data"]["entries"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect()
}

pub(super) fn stored(m: &ChatMessage) -> String {
    serde_json::to_string(m).unwrap()
}
