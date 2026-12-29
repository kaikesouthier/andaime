//! A panel and a supervisor over one run, with agents that work on its tasks.

use crate::provider::{Script, TestModels};
use crate::tools::FakeLink;
use andaime_agent::{LadderConfig, Playbook, Role};
use andaime_controller::config::Config;
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::overview::OverviewSource;
use andaime_controller::panel::{self, PanelState};
use andaime_controller::run::dispatch::Dispatcher;
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::overseer::OVERSEER;
use andaime_controller::run::plan::{CONTROL_CLUSTER, PLANNER};
use andaime_controller::run::supervisor::Supervisor;
use andaime_controller::run::tools::agent_tools;
use andaime_controller::run::{Cluster, RunCtx, RunEvent, RunSettings};
use andaime_controller::serve::{self, ServeLimits};
use andaime_store::{NewAgent, NewTask, Store, TaskData};
use serde_json::Value;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub(super) const PATIENCE: Duration = Duration::from_secs(30);

// ---- the rig ------------------------------------------------------------------------------------

/// A run with two builders and a supervisor, and its panel on loopback.
pub(super) struct Rig {
    http: reqwest::Client,
    base: String,
    token: String,
    pub(super) ctx: RunCtx,
    pub(super) script: Arc<Script>,
    pub(super) link: Arc<FakeLink>,
    pub(super) supervisor: Supervisor,
    dispatcher: Dispatcher,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Rig {
    pub(super) async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let shutdown = CancellationToken::new();
        let mut cfg = Config::default();
        cfg.controller.data_dir = dir.path().join("data");
        let cfg = Arc::new(cfg.validated().unwrap());
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
        let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
        let repos = Arc::new(Repos::new(dir.path()).unwrap());
        let run_id = store.current_run(&cfg.project.name).await.unwrap().id;
        let (events, _) = broadcast::channel(1024);
        let script = Arc::new(Script::default());
        let settings = RunSettings {
            project: cfg.project.name.clone(),
            goal: "A link shortener".into(),
            standards: None,
            pages: andaime_controller::run::pages::Pages::default(),
            done_test: None,
            checks: Vec::new(),
            clusters: vec![Cluster {
                id: "build".into(),
                role: Role::Builder,
                agents: 2,
                playbook: Playbook { name: "build".into(), text: "Use the standard library.".into() },
                network_profile: "open".into(),
            }],
            exclude_workers: Vec::new(),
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
            review_every: Duration::from_secs(3600),
            max_turns: 50,
            compact_at_pct: 60,
            ladder: LadderConfig::default(),
            sandbox: None,
            flow: andaime_controller::run::FlowSettings::default(),
        };
        let ctx = RunCtx {
            store: store.clone(),
            hub: Arc::clone(&hub),
            repos: Arc::clone(&repos),
            models: Arc::new(TestModels(Arc::clone(&script))),
            settings: Arc::new(settings),
            run_id,
            names: andaime_controller::run::names::Names::default(),
            events,
            shutdown: shutdown.clone(),
            live: Arc::default(),
            known: Arc::default(),
        };
        let link = Arc::new(FakeLink::default());
        let link_dyn = Arc::clone(&link) as Arc<dyn WorkerLink>;
        let supervisor = Supervisor::new(ctx.clone(), Arc::clone(&link_dyn), agent_tools(Arc::clone(&link_dyn)));
        assert_eq!(supervisor.ensure_agents().await.unwrap(), ["builder-01", "builder-02"]);
        supervisor.place().await.unwrap();
        // The center's agents exist from the start, as `run::start` makes them.
        for (id, role) in [(OVERSEER, "overseer"), (PLANNER, "planner")] {
            let agent = NewAgent { id: id.into(), run_id, cluster: CONTROL_CLUSTER.into(), role: role.into() };
            store.upsert_agent(agent).await.unwrap();
        }
        let dispatcher = Dispatcher::new(ctx.clone(), link_dyn, supervisor.clone());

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
        projects.install_runtime(
            &cfg.project.name,
            andaime_controller::project::ProjectRuntime::new(
                ctx.clone(),
                Arc::new(andaime_controller::run::gate::GateControl::new()),
                None,
                Some(supervisor.clone()),
                shutdown.clone(),
                None,
            ),
        );
        let state = PanelState {
            store: store.clone(),
            hub: Arc::clone(&hub),
            overview: Arc::new(OverviewSource::new(Arc::clone(&cfg), store, hub, vec![])),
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
        let server = tokio::spawn(serve::serve(listener, None, panel::router(state), ServeLimits::default(), shutdown));
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Self {
            http,
            base: format!("http://127.0.0.1:{port}"),
            token,
            ctx,
            script,
            link,
            supervisor,
            dispatcher,
            server,
            _dir: dir,
        }
    }

    pub(super) async fn post(&self, path: &str, body: Value) -> u16 {
        let r =
            self.http.post(format!("{}{path}", self.base)).bearer_auth(&self.token).json(&body).send().await.unwrap();
        r.status().as_u16()
    }

    pub(super) async fn add_task(&self) -> String {
        let task = NewTask {
            key: "links".into(),
            cluster: "build".into(),
            title: "Store short links".into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData {
                description: "Keep the links in a file.".into(),
                done_test: "python3 -m unittest".into(),
                files: vec!["src/**".into()],
                ..TaskData::default()
            },
        };
        self.ctx.store.add_tasks(self.ctx.run_id, vec![task]).await.unwrap().unwrap().remove(0)
    }

    /// One dispatch pass; returns the agents that got a task.
    pub(super) async fn dispatch(&self) -> Vec<String> {
        self.dispatcher.pass().await.unwrap().into_iter().map(|p| p.agent).collect()
    }

    pub(super) async fn agent(&self, id: &str) -> andaime_store::AgentRow {
        self.ctx.store.agent(id).await.unwrap().unwrap()
    }

    pub(super) async fn task(&self, id: &str) -> andaime_store::TaskRow {
        self.ctx.store.task(id).await.unwrap().unwrap()
    }

    /// The agents that hold `task`, by the store.
    pub(super) async fn holders(&self, task: &str) -> Vec<String> {
        let agents = self.ctx.store.agents(self.ctx.run_id).await.unwrap();
        agents.into_iter().filter(|a| a.task_id.as_deref() == Some(task)).map(|a| a.id).collect()
    }

    pub(super) async fn stop(self) {
        self.ctx.shutdown.cancel();
        self.supervisor.stop_all().await;
        tokio::time::timeout(PATIENCE, self.server).await.unwrap().unwrap();
    }
}

/// Waits, on run events, until `check` holds.
pub(super) async fn until<F, Fut>(events: &mut broadcast::Receiver<RunEvent>, what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    tokio::time::timeout(PATIENCE, async {
        loop {
            if check().await {
                return;
            }
            if let Err(broadcast::error::RecvError::Closed) = events.recv().await {
                panic!("the events ended");
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// Waits until `check` holds, yielding between reads (for a store change that emits no event).
pub(super) async fn until_store<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    tokio::time::timeout(PATIENCE, async {
        loop {
            if check().await {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}
