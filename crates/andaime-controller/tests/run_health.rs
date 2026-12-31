//! Run health in the public views: `/api/status` and the Overview snapshot surface the derived
//! health model from durable rows (gate backlog/stall, worker agent totals, rates and today's
//! counts) without changing the Overview JSON contract.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_agent::{LadderConfig, Playbook, Role, Routes};
use andaime_controller::config::{Config, Env};
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::overview::{HealthOverall, IssueSeverity, OverviewSource};
use andaime_controller::panel::PanelState;
use andaime_controller::run::api::status_now;
use andaime_controller::run::gate::GateControl;
use andaime_controller::run::{Check, Cluster, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_core::{Usage, UsageRole};
use andaime_store::{
    AgentState, EnrollOutcome, Enrollment, GateState, NewAgent, NewExec, NewTask, NewToken, Store, TaskData,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

struct NoModels;

impl Models for NoModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }
    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}
    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

fn settings() -> RunSettings {
    RunSettings {
        project: "demo".into(),
        goal: "a shop".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: Some("pytest".into()),
        checks: vec![Check {
            name: "Unit".into(),
            command: "cargo test".into(),
            timeout_secs: 600,
            ..Check::default()
        }],
        clusters: vec![Cluster {
            id: "core".into(),
            role: Role::Builder,
            agents: 2,
            playbook: Playbook { name: "build-web".into(), text: String::new() },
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

struct Rig {
    state: PanelState,
    store: Store,
    run_id: i64,
    overview: Arc<OverviewSource>,
    _dir: tempfile::TempDir,
}

impl Rig {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let shutdown = CancellationToken::new();
        let mut cfg = Config::default();
        cfg.controller.data_dir = dir.path().join("data");
        let cfg = Arc::new(cfg.validated().unwrap());
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
        let hub = Hub::new(store.clone(), ca, Duration::from_secs(5), shutdown.clone());
        let repos = Arc::new(Repos::new(dir.path()).unwrap());
        let run_id = store.current_run(&cfg.project.name).await.unwrap().id;
        let (events, _) = broadcast::channel(256);
        let ctx = RunCtx {
            store: store.clone(),
            hub: Arc::clone(&hub),
            repos: Arc::clone(&repos),
            models: Arc::new(NoModels),
            settings: Arc::new(settings()),
            run_id,
            names: andaime_controller::run::names::Names::default(),
            events,
            shutdown: shutdown.clone(),
            live: Arc::default(),
            known: Arc::default(),
        };
        let projects = Arc::new(
            andaime_controller::project::ProjectRegistry::new(
                Arc::clone(&cfg),
                Arc::new(Env::default()),
                store.clone(),
                Arc::clone(&hub),
                Arc::clone(&repos),
                andaime_controller::run::model_hub::ModelHub::in_memory(&cfg, &Env::default()).unwrap(),
                shutdown.clone(),
            )
            .unwrap(),
        );
        projects.install_runtime(
            &cfg.project.name,
            andaime_controller::project::ProjectRuntime::new(
                ctx,
                Arc::new(GateControl::new()),
                None,
                None,
                shutdown.clone(),
                None,
            ),
        );
        let overview = Arc::new(OverviewSource::new(Arc::clone(&cfg), store.clone(), Arc::clone(&hub), vec![]));
        let state = PanelState {
            store: store.clone(),
            hub,
            overview: Arc::clone(&overview),
            repos,
            owner_token: Arc::from("test-owner-token"),
            ca_fingerprint: Arc::from("test"),
            secure_cookie: false,
            login_gate: Arc::default(),
            live_every: Duration::from_secs(3600),
            shutdown,
            projects,
            pages: andaime_controller::pages::Pages::default(),
        };
        Self { state, store, run_id, overview, _dir: dir }
    }

    async fn add_task(&self, title: &str) -> String {
        let task = NewTask {
            key: "k".into(),
            cluster: "core".into(),
            title: title.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { done_test: "pytest".into(), ..TaskData::default() },
        };
        self.store.add_tasks(self.run_id, vec![task]).await.unwrap().unwrap().remove(0)
    }

    async fn add_agent(&self, id: &str) {
        self.store
            .upsert_agent(NewAgent {
                id: id.into(),
                run_id: self.run_id,
                cluster: "core".into(),
                role: "builder".into(),
            })
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_and_overview_surface_a_gate_backlog_and_truthful_agent_totals() {
    let rig = Rig::start().await;
    for i in 0..9 {
        let id = rig.add_task(&format!("Queued task {i}")).await;
        rig.store.gate_enter(rig.run_id, &id).await.unwrap();
    }
    for id in ["builder-01", "builder-02"] {
        rig.add_agent(id).await;
    }
    rig.add_agent("builder-03").await;
    rig.store.set_agent_hold("builder-03", AgentState::Stopped, "stopped by the owner").await.unwrap();

    // `/api/status`: health carries the gate backlog, truthful agent counts and waiting ages.
    let status = status_now(&rig.state, "demo").await.unwrap();
    assert_eq!(status.health.overall, HealthOverall::Warn);
    assert!(!status.health.healthy());
    let backlog = status.health.issue("gate_backlog").expect("gate backlog issue");
    assert_eq!(backlog.severity, IssueSeverity::Warn);
    assert_eq!(status.health.gate.queued, 9);
    assert_eq!(status.health.gate.checking, 0);
    assert_eq!(status.health.gate.active_attempts, 0);
    assert_eq!(status.health.gate.cap, 1);
    assert_eq!(status.health.agents.total, 3, "idle and stopped agents count");
    assert_eq!(status.health.agents.idle, 2);
    assert_eq!(status.health.agents.stopped, 1);
    assert_eq!(status.health.agents.working(), 0);
    assert_eq!((status.health.work.open_tasks, status.health.work.gate), (9, 9));
    assert_eq!(status.gate.len(), 9);
    assert!(status.gate.iter().all(|g| g.age_ms >= 0 && g.since > 0), "{:?}", status.gate);
    let v = serde_json::to_value(&status).unwrap();
    assert_eq!(v["health"]["overall"], "warn");
    assert_eq!(v["health"]["issues"][0]["id"], "gate_backlog");
    assert_eq!(v["health"]["gate"]["queued"], 9);
    assert_eq!(v["health"]["agents"]["idle"], 2);
    assert_eq!(v["health"]["agents"]["stopped"], 1);
    assert!(v["gate"][0]["age_ms"].is_number(), "{v}");

    // Overview: health issues head the attention list and the banner; agents total includes idle.
    let overview = rig.overview.snapshot("owner", Vec::new()).await.unwrap();
    assert_eq!(overview.attention[0].title, "The merge gate has a backlog");
    assert_eq!(overview.attention[0].level, andaime_store::Level::Warn);
    let limit = overview.limit.as_ref().expect("the backlog is the limit banner without a provider limit");
    assert_eq!(limit.title, "The merge gate has a backlog");
    assert_eq!(limit.link, "/tasks");
    assert_eq!((overview.gate.waiting, overview.gate.merged, overview.gate.sent_back), (9, 0, 0));
    assert_eq!(overview.agents.total, 3, "idle and stopped agents are in the total");
    assert_eq!(overview.agents.thinking, 0);
    assert!(!overview.controller.healthy, "a warning health snapshot is not healthy");
    let ov = serde_json::to_value(&overview).unwrap();
    assert_eq!(ov["controller"]["healthy"], false);
    assert_eq!(ov["gate"]["waiting"], 9);

    // Drain the gate: today's merged count is now truthful, the backlog issue clears and the
    // overview becomes healthy again.
    let open = rig.store.gate_open_entries(rig.run_id).await.unwrap();
    assert_eq!(open.len(), 9);
    for entry in open {
        rig.store.gate_update(entry.id, GateState::Merged, &[], "", None).await.unwrap();
    }
    let status = status_now(&rig.state, "demo").await.unwrap();
    assert_eq!(status.health.overall, HealthOverall::Ok, "{:?}", status.health.issues);
    assert!(status.health.healthy());
    assert_eq!((status.health.gate.queued, status.health.gate.merged_today), (0, 9));
    assert!(status.gate.is_empty());
    let overview = rig.overview.snapshot("owner", Vec::new()).await.unwrap();
    assert_eq!(overview.gate.waiting, 0);
    assert_eq!(overview.gate.merged, 9, "the Overview's merged count is today's merged count");
    assert!(overview.attention.iter().all(|a| a.title != "The merge gate has a backlog"));
    assert!(overview.controller.healthy, "no health issue stays open after the drain");
    assert!(
        overview.limit.is_none() || overview.limit.as_ref().is_some_and(|l| l.title != "The merge gate has a backlog")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_gate_without_workers_is_named_in_the_status_json() {
    let rig = Rig::start().await;
    let id = rig.add_task("Only task").await;
    rig.store.gate_enter(rig.run_id, &id).await.unwrap();
    let status = status_now(&rig.state, "demo").await.unwrap();
    // Under 2 minutes with no worker it is not flagged yet; the gate facts are still reported.
    assert_eq!(status.health.gate.queued, 1);
    assert_eq!(status.health.gate.cap, 1);
    assert!(
        status.health.issues.iter().all(|i| i.id != "gate_starved" && i.id != "gate_backlog"),
        "{:?}",
        status.health.issues
    );
    let v = serde_json::to_value(&status).unwrap();
    assert_eq!(v["health"]["gate"]["queued"], 1);
    assert_eq!(v["health"]["work"]["gate"], 1);
    assert_eq!(v["health"]["overall"], "ok");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_owner_still_holds_its_running_task_but_a_lost_one_does_not() {
    use andaime_controller::overview::{
        GateSetup, ProviderPressure, TASK_ORPHANED_MS, WorkerCapacity, load_run_health,
    };
    let rig = Rig::start().await;
    let mut ids = Vec::new();
    for agent in ["builder-01", "builder-02", "builder-03"] {
        rig.add_agent(agent).await;
        rig.store.set_agent_activity(agent, AgentState::Idle, "").await.unwrap();
        let data = TaskData { files: vec![format!("{agent}/**")], ..TaskData::default() };
        let task = NewTask {
            key: agent.into(),
            cluster: "core".into(),
            title: format!("Task of {agent}"),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: data.clone(),
        };
        let id = rig.store.add_tasks(rig.run_id, vec![task]).await.unwrap().unwrap().remove(0);
        assert!(rig.store.dispatch_task(&id, agent, "w-1", data).await.unwrap());
        ids.push(id);
    }
    // One works, one is paused with its task, and one no longer has the task its row says it has.
    rig.store.set_agent_hold("builder-02", AgentState::Paused, "the owner's break").await.unwrap();
    rig.store.set_agent_work("builder-03", None, None).await.unwrap();
    let later = andaime_store::now_ms() + TASK_ORPHANED_MS + 1_000;
    let capacity = WorkerCapacity { eligible: 1, slots_free: 1, ..Default::default() };
    let health = load_run_health(
        &rig.store,
        rig.run_id,
        GateSetup {
            parallelism: 1,
            batch: 1,
            per_worker: 1,
            limits: andaime_controller::run::flow::FlowLimits::default(),
        },
        capacity,
        &ProviderPressure::default(),
        later,
    )
    .await
    .unwrap();
    assert_eq!(health.agents.orphaned_running, 1);
    let issue = health.issue("task_orphaned").expect("the lost task is reported");
    assert!(issue.detail.contains(&ids[2]) && !issue.detail.contains(&ids[1]), "{}", issue.detail);
}

/// Seen live: in four hours 64 warnings were about the agents of a project that its owner had paused, and others
/// about one who waited for a test that takes ninety minutes. The overseer read all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_waits_for_a_long_call_or_rests_in_a_paused_run_is_no_fault() {
    use andaime_controller::overview::{AGENT_STALE_MS, GateSetup, ProviderPressure, WorkerCapacity, load_run_health};
    let rig = Rig::start().await;
    let store = &rig.store;
    for (agent, state) in
        [("builder-01", AgentState::Tool), ("builder-02", AgentState::Tool), ("builder-03", AgentState::Idle)]
    {
        rig.add_agent(agent).await;
        store.set_agent_activity(agent, state, "").await.unwrap();
        store.set_agent_work(agent, Some("T-1"), None).await.unwrap();
    }
    let token = NewToken { id: "t-1", secret: "s", label: "", max_uses: 1, ttl: Duration::from_secs(60) };
    store.create_token(token).await.unwrap();
    let asks = Enrollment {
        token_id: "t-1".into(),
        secret: "s".into(),
        name: "w-1".into(),
        capabilities: serde_json::json!({}),
    };
    let outcome = store.enroll_worker(asks, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap();
    let EnrollOutcome::Enrolled { worker_id, .. } = outcome else { panic!("enrolled") };
    let call = NewExec {
        id: Some("builder-01.1.3.0.exam.A1.1.kept".into()),
        worker_id,
        tool: "shell".into(),
        input: serde_json::json!({"command": "sh prove.sh"}),
        cwd: None,
        timeout_secs: 2_000,
        requested_by: "builder-01".into(),
    };
    store.create_exec(call).await.unwrap();
    let health = async || {
        let limits = andaime_controller::run::flow::FlowLimits::default();
        let setup = GateSetup { parallelism: 1, batch: 1, per_worker: 1, limits };
        let capacity = WorkerCapacity { eligible: 1, slots_free: 1, ..Default::default() };
        let later = andaime_store::now_ms() + AGENT_STALE_MS + 1_000;
        load_run_health(store, rig.run_id, setup, capacity, &ProviderPressure::default(), later).await.unwrap()
    };
    let now = health().await;
    assert_eq!((now.agents.stale_working, now.agents.idle_with_task), (1, 1));
    assert!(now.issue("agent_stale").unwrap().detail.contains("(builder-02)"), "the other one's call runs");
    store.set_run_paused(rig.run_id, true).await.unwrap();
    assert_eq!(health().await.agents.idle_with_task, 0);
}
