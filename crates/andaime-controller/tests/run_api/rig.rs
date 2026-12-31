//! A panel over loopback with a run behind it.

use andaime_agent::{LadderConfig, Playbook, Role, Routes};
use andaime_controller::config::Config;
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::overview::OverviewSource;
use andaime_controller::panel::PanelState;
use andaime_controller::run::{
    Check, Cluster, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, SpendState, Unavailable,
};
use andaime_controller::serve::ServeLimits;
use andaime_controller::{panel, serve};
use andaime_core::{Usage, UsageRole};
use andaime_store::{AgentState, NewAgent, NewTask, Store, TaskData};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub(super) const PATIENCE: Duration = Duration::from_secs(30);

/// Models that serve nothing and report one paid provider past its target.
struct TestModels;

impl Models for TestModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }
    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}
    fn spend(&self) -> Vec<Spend> {
        vec![Spend {
            provider: "deepseek".into(),
            day: "2026-12-18".into(),
            dollars: 4.2,
            target: 3.0,
            cap: 5.0,
            balance: Some(20.0),
            balance_shared: true,
            balance_floor: Some(15.0),
            state: SpendState::Warn,
        }]
    }
}

fn settings() -> RunSettings {
    RunSettings {
        project: "demo".into(),
        goal: "a shop".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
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
            agents: 2,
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
        gate: andaime_controller::run::GateSettings::default(),
        pool: andaime_controller::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        critic: andaime_controller::config::CriticSection::default(),
        review_every: Duration::from_secs(900),
        max_turns: 200,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    }
}

/// A panel served over plain HTTP on loopback, with or without a run.
pub(super) struct Rig {
    pub(super) http: reqwest::Client,
    pub(super) base: String,
    pub(super) port: u16,
    pub(super) token: String,
    pub(super) store: Store,
    /// The run, for writing as its parts do.
    pub(super) ctx: RunCtx,
    pub(super) events: broadcast::Sender<RunEvent>,
    shutdown: CancellationToken,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Rig {
    pub(super) async fn start(with_run: bool) -> Self {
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
        let live = Arc::default();
        let ctx = RunCtx {
            store: store.clone(),
            hub: Arc::clone(&hub),
            repos: Arc::clone(&repos),
            models: Arc::new(TestModels),
            settings: Arc::new(settings()),
            run_id,
            names: andaime_controller::run::names::Names::default(),
            events: events.clone(),
            shutdown: shutdown.clone(),
            live: Arc::clone(&live),
            known: Arc::default(),
        };
        let token = "andaime-owner-test-token-0123456789abcdef".to_owned();
        let projects = Arc::new(
            andaime_controller::project::ProjectRegistry::new(
                Arc::clone(&cfg),
                Arc::new(andaime_controller::config::Env::default()),
                store.clone(),
                Arc::clone(&hub),
                Arc::clone(&repos),
                andaime_controller::run::model_hub::ModelHub::in_memory(
                    &cfg,
                    &andaime_controller::config::Env::default(),
                )
                .unwrap(),
                shutdown.clone(),
            )
            .unwrap(),
        );
        if with_run {
            projects.install_runtime(
                &cfg.project.name,
                andaime_controller::project::ProjectRuntime::new(
                    ctx.clone(),
                    Arc::new(andaime_controller::run::gate::GateControl::new()),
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
            owner_token: Arc::from(token.as_str()),
            ca_fingerprint: Arc::from("test"),
            secure_cookie: false,
            login_gate: Arc::default(),
            live_every: Duration::from_secs(3600),
            shutdown: shutdown.clone(),
            projects,
            pages: andaime_controller::pages::Pages::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server =
            tokio::spawn(serve::serve(listener, None, panel::router(state), ServeLimits::default(), shutdown.clone()));
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Self {
            http,
            base: format!("http://127.0.0.1:{port}"),
            port,
            token,
            store,
            ctx,
            events,
            shutdown,
            server,
            _dir: dir,
        }
    }

    pub(super) async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(PATIENCE, self.server).await.unwrap().unwrap();
    }

    /// The SQLite database the rig's store lives in, for a test that needs its own connection.
    pub(super) fn db_path(&self) -> std::path::PathBuf {
        self._dir.path().join("andaime.db")
    }

    pub(super) async fn get(&self, path: &str) -> (u16, Value) {
        let r = self.http.get(format!("{}{path}", self.base)).bearer_auth(&self.token).send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    pub(super) async fn ok(&self, path: &str) -> Value {
        let (status, v) = self.get(path).await;
        assert_eq!(status, 200, "GET {path}: {v}");
        v
    }

    pub(super) async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r =
            self.http.post(format!("{}{path}", self.base)).bearer_auth(&self.token).json(&body).send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    /// Two agents (a busy builder and the overseer), three tasks (one running, one waiting on
    /// it, one in the gate's line) and a few events.
    pub(super) async fn seed(&self) {
        let s = &self.store;
        let run = s.current_run("demo").await.unwrap().id;
        for (id, cluster, role) in [("builder-01", "store", "builder"), ("overseer", "center", "overseer")] {
            s.upsert_agent(NewAgent { id: id.into(), run_id: run, cluster: cluster.into(), role: role.into() })
                .await
                .unwrap();
        }
        let task = |key: &str, title: &str, deps: &[&str]| NewTask {
            key: key.into(),
            cluster: "store".into(),
            title: title.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: deps.iter().map(|d| (*d).to_owned()).collect(),
            data: TaskData {
                description: format!("{title}, well"),
                files: vec!["src/**".into()],
                ..TaskData::default()
            },
        };
        s.add_tasks(run, vec![task("a", "Checkout page", &[]), task("b", "Receipts", &["a"]), task("c", "Logo", &[])])
            .await
            .unwrap()
            .unwrap();
        let claimed = TaskData {
            branch: "task/T-001".into(),
            worker: Some("w-02".into()),
            files: vec!["src/**".into()],
            ..TaskData::default()
        };
        assert!(s.claim_task("T-001", "builder-01", claimed).await.unwrap());
        s.gate_enter(run, "T-003").await.unwrap();
        s.set_agent_work("builder-01", Some("T-001"), Some("w-02")).await.unwrap();
        s.set_agent_activity("builder-01", AgentState::Tool, "cargo test -p shop (1m 2s)").await.unwrap();
        s.set_agent_data("builder-01", "model", &json!("qwen-3.8-max")).await.unwrap();
        s.set_agent_data("builder-01", "context_window", &json!(128_000)).await.unwrap();
        s.set_agent_data(
            "builder-01",
            "status",
            &json!({"summary": "the checkout", "confidence": "medium", "task": "T-001"}),
        )
        .await
        .unwrap();
        s.set_agent_data(
            "builder-01",
            "last_call",
            &json!({"tool": "shell", "command": "cargo test", "output": "ok", "exit_code": 0, "worker": "w-02", "at": 5}),
        )
        .await
        .unwrap();
        s.add_bad_turns("builder-01", vec![("lazy".into(), String::new())], "retry").await.unwrap();
        s.add_event(andaime_store::NewEvent {
            level: andaime_store::Level::Info,
            kind: "task",
            subject: "T-001".into(),
            title: "Claimed by builder-01".into(),
            detail: String::new(),
            link: "tasks",
        })
        .await
        .unwrap();
    }
}

/// An object's keys, sorted.
pub(super) fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap_or_else(|| panic!("not an object: {v}")).keys().cloned().collect();
    k.sort();
    k
}

pub(super) fn sorted(names: &[&str]) -> Vec<String> {
    let mut k: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
    k.sort();
    k
}
