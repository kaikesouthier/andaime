//! The run's panel API over loopback: the Agents and Tasks pages in the contract's shapes, with
//! and without a run, the owner's changes and the events they send, and the live socket's
//! `watch` pushes.
//!
//! Nothing here sleeps to wait: waits follow messages and events, under a generous timeout that
//! only fires when something is broken.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_agent::{LadderConfig, Playbook, Role, Routes};
use andaime_controller::config::Config;
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::overview::OverviewSource;
use andaime_controller::panel::{self, PanelState};
use andaime_controller::run::budget::utc_day;
use andaime_controller::run::{
    Check, Cluster, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, SpendState, Unavailable,
};
use andaime_controller::serve::{self, ServeLimits};
use andaime_core::{Usage, UsageRole};
use andaime_store::{AgentState, NewAgent, NewTask, Store, TaskData, TaskState};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(30);

/// Models that serve nothing and report one paid provider past its target.
struct TestModels;

impl Models for TestModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }
    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}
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
        review_every: Duration::from_secs(900),
        max_turns: 200,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    }
}

/// A panel served over plain HTTP on loopback, with or without a run.
struct Rig {
    http: reqwest::Client,
    base: String,
    port: u16,
    token: String,
    store: Store,
    /// The run, for writing as its parts do.
    ctx: RunCtx,
    events: broadcast::Sender<RunEvent>,
    shutdown: CancellationToken,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Rig {
    async fn start(with_run: bool) -> Self {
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

    async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(PATIENCE, self.server).await.unwrap().unwrap();
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        let r = self.http.get(format!("{}{path}", self.base)).bearer_auth(&self.token).send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    async fn ok(&self, path: &str) -> Value {
        let (status, v) = self.get(path).await;
        assert_eq!(status, 200, "GET {path}: {v}");
        v
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r =
            self.http.post(format!("{}{path}", self.base)).bearer_auth(&self.token).json(&body).send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    /// Two agents (a busy builder and the overseer), three tasks (one running, one waiting on
    /// it, one in the gate's line) and a few events.
    async fn seed(&self) {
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
        s.set_agent_data("builder-01", "status", &json!({"summary": "the checkout", "confidence": "medium"}))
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
fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap_or_else(|| panic!("not an object: {v}")).keys().cloned().collect();
    k.sort();
    k
}

fn sorted(names: &[&str]) -> Vec<String> {
    let mut k: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
    k.sort();
    k
}

const AGENT_ROW: &[&str] =
    &["id", "role", "cluster", "cluster_id", "state", "doing", "worker", "network", "turns", "task"];
const AGENT_DETAIL: &[&str] =
    &["model", "paused_reason", "status", "layers", "context_window", "last_call", "network_detail", "bad_turns"];
const TASK_ROW: &[&str] =
    &["id", "title", "cluster", "cluster_short", "kind", "state", "priority", "owner", "deps", "unblocks"];
const TASK_DETAIL: &[&str] = &[
    "description",
    "contract",
    "done_test",
    "files",
    "lease_mode",
    "reads",
    "exclusive",
    "actual_files",
    "lease_rev",
    "base_sha",
    "worktree",
    "history",
    "result",
    "tests",
    "parent",
    "helpers",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_run_the_pages_are_empty_and_changes_are_refused() {
    let rig = Rig::start(false).await;

    let agents = rig.ok("/api/agents").await;
    assert_eq!(keys(&agents), sorted(&["counts", "streams", "workers", "agents"]));
    assert_eq!(keys(&agents["counts"]), sorted(&["all", "thinking", "tool", "queued", "paused", "idle"]));
    assert_eq!((&agents["agents"], &agents["counts"]["all"]), (&json!([]), &json!(0)));
    let tasks = rig.ok("/api/tasks").await;
    assert_eq!(keys(&tasks), sorted(&["counts", "tasks", "queue", "rate", "gate"]));
    assert_eq!(keys(&tasks["counts"]), sorted(&["total", "merged", "running", "ready", "gate", "waiting", "held"]));
    assert_eq!(keys(&tasks["gate"]), sorted(&["columns", "rows", "merged_today", "sent_back_today"]));
    assert_eq!((&tasks["tasks"], &tasks["rate"]), (&json!([]), &Value::Null));
    assert_eq!(rig.ok("/api/agents?demo=1").await["agents"].as_array().unwrap().len(), 14, "the demo's sample run");
    assert_eq!(rig.ok("/api/notes?q=links").await, json!({"notes": []}));
    let status = rig.ok("/api/status").await;
    assert_eq!(
        (&status["configured"], &status["project"], &status["run"]),
        (&json!(false), &json!("demo"), &Value::Null)
    );

    assert_eq!(rig.get("/api/agents/builder-01").await.0, 404);
    assert_eq!(rig.get("/api/tasks/T-001").await.0, 404);
    let (code, body) = rig.post("/api/agents/builder-01/pause", json!(null)).await;
    assert_eq!((code, &body["error"]), (400, &json!("no run is configured")));
    rig.stop().await;
}

/// Agents that retired are history: no page counts or lists them, but who opens one still reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_that_retired_leave_the_pages_and_can_still_be_opened() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let ids = |page: &Value| -> Vec<String> {
        page["agents"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap().to_owned()).collect()
    };
    let before = rig.ok("/api/agents").await;
    let overview = rig.ok("/api/overview").await;
    let extra = rig.store.create_extra_agent(rig.ctx.run_id, "build", "builder", "builder", 5).await.unwrap().unwrap();
    assert!(ids(&rig.ok("/api/agents").await).contains(&extra));
    assert!(rig.store.retire_extra_agent(&extra).await.unwrap());

    let after = rig.ok("/api/agents").await;
    assert_eq!((ids(&after), &after["counts"]), (ids(&before), &before["counts"]));
    let now = rig.ok("/api/overview").await;
    assert_eq!(now["agents"], overview["agents"]);
    assert_eq!(now["mesh"]["agents"], overview["mesh"]["agents"]);
    assert_eq!(rig.ok(&format!("/api/agents/{extra}")).await["state"], json!("stopped"));
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pages_need_a_sign_in_and_changes_need_the_request_header() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    for path in ["/api/agents", "/api/agents/builder-01", "/api/tasks", "/api/tasks/T-001", "/api/status", "/api/notes"]
    {
        let r = rig.http.get(format!("{}{path}", rig.base)).send().await.unwrap();
        assert_eq!(r.status(), 401, "{path} needs a sign-in");
    }
    let wrong = rig.http.get(format!("{}/api/agents", rig.base)).bearer_auth("nope").send().await.unwrap();
    assert_eq!(wrong.status(), 401);

    let login =
        rig.http.post(format!("{}/api/login", rig.base)).json(&json!({"token": rig.token})).send().await.unwrap();
    let cookie = login.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let pause = || rig.http.post(format!("{}/api/agents/builder-01/pause", rig.base)).header("cookie", &cookie);
    assert_eq!(pause().send().await.unwrap().status(), 403, "a cookie alone cannot change anything");
    assert_eq!(rig.store.agent("builder-01").await.unwrap().unwrap().state, AgentState::Tool);
    let page = rig.http.get(format!("{}/api/agents", rig.base)).header("cookie", &cookie).send().await.unwrap();
    assert_eq!(page.status(), 200, "but it reads");
    assert_eq!(pause().header("x-andaime-request", "1").send().await.unwrap().status(), 200);
    assert_eq!(rig.store.agent("builder-01").await.unwrap().unwrap().state, AgentState::Paused);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pages_show_the_run_in_the_contracts_shapes() {
    let rig = Rig::start(true).await;
    rig.seed().await;

    let page = rig.ok("/api/agents").await;
    assert_eq!(page["counts"], json!({"all": 2, "thinking": 0, "tool": 1, "queued": 0, "paused": 0, "idle": 1}));
    assert_eq!(page["workers"], 0);
    let builder = &page["agents"][0];
    assert_eq!(keys(builder), sorted(AGENT_ROW));
    assert_eq!(
        builder,
        &json!({"id": "builder-01", "role": "Builder", "cluster": "Store", "cluster_id": "store", "state": "tool",
                "doing": "cargo test -p shop (1m 2s)", "worker": "w-02", "network": "direct", "turns": 0,
                "task": "T-001"}),
        "busy agents come first"
    );
    let overseer = &page["agents"][1];
    assert_eq!(
        (&overseer["cluster"], &overseer["worker"], &overseer["role"]),
        (&json!("Center"), &json!("control"), &json!("Overseer"))
    );

    let detail = rig.ok("/api/agents/builder-01").await;
    assert_eq!(keys(&detail), sorted(&[AGENT_ROW, AGENT_DETAIL].concat()));
    assert_eq!((&detail["model"], &detail["context_window"]), (&json!("qwen-3.8-max"), &json!(128_000)));
    assert_eq!(keys(&detail["status"]), sorted(&["summary", "done", "next", "blockers", "confidence", "tests"]));
    assert_eq!(detail["status"]["confidence"], "medium");
    assert_eq!(detail["layers"].as_array().unwrap().len(), 5);
    assert_eq!(keys(&detail["layers"][0]), sorted(&["name", "note", "tokens"]));
    assert_eq!(detail["layers"][2]["name"], "Playbook build-web");
    assert_eq!(
        keys(&detail["last_call"]),
        sorted(&["tool", "command", "output", "exit_code", "is_error", "running", "worker", "at"])
    );
    assert_eq!(
        detail["bad_turns"],
        json!({"today": 1, "kinds": [{"label": "asked instead of acting", "n": 1}], "fixed": 1, "parked": 0})
    );
    assert_eq!(detail["network_detail"], "", "direct repeats nothing after the profile's name");
    assert_eq!(detail["paused_reason"], "");
    assert_eq!(rig.get("/api/agents/nobody").await.0, 404);

    let tasks = rig.ok("/api/tasks").await;
    assert_eq!(
        tasks["counts"],
        json!({"total": 3, "merged": 0, "running": 1, "ready": 0, "gate": 1, "waiting": 1, "held": 0})
    );
    let first = &tasks["tasks"][0];
    assert_eq!(keys(first), sorted(TASK_ROW));
    assert_eq!(
        first,
        &json!({"id": "T-001", "title": "Checkout page", "cluster": "Store", "cluster_short": "Store", "kind": "build",
                "state": "running", "priority": "normal", "owner": "builder-01", "deps": [], "unblocks": 1})
    );
    assert_eq!(tasks["tasks"][1]["deps"], json!(["T-001"]));
    assert_eq!(tasks["gate"]["columns"], json!(["Unit", "Audit lens"]));
    let row = &tasks["gate"]["rows"][0];
    assert_eq!(keys(row), sorted(&["task", "title", "checks", "result", "at", "position", "reason"]));
    assert_eq!(
        row,
        &json!({"task": "T-003", "title": "Logo", "checks": ["queued", "queued"], "result": "queued", "at": null,
                "position": 1, "reason": ""})
    );

    let task = rig.ok("/api/tasks/T-001").await;
    assert_eq!(keys(&task), sorted(&[TASK_ROW, TASK_DETAIL].concat()));
    assert_eq!((&task["worktree"], &task["files"]), (&json!("task/T-001 on w-02"), &json!(["src/**"])));
    assert_eq!(
        (
            &task["lease_mode"],
            &task["reads"],
            &task["exclusive"],
            &task["actual_files"],
            &task["lease_rev"],
            &task["base_sha"]
        ),
        (&json!("serial"), &json!([]), &json!([]), &json!([]), &json!(0), &json!(""))
    );
    assert_eq!(task["history"][0]["text"], "Claimed by builder-01");
    assert_eq!(rig.get("/api/tasks/T-404").await.0, 404);

    let status = rig.ok("/api/status").await;
    assert_eq!(
        (&status["configured"], &status["run"]["phase"], &status["run"]["paused"]),
        (&json!(true), &json!("discover"), &json!(false))
    );
    assert_eq!(status["tasks"], json!({"gate": 1, "running": 1, "waiting": 1}));
    assert_eq!(status["agents"], json!({"idle": 1, "tool": 1}));
    assert_eq!(status["gate"][0]["task"], "T-003");
    assert_eq!((&status["spend"][0]["provider"], &status["spend"][0]["state"]), (&json!("deepseek"), &json!("warn")));
    assert!(status.get("usage_by_role").is_none(), "nothing used today: left out");
    // Booked on today and the next day (UTC), so a test that runs across midnight still finds it.
    let now = andaime_store::now_ms();
    for day in [utc_day(now), utc_day(now + 86_400_000)] {
        let turn = Usage { input_tokens: 900, output_tokens: 40, cache_read_tokens: 300, ..Usage::default() };
        rig.store.add_usage(&day, "driftwood", "qwen", "worker", None, &turn).await.unwrap();
        rig.store.add_usage(&day, "driftwood", "qwen", "summary", None, &turn).await.unwrap();
        rig.store.add_usage(&day, "deepseek", "deepseek-flash", "plan", None, &turn).await.unwrap();
    }
    let status = rig.ok("/api/status").await;
    let roles: Vec<&str> =
        status["usage_by_role"].as_array().unwrap().iter().map(|r| r["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["plan", "worker", "summary"], "in the roles' order");
    assert_eq!(
        status["usage_by_role"][1],
        json!({"role": "worker", "requests": 1, "input": 900, "cached": 300, "output": 40, "dollars": null}),
        "no provider of this configuration has prices"
    );
    assert_eq!(rig.ok("/api/notes?q=anything").await, json!({"notes": []}));
    rig.stop().await;
}

/// The next event, or a failure after [`PATIENCE`].
async fn next(rx: &mut broadcast::Receiver<RunEvent>) -> RunEvent {
    tokio::time::timeout(PATIENCE, rx.recv()).await.expect("an event").unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_changes_are_stored_recorded_and_announced() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let mut rx = rig.events.subscribe();
    let store = &rig.store;
    let agent = |id: &'static str| async move { store.agent(id).await.unwrap().unwrap() };

    assert_eq!(rig.post("/api/agents/builder-01/pause", json!(null)).await, (200, json!({"ok": true})));
    assert_eq!(next(&mut rx).await, RunEvent::Agent { id: "builder-01".into() });
    let a = agent("builder-01").await;
    assert_eq!((a.state, a.paused_reason.as_str()), (AgentState::Paused, "Paused by the owner."));
    assert_eq!(rig.ok("/api/agents/builder-01").await["paused_reason"], "Paused by the owner.");
    rig.post("/api/agents/builder-01/resume", json!(null)).await;
    assert_eq!(next(&mut rx).await, RunEvent::Agent { id: "builder-01".into() });
    assert_eq!(agent("builder-01").await.state, AgentState::Idle);
    rig.post("/api/agents/builder-01/stop", json!(null)).await;
    next(&mut rx).await;
    assert_eq!(agent("builder-01").await.state, AgentState::Stopped);
    assert_eq!(rig.post("/api/agents/nobody/pause", json!(null)).await.0, 404);

    let (code, _) = rig.post("/api/agents/overseer/message", json!({"text": "  focus on checkout  "})).await;
    assert_eq!(code, 200);
    let reason = "The owner writes: focus on checkout".to_owned();
    assert_eq!(next(&mut rx).await, RunEvent::Escalation { agent: "owner".into(), reason }, "the overseer reviews it");
    assert_eq!(next(&mut rx).await, RunEvent::Agent { id: "overseer".into() });
    assert_eq!(rig.post("/api/agents/overseer/message", json!({"text": " "})).await.0, 400);
    let (code, _) = rig.post("/api/agents/builder-01/message", json!({"text": "hello"})).await;
    assert_eq!(code, 400, "no session runs to read it");

    assert_eq!(rig.post("/api/tasks/T-002/priority", json!({"priority": "path"})).await.0, 200);
    assert_eq!(next(&mut rx).await, RunEvent::Task { id: "T-002".into() });
    assert_eq!(rig.store.task("T-002").await.unwrap().unwrap().priority, "path");
    let bad = rig.post("/api/tasks/T-002/priority", json!({"priority": "urgent"})).await.0;
    assert!((400..500).contains(&bad), "an unknown priority is refused: {bad}");
    assert_eq!(rig.post("/api/tasks/T-404/priority", json!({"priority": "path"})).await.0, 404);

    let (code, added) = rig
        .post(
            "/api/tasks",
            json!({"title": "Search", "description": "", "cluster": "store", "done_test": "pytest", "files": ["src/search/**"], "deps": ["T-001"]}),
        )
        .await;
    assert_eq!((code, &added), (200, &json!({"id": "T-004"})));
    assert_eq!(next(&mut rx).await, RunEvent::Plan);
    assert_eq!(next(&mut rx).await, RunEvent::Task { id: "T-004".into() });
    let unknown = json!({"title": "x", "cluster": "store", "deps": ["T-999"]});
    assert_eq!(rig.post("/api/tasks", unknown).await.0, 400);

    assert_eq!(rig.post("/api/tasks/T-001/reassign", json!({"agent": ""})).await.0, 200);
    let t = rig.store.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner), (andaime_store::TaskState::Ready, None));
    assert_eq!(agent("builder-01").await.task_id, None);
    assert_eq!(rig.post("/api/tasks/T-003/reassign", json!({"agent": ""})).await.0, 400, "a task in the gate stays");

    let (code, made) = rig.post("/api/agents", json!({"cluster": "store"})).await;
    assert_eq!((code, &made), (200, &json!({"id": "builder-02"})));
    assert_eq!(rig.post("/api/clusters/store/pause", json!({"paused": true})).await.0, 200);
    assert_eq!(agent("builder-02").await.state, AgentState::Paused);
    assert_eq!(agent("builder-01").await.state, AgentState::Stopped, "a stopped agent stays stopped");
    rig.post("/api/clusters/store/pause", json!({"paused": false})).await;
    assert_eq!(agent("builder-02").await.state, AgentState::Idle);

    let mut rx = rig.events.subscribe();
    rig.post("/api/tasks/T-002/split", json!({"instructions": "API and UI apart"})).await;
    assert!(matches!(next(&mut rx).await, RunEvent::Escalation { reason, .. } if reason.contains("API and UI apart")));
    rig.post("/api/run/pause", json!({"paused": true})).await;
    assert_eq!(next(&mut rx).await, RunEvent::Run);
    assert_eq!(rig.ok("/api/status").await["run"]["paused"], true);

    let titles: Vec<String> = rig
        .ok("/api/events")
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["title"].as_str().unwrap().to_owned())
        .collect();
    for t in ["The owner paused builder-01", "The owner set the priority of T-002 to path", "The owner added T-004"] {
        assert!(titles.iter().any(|x| x == t), "{t} is recorded: {titles:?}");
    }
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_retires_ready_and_gate_queued_tasks_and_refuses_a_live_gate_attempt() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let run = rig.store.current_run("demo").await.unwrap().id;
    let new_task = |key: &str, deps: &[&str]| NewTask {
        key: key.into(),
        cluster: "store".into(),
        title: format!("Task {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        data: TaskData { files: vec!["src/retire/**".into()], ..TaskData::default() },
    };
    let ids =
        rig.store.add_tasks(run, vec![new_task("ready", &[]), new_task("after", &["ready"])]).await.unwrap().unwrap();
    let (ready, after) = (ids[0].clone(), ids[1].clone());
    assert_eq!(rig.store.task(&after).await.unwrap().unwrap().state, TaskState::Waiting);

    // A ready task retires over HTTP: its waiting dependent is released and the events announce it.
    let mut rx = rig.events.subscribe();
    let (code, body) = rig.post(&format!("/api/tasks/{ready}/retire"), json!({"reason": "duplicate of T-001"})).await;
    assert_eq!((code, body), (200, json!({"ok": true})));
    assert_eq!(next(&mut rx).await, RunEvent::Task { id: ready.clone() });
    assert_eq!(next(&mut rx).await, RunEvent::Plan);
    let t = rig.store.task(&ready).await.unwrap().unwrap();
    assert_eq!((t.state, t.owner), (TaskState::Replaced, None));
    let after_row = rig.store.task(&after).await.unwrap().unwrap();
    assert_eq!((after_row.state, after_row.deps), (TaskState::Ready, Vec::new()));
    let event = rig
        .store
        .recent_events(50)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "task" && e.subject == ready && e.title == format!("The owner retired {ready}"))
        .expect("the owner's retirement note");
    assert_eq!(event.detail, "duplicate of T-001");
    let audit = rig.store.audit_for_project("demo", 100).await.unwrap();
    assert!(
        audit.iter().any(|r| r.action == "task.retire"
            && r.target == ready
            && r.outcome == andaime_store::AuditOutcome::Ok
            && r.detail == "duplicate of T-001"),
        "{audit:?}"
    );
    assert_eq!(rig.get(&format!("/api/tasks/{ready}")).await.0, 404, "a retired task left the graph");
    assert_eq!(rig.post("/api/tasks/T-404/retire", json!({"reason": "x"})).await.0, 404);
    let bad = rig.post(&format!("/api/tasks/{after}/retire"), json!({"reason": "x", "extra": true})).await.0;
    assert!((400..500).contains(&bad), "unknown fields are refused: {bad}");
    assert_eq!(rig.store.task(&after).await.unwrap().unwrap().state, TaskState::Ready, "the bad request wrote nothing");

    // A gate entry with an active attempt refuses the retirement, leaving the attempt and entry alone.
    let gate = rig.store.gate_open_entries(run).await.unwrap().into_iter().find(|g| g.task_id == "T-003").unwrap();
    let no = rig.store.gate_attempt_next_no(gate.id).await.unwrap();
    let attempt = rig
        .store
        .claim_gate_attempt(
            gate.id,
            no,
            0,
            "w-02",
            "gate-attempts/demo/check",
            "gate/T-003",
            "fp",
            "",
            andaime_store::AttemptCarry::default(),
        )
        .await
        .unwrap()
        .expect("the gate attempt is claimed");
    let (code, body) = rig.post("/api/tasks/T-003/retire", json!({"reason": "stale"})).await;
    assert_eq!(code, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("checking it now"), "{body}");
    assert_eq!(rig.store.task("T-003").await.unwrap().unwrap().state, TaskState::Gate);
    let row = rig.store.gate_row(gate.id).await.unwrap().unwrap();
    assert_eq!((row.state, row.done_at), (andaime_store::GateState::Checking, None));
    assert_eq!(
        rig.store.gate_attempt(attempt.id).await.unwrap().unwrap().state,
        andaime_store::AttemptState::Running,
        "the live attempt is not cancelled"
    );
    assert_eq!(rig.store.gate_open_entries(run).await.unwrap().len(), 1);

    // Once the attempt is over, the project-scoped route withdraws the entry and keeps its history.
    assert!(rig.store.attempt_supersede(attempt.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    let mut rx = rig.events.subscribe();
    let (code, body) = rig.post("/api/projects/demo/tasks/T-003/retire", json!({"reason": "stale gate entry"})).await;
    assert_eq!((code, body), (200, json!({"ok": true})));
    assert_eq!(next(&mut rx).await, RunEvent::Task { id: "T-003".into() });
    assert_eq!(next(&mut rx).await, RunEvent::Plan);
    let t = rig.store.task("T-003").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner), (TaskState::Replaced, None));
    let row = rig.store.gate_row(gate.id).await.unwrap().unwrap();
    assert_eq!(row.state, andaime_store::GateState::SentBack);
    assert!(row.done_at.is_some());
    assert!(row.reason.contains("retired by owner") && row.reason.contains("stale gate entry"), "{}", row.reason);
    assert!(rig.store.gate_open_entries(run).await.unwrap().is_empty());
    assert!(rig.store.gate_waiting_entries(run).await.unwrap().is_empty());
    assert!(rig.store.gate_next(run).await.unwrap().is_none());
    let history = rig.store.gate_attempts(gate.id).await.unwrap();
    assert_eq!(history.len(), 1, "gate attempt history is kept");
    assert_eq!(history[0].state, andaime_store::AttemptState::Superseded);
    rig.stop().await;
}

/// Runs git in `dir` with an empty HOME, as the repository test harnesses do.
fn git_cli(dir: &std::path::Path, home: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_force_retires_a_gate_task_with_a_live_attempt() {
    use andaime_store::{AttemptCarry, AttemptState, EnrollOutcome, Enrollment, GateState, NewExec, NewToken};

    let rig = Rig::start(true).await;
    rig.seed().await;
    let run = rig.store.current_run("demo").await.unwrap().id;

    // T-003 is in the gate's line; add a task that waits on it.
    let after = rig
        .store
        .add_tasks(
            run,
            vec![NewTask {
                key: "after".into(),
                cluster: "store".into(),
                title: "After T-003".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: vec!["T-003".into()],
                data: TaskData { files: vec!["src/after/**".into()], ..TaskData::default() },
            }],
        )
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    assert_eq!(rig.store.task(&after).await.unwrap().unwrap().state, TaskState::Waiting);

    // A real repository with the task's branch and the gate attempt's branch.
    let src_dir = tempfile::tempdir().unwrap();
    let git_home = tempfile::tempdir().unwrap();
    let src = src_dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    git_cli(&src, git_home.path(), &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('a')\n").unwrap();
    git_cli(&src, git_home.path(), &["add", "."]);
    git_cli(&src, git_home.path(), &["commit", "--quiet", "-m", "first"]);
    rig.ctx.repos.init("demo").await.unwrap();
    let main = rig.ctx.repos.import("demo", &src).await.unwrap();
    let bare = rig.ctx.repos.path("demo").unwrap();
    let bare_home = bare.parent().unwrap().join(".home");

    // An enrolled worker, a live gate attempt and one of its open gate execs.
    rig.store
        .create_token(NewToken { id: "t1", secret: "s", label: "", max_uses: 4, ttl: Duration::from_secs(600) })
        .await
        .unwrap();
    let enrolled = rig
        .store
        .enroll_worker(
            Enrollment {
                token_id: "t1".into(),
                secret: "s".into(),
                name: "gate-worker".into(),
                capabilities: json!({}),
            },
            |id| Ok((String::new(), format!("fp-{id}"))),
        )
        .await
        .unwrap();
    let EnrollOutcome::Enrolled { worker_id, .. } = enrolled else { panic!("the worker enrolled") };
    let gate = rig.store.gate_open_entries(run).await.unwrap().into_iter().find(|g| g.task_id == "T-003").unwrap();
    let no = rig.store.gate_attempt_next_no(gate.id).await.unwrap();
    let gate_branch = format!("gate/T-003.{}.{}.test", gate.id, no);
    git_cli(&bare, &bare_home, &["update-ref", "refs/heads/task/T-003", main.as_str()]);
    git_cli(&bare, &bare_home, &["update-ref", &format!("refs/heads/{gate_branch}"), main.as_str()]);
    let attempt = rig
        .store
        .claim_gate_attempt(
            gate.id,
            no,
            0,
            &worker_id,
            "gate-attempts/demo/1.0.dir",
            &gate_branch,
            "fp",
            "",
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .expect("the gate attempt is claimed");
    let exec_id = format!("gate.T-003.{}.{}.check0", gate.id, no);
    let (exec, created) = rig
        .store
        .create_exec(NewExec {
            id: Some(exec_id.clone()),
            worker_id: worker_id.clone(),
            tool: "shell".into(),
            input: json!({"command": "cargo test"}),
            cwd: None,
            timeout_secs: 60,
            requested_by: "gate".into(),
        })
        .await
        .unwrap();
    assert!(created, "{}", exec.id);
    rig.store.set_meta(&format!("gate_progress.{}", gate.id), "{}").await.unwrap();

    // Unknown fields are still refused, even with force, and write nothing.
    let bad = rig.post("/api/tasks/T-003/retire", json!({"reason": "x", "force": true, "extra": true})).await;
    assert!((400..500).contains(&bad.0), "unknown fields are refused: {bad:?}");
    assert_eq!(rig.store.task("T-003").await.unwrap().unwrap().state, TaskState::Gate);
    assert_eq!(rig.store.gate_attempt(attempt.id).await.unwrap().unwrap().state, AttemptState::Running);

    // Without force, a live gate attempt still refuses the retirement without mutation.
    let (code, body) = rig.post("/api/tasks/T-003/retire", json!({"reason": "stale", "force": false})).await;
    assert_eq!(code, 409, "{body}");
    assert!(body["error"].as_str().unwrap().contains("checking it now"), "{body}");
    assert_eq!(rig.store.task("T-003").await.unwrap().unwrap().state, TaskState::Gate);
    let row = rig.store.gate_row(gate.id).await.unwrap().unwrap();
    assert_eq!((row.state, row.done_at), (GateState::Checking, None));
    assert_eq!(rig.store.gate_attempt(attempt.id).await.unwrap().unwrap().state, AttemptState::Running);
    assert!(rig.store.exec(&exec_id).await.unwrap().unwrap().is_open(), "the gate exec is still open");
    assert_eq!(rig.ctx.repos.rev("demo", &gate_branch).await.unwrap().as_deref(), Some(main.as_str()));
    assert_eq!(rig.store.task(&after).await.unwrap().unwrap().state, TaskState::Waiting);
    assert_eq!(rig.store.meta(&format!("gate_progress.{}", gate.id)).await.unwrap().as_deref(), Some("{}"));

    // force=true retires it: the attempt is superseded, its exec abandoned and its gate branch
    // deleted (the task branch stays), the entry is closed and the dependent is released.
    let mut rx = rig.events.subscribe();
    let (code, body) = rig.post("/api/tasks/T-003/retire", json!({"reason": "audit stuck", "force": true})).await;
    assert_eq!((code, body), (200, json!({"ok": true})));
    assert_eq!(next(&mut rx).await, RunEvent::Task { id: "T-003".into() });
    assert_eq!(next(&mut rx).await, RunEvent::Gate);
    assert_eq!(next(&mut rx).await, RunEvent::Plan);

    let t = rig.store.task("T-003").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner), (TaskState::Replaced, None));
    assert_eq!(t.data.files, ["src/**"], "task data is kept");
    let row = rig.store.gate_row(gate.id).await.unwrap().unwrap();
    assert_eq!(row.state, GateState::SentBack);
    assert!(row.done_at.is_some());
    assert!(row.reason.contains("retired by owner") && row.reason.contains("audit stuck"), "{}", row.reason);
    assert_eq!(rig.store.meta(&format!("gate_progress.{}", gate.id)).await.unwrap(), None);
    assert!(rig.store.gate_open_entries(run).await.unwrap().is_empty());
    assert!(rig.store.gate_waiting_entries(run).await.unwrap().is_empty());
    assert!(rig.store.gate_next(run).await.unwrap().is_none());

    let attempt_row = rig.store.gate_attempt(attempt.id).await.unwrap().unwrap();
    assert_eq!(attempt_row.state, AttemptState::Superseded);
    assert_eq!(attempt_row.cause, "retired");
    assert!(
        attempt_row.reason.contains("retired by owner") && attempt_row.reason.contains("audit stuck"),
        "{}",
        attempt_row.reason
    );
    assert!(attempt_row.ended_at.is_some());
    assert!(!attempt_row.dir_clean, "cleanup still owns the attempt's directory");
    let history = rig.store.gate_attempts(gate.id).await.unwrap();
    assert_eq!(history.len(), 1, "gate attempt history is kept");

    let exec = rig.store.exec(&exec_id).await.unwrap().unwrap();
    assert!(!exec.is_open(), "the live gate exec was abandoned");
    let out = exec.output.expect("the abandoned exec has an error output");
    assert!(
        out.is_error && out.content.contains("retired by owner") && out.content.contains("audit stuck"),
        "{}",
        out.content
    );

    assert_eq!(rig.ctx.repos.rev("demo", &gate_branch).await.unwrap(), None, "the gate branch was deleted");
    assert_eq!(
        rig.ctx.repos.rev("demo", "task/T-003").await.unwrap().as_deref(),
        Some(main.as_str()),
        "the task branch is kept"
    );
    assert_eq!(rig.ctx.repos.rev("demo", "main").await.unwrap().as_deref(), Some(main.as_str()), "main did not move");

    let after_row = rig.store.task(&after).await.unwrap().unwrap();
    assert_eq!((after_row.state, after_row.deps), (TaskState::Ready, Vec::new()));

    let note = rig
        .store
        .recent_events(50)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "task" && e.subject == "T-003" && e.title == "The owner retired T-003")
        .expect("the owner's retirement note");
    assert!(note.detail.contains("force=true") && note.detail.contains("audit stuck"), "{}", note.detail);
    let audit = rig.store.audit_for_project("demo", 100).await.unwrap();
    assert!(
        audit.iter().any(|r| r.action == "task.retire"
            && r.target == "T-003"
            && r.outcome == andaime_store::AuditOutcome::Ok
            && r.detail.contains("force=true")
            && r.detail.contains("audit stuck")),
        "{audit:?}"
    );
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_narrows_and_releases_leases_and_adds_leased_tasks() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let mut rx = rig.events.subscribe();

    // Narrow T-001's lease (currently src/**) to two concrete files.
    let long_reason = format!("smaller\n{}", "x".repeat(1500));
    let narrow = |body: Value| rig.post("/api/tasks/T-001/lease/narrow", body);
    let (code, ok_body) =
        narrow(json!({"lease_rev": 0, "files": ["src/a.rs", "src/b.rs"], "reason": long_reason})).await;
    assert_eq!((code, ok_body), (200, json!({"ok": true})));
    let mut got = vec![next(&mut rx).await, next(&mut rx).await];
    assert!(got.contains(&RunEvent::Task { id: "T-001".into() }) && got.contains(&RunEvent::Gate), "{got:?}");
    let t = rig.store.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.data.files.clone(), t.data.lease_rev), (vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()], 1));
    let recent = rig.store.recent_events(20).await.unwrap();
    let lease_events: Vec<_> = recent.iter().filter(|e| e.kind == "lease").collect();
    assert_eq!(lease_events.len(), 1);
    assert_eq!(lease_events[0].title, "T-001's lease narrowed");
    assert!(lease_events[0].detail.contains("by owner"), "{}", lease_events[0].detail);
    for event in recent.iter().filter(|e| e.title.contains("narrowed")) {
        assert!(event.detail.chars().filter(|c| *c == 'x').count() <= 500, "bounded reason: {}", event.detail.len());
        assert!(!event.detail.contains('\n'), "flattened reason: {:?}", event.detail);
    }

    // Stale revision is a conflict; a non-subset is a bad request; unknown task is 404.
    assert_eq!(narrow(json!({"lease_rev": 0, "files": ["src/a.rs"]})).await.0, 409);
    assert_eq!(narrow(json!({"lease_rev": 1, "files": ["docs/x.md"]})).await.0, 400);
    assert_eq!(rig.post("/api/tasks/T-404/lease/narrow", json!({"lease_rev": 0, "reads": []})).await.0, 404);
    // A task in the merge gate holds its lease.
    assert_eq!(rig.post("/api/tasks/T-003/lease/narrow", json!({"lease_rev": 0, "files": ["src/c.rs"]})).await.0, 409);

    // Release one file, then refuse releasing the last build file.
    assert_eq!(rig.post("/api/tasks/T-001/lease/release", json!({"lease_rev": 1, "files": ["src/a.rs"]})).await.0, 200);
    got = vec![next(&mut rx).await, next(&mut rx).await];
    assert!(got.contains(&RunEvent::Task { id: "T-001".into() }) && got.contains(&RunEvent::Gate), "{got:?}");
    let t = rig.store.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.data.files.clone(), t.data.lease_rev), (vec!["src/b.rs".to_owned()], 2));
    assert_eq!(rig.post("/api/tasks/T-001/lease/release", json!({"lease_rev": 2, "files": ["src/b.rs"]})).await.0, 400);
    // Project-scoped alias works with the current revision.
    assert_eq!(
        rig.post("/api/projects/demo/tasks/T-001/lease/narrow", json!({"lease_rev": 2, "reads": []})).await.0,
        200
    );
    let _ = rx.try_recv();

    // The owner's add_task accepts reads, exclusive and lease_mode.
    let (code, added) = rig
        .post(
            "/api/tasks",
            json!({
                "title": "Refund page", "description": "", "cluster": "store", "done_test": "pytest",
                "files": ["src/refund/**"], "reads": ["docs/refund.md"],
                "exclusive": ["resource:payments", "migrations/**"], "lease_mode": "optimistic"
            }),
        )
        .await;
    assert_eq!(code, 200, "{added}");
    let id = added["id"].as_str().unwrap();
    let added_task = rig.store.task(id).await.unwrap().unwrap();
    assert_eq!(added_task.data.reads, ["docs/refund.md"]);
    assert_eq!(added_task.data.exclusive, ["resource:payments", "migrations/**"]);
    assert_eq!(added_task.data.lease_mode, andaime_store::LeaseMode::Optimistic);
    rig.stop().await;
}

// ---- the live socket ---------------------------------------------------------------------------

/// A WebSocket client just big enough for the panel's live socket: text frames only.
struct Live {
    s: TcpStream,
}

impl Live {
    async fn connect(rig: &Rig) -> Self {
        let mut s = TcpStream::connect(("127.0.0.1", rig.port)).await.unwrap();
        let req = format!(
            "GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
             Authorization: Bearer {}\r\n\r\n",
            rig.port, rig.token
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

    async fn send(&mut self, text: &str) {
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

    async fn recv(&mut self) -> Value {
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

    /// The next message of `kind` that passes `ok`.
    async fn until(&mut self, kind: &str, ok: impl Fn(&Value) -> bool) -> Value {
        let wait = async {
            loop {
                let m = self.recv().await;
                if m["type"] == kind && ok(&m["data"]) {
                    return m["data"].clone();
                }
            }
        };
        tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {kind}"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_live_socket_pushes_the_watched_page_after_run_events() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let mut live = Live::connect(&rig).await;
    live.send(r#"{"type":"watch","page":"agents","detail":"builder-01"}"#).await;
    let page = live.until("agents", |_| true).await;
    assert_eq!(page["agents"][0]["state"], "tool");
    let detail = live.until("agent", |_| true).await;
    assert_eq!((&detail["id"], &detail["layers"].as_array().unwrap().len()), (&json!("builder-01"), &5));

    rig.store.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
    rig.events.send(RunEvent::Agent { id: "builder-01".into() }).unwrap();
    let page = live.until("agents", |d| d["agents"][0]["state"] == "thinking").await;
    assert_eq!(page["counts"]["thinking"], 1);

    live.send(r#"{"type":"watch","page":"tasks","detail":"T-002"}"#).await;
    let tasks = live.until("tasks", |_| true).await;
    assert_eq!(tasks["counts"]["total"], 3);
    let task = live.until("task", |_| true).await;
    assert_eq!(task["deps"], json!(["T-001"]));
    rig.store.set_task_priority("T-002", "path").await.unwrap();
    rig.events.send(RunEvent::Task { id: "T-002".into() }).unwrap();
    let task = live.until("task", |d| d["priority"] == "path").await;
    assert_eq!(task["id"], "T-002");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_run_a_watched_page_is_pushed_empty() {
    let rig = Rig::start(false).await;
    let mut live = Live::connect(&rig).await;
    live.send(r#"{"type":"watch","page":"tasks","detail":null}"#).await;
    let tasks = live.until("tasks", |_| true).await;
    assert_eq!((&tasks["tasks"], &tasks["counts"]["total"]), (&json!([]), &json!(0)));
    rig.stop().await;
}

const TRANSCRIPT: &[&str] = &[
    "agent",
    "role",
    "session",
    "kind",
    "task",
    "state",
    "doing",
    "mid_turn",
    "ended",
    "started_at",
    "skipped",
    "entries",
    "live",
];
const ENTRY: &[&str] =
    &["seq", "at", "role", "title", "folded", "text", "reasoning", "calls", "call_id", "tool", "pictures"];

fn seqs(v: &Value) -> Vec<i64> {
    v["entries"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect()
}

fn stored(m: &andaime_core::ChatMessage) -> String {
    serde_json::to_string(m).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_transcript_is_read_along_after_a_seq() {
    use andaime_core::{ChatMessage, ToolCall};
    let rig = Rig::start(true).await;
    rig.seed().await;
    let s = &rig.store;
    let path = "/api/agents/builder-01/messages";
    let r = rig.http.get(format!("{}{path}", rig.base)).send().await.unwrap();
    assert_eq!(r.status(), 401, "it needs a sign-in");
    let (code, body) = rig.get("/api/agents/nobody/messages").await;
    assert_eq!((code, &body["error"]), (404, &json!("no such agent")));

    let before = rig.ok(path).await;
    assert_eq!(keys(&before), sorted(TRANSCRIPT));
    assert_eq!((&before["session"], &before["entries"], &before["kind"]), (&json!(0), &json!([]), &json!("")));

    let packet = stored(&ChatMessage::user_text("Task T-001: Checkout page"));
    let n = s.start_agent_session("builder-01", "task", Some("T-001"), &packet).await.unwrap();
    let call = ToolCall { id: "c1".into(), name: "shell".into(), arguments: r#"{"command":"cargo test"}"#.into() };
    let ask = ChatMessage::Assistant {
        reasoning: Some("tests first".into()),
        text: Some("x".repeat(40_000)),
        tool_calls: vec![call],
    };
    s.put_message("builder-01", n, 1, &stored(&ask), Some("qwen")).await.unwrap();
    let file = format!("{}.png", "a".repeat(64));
    let seen = andaime_core::Picture { file: Some(file.clone()), ..andaime_core::Picture::new("/", "image/png", "") };
    let result = ChatMessage::Tool { call_id: "c1".into(), content: "ok".into(), pictures: vec![seen] };
    s.put_message("builder-01", n, 2, &stored(&result), None).await.unwrap();

    let t = rig.ok(path).await;
    assert_eq!((&t["session"], &t["kind"], &t["task"]), (&json!(n), &json!("task"), &json!("T-001")));
    assert_eq!((&t["state"], &t["mid_turn"], &t["ended"]), (&json!("tool"), &json!(true), &json!("")));
    assert_eq!(seqs(&t), [-1, 0, 1, 2]);
    let e = &t["entries"];
    assert_eq!(keys(&e[0]), sorted(ENTRY));
    assert_eq!(
        (&e[0]["role"], &e[0]["title"], &e[0]["folded"]),
        (&json!("system"), &json!("System prompt"), &json!(true))
    );
    assert!(e[0]["text"].as_str().unwrap().contains("Build it well."), "the cluster's playbook is in it");
    assert_eq!((&e[1]["title"], &e[1]["text"]), (&json!("Task packet"), &json!("Task T-001: Checkout page")));
    assert_eq!((&e[2]["role"], &e[2]["reasoning"]), (&json!("assistant"), &json!("tests first")));
    assert_eq!(e[2]["calls"], json!([{"id": "c1", "name": "shell", "arguments": r#"{"command":"cargo test"}"#}]));
    let text = e[2]["text"].as_str().unwrap();
    assert!(text.len() <= 16 * 1024 + 64 && text.contains("KB cut"), "a long text is cut: {}", text.len());
    assert_eq!((&e[3]["role"], &e[3]["tool"], &e[3]["call_id"]), (&json!("tool"), &json!("shell"), &json!("c1")));
    assert_eq!(e[3]["pictures"], json!([{"file": file, "label": "/"}]));

    let later = rig.ok(&format!("{path}?session={n}&after=1")).await;
    assert_eq!(seqs(&later), [2], "only what came after, without the system prompt");
    assert_eq!(later["entries"][0]["tool"], "shell", "named from the request before `after`");
    assert!(rig.ok(&format!("{path}?session={n}&after=2")).await["entries"].as_array().unwrap().is_empty());
    assert_eq!(
        seqs(&rig.ok(&format!("{path}?session=99&after=1")).await),
        [-1, 0, 1, 2],
        "another session starts over"
    );

    for seq in 3..603u64 {
        s.put_message("builder-01", n, seq, &stored(&ChatMessage::user_text(format!("note {seq}"))), None)
            .await
            .unwrap();
    }
    let full = rig.ok(path).await;
    let got = seqs(&full);
    assert!(got.len() <= 500, "{} entries", got.len());
    assert_eq!((got.first(), got.get(1), got.last()), (Some(&-1), Some(&105), Some(&602)), "the newest, oldest first");
    assert_eq!(full["skipped"], 105);

    // The control agents' sessions read the same way.
    let review =
        s.start_agent_session("overseer", "review", None, &stored(&ChatMessage::user_text("Review"))).await.unwrap();
    s.put_message("overseer", review, 1, &stored(&ChatMessage::assistant_text("All good.")), Some("ds")).await.unwrap();
    let o = rig.ok("/api/agents/overseer/messages").await;
    assert_eq!((&o["role"], &o["kind"], &o["mid_turn"]), (&json!("Overseer"), &json!("review"), &json!(false)));
    assert_eq!(seqs(&o), [-1, 0, 1]);
    assert_eq!(o["entries"][2]["text"], "All good.");

    let demo = rig.ok("/api/agents/anyone/messages?demo=1").await;
    assert_eq!(keys(&demo), sorted(TRANSCRIPT));
    assert_eq!(demo["agent"], "anyone");
    assert!(seqs(&rig.ok("/api/agents/anyone/messages?demo=1&after=5").await).iter().all(|s| *s > 5));
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_is_served_to_whoever_may_read_agents() {
    let rig = Rig::start(true).await;
    let data = tempfile::tempdir().unwrap();
    let (kept, gone) = (format!("{}.png", "a".repeat(64)), format!("{}.png", "b".repeat(64)));
    let bytes: &[u8] = b"\x89PNG\r\n\x1a\nrest";
    std::fs::create_dir(data.path().join("pictures")).unwrap();
    std::fs::write(data.path().join("pictures").join(&kept), bytes).unwrap();
    std::fs::write(data.path().join("owner.token"), "secret").unwrap();
    let url = |file: &str| format!("{}/api/pictures/{file}", rig.base);
    let get = |file: &str| rig.http.get(url(file)).bearer_auth(&rig.token).send();

    let r = rig.http.get(url(&kept)).send().await.unwrap();
    assert_eq!(r.status(), 401, "it needs a sign-in");
    assert_eq!(get(&kept).await.unwrap().status(), 404, "this controller keeps none yet");
    rig.ctx.hub.set_pictures(andaime_controller::pictures::Pictures::new(data.path()));

    let r = get(&kept).await.unwrap();
    assert_eq!(r.status(), 200);
    let header = |name: &str| r.headers()[name].to_str().unwrap().to_owned();
    assert_eq!(header("content-type"), "image/png");
    assert_eq!(header("x-content-type-options"), "nosniff");
    assert_eq!(header("cache-control"), "private, max-age=86400, immutable");
    assert_eq!(r.bytes().await.unwrap(), bytes);

    for name in [gone.as_str(), "..%2Fowner.token", "owner.token", "%2e%2e%2fowner.token"] {
        let r = get(name).await.unwrap();
        assert_eq!(r.status(), 404, "{name}");
        assert_eq!(r.headers()["cache-control"], "no-store", "{name}");
        assert!(!r.text().await.unwrap().contains("secret"));
    }
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_turn_in_flight_streams_into_the_transcript_until_it_is_stored() {
    use andaime_agent::{Journal, Streaming};
    use andaime_controller::run::journal::StoreJournal;
    use andaime_core::{ChatMessage, StreamEvent, ToolCall};
    let rig = Rig::start(true).await;
    rig.seed().await;
    let s = &rig.store;
    let path = "/api/agents/builder-01/messages";
    let n = s
        .start_agent_session("builder-01", "task", Some("T-001"), &stored(&ChatMessage::user_text("Do it")))
        .await
        .unwrap();
    s.set_agent_activity("builder-01", AgentState::Thinking, "qwen").await.unwrap();
    assert_eq!(rig.ok(path).await["live"], Value::Null, "nothing in flight yet");

    let journal = StoreJournal::new(rig.ctx.clone(), "builder-01", n);
    journal.streaming(Streaming::Started);
    let live = rig.ok(path).await["live"].clone();
    assert_eq!((&live["reasoning"], &live["text"], &live["calls"]), (&json!(""), &json!(""), &json!([])));
    assert!(live["started_at"].as_i64().unwrap() > 0);
    for e in [
        StreamEvent::ReasoningDelta { text: "The test ".into() },
        StreamEvent::ReasoningDelta { text: "names it.".into() },
        StreamEvent::TextDelta { text: "Running the tests.".into() },
        StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "shell".into() },
        StreamEvent::ToolCallArgsDelta { index: 0, delta: r#"{"command":"car"#.into() },
    ] {
        journal.streaming(Streaming::Event(&e));
    }
    let live = rig.ok(&format!("{path}?session={n}&after=0")).await["live"].clone();
    assert_eq!((&live["reasoning"], &live["text"]), (&json!("The test names it."), &json!("Running the tests.")));
    assert_eq!(live["calls"], json!([{"id": "c1", "name": "shell", "arguments": r#"{"command":"car"#}]));
    assert_eq!(live["trimmed"], 0);

    s.set_agent_activity("builder-01", AgentState::Queued, "").await.unwrap();
    assert_eq!(rig.ok(path).await["live"], Value::Null, "only a thinking agent has a turn in flight");
    s.set_agent_activity("builder-01", AgentState::Thinking, "qwen").await.unwrap();

    let call = ToolCall { id: "c1".into(), name: "shell".into(), arguments: r#"{"command":"cargo test"}"#.into() };
    let answer = ChatMessage::Assistant {
        reasoning: Some("The test names it.".into()),
        text: Some("Running the tests.".into()),
        tool_calls: vec![call],
    };
    journal.message(1, &answer, Some("qwen")).await.unwrap();
    let t = rig.ok(&format!("{path}?session={n}&after=0")).await;
    assert_eq!(t["live"], Value::Null, "stored, the turn is an entry");
    assert_eq!((seqs(&t), &t["entries"][0]["reasoning"]), (vec![1], &json!("The test names it.")));

    journal.streaming(Streaming::Started);
    journal.streaming(Streaming::Event(&StreamEvent::TextDelta { text: "Shall I".into() }));
    assert_eq!(rig.ok(path).await["live"]["text"], "Shall I");
    journal.streaming(Streaming::Dropped);
    assert_eq!(rig.ok(path).await["live"], Value::Null, "a thrown-away answer goes");
    journal.streaming(Streaming::Started);
    assert!(rig.ok(path).await["live"].is_object());
    drop(journal);
    assert_eq!(rig.ok(path).await["live"], Value::Null, "a session that ends leaves nothing in flight");

    assert_eq!(rig.ok("/api/agents/anyone/messages?demo=1").await["live"], Value::Null);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workers_window_lists_the_agents_on_it() {
    use andaime_store::{EnrollOutcome, Enrollment, NewToken};
    let rig = Rig::start(true).await;
    rig.seed().await;
    let s = &rig.store;
    assert_eq!(rig.get("/api/workers/w-02/agents").await.0, 404, "not enrolled");
    let new = NewToken { id: "t1", secret: "s", label: "", max_uses: 2, ttl: Duration::from_secs(600) };
    s.create_token(new).await.unwrap();
    let caps = json!({"os": "linux", "arch": "x86_64", "hostname": "vm", "cpus": 8, "memory_mb": 16_384,
                      "disk_free_mb": 1, "isolation": "vm", "tools": [], "labels": ["gpu"], "slots": 4});
    for name in ["vm-1", "vm-2"] {
        let req =
            Enrollment { token_id: "t1".into(), secret: "s".into(), name: name.into(), capabilities: caps.clone() };
        let outcome = s.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap();
        assert!(matches!(outcome, EnrollOutcome::Enrolled { .. }));
    }

    let w = rig.ok("/api/workers/w-02/agents").await;
    assert_eq!(keys(&w), sorted(&["id", "name", "state", "facts", "running", "slots", "agents"]));
    assert_eq!((&w["name"], &w["state"], &w["slots"]), (&json!("vm-2"), &json!("offline"), &json!(4)));
    assert_eq!(w["facts"], json!(["linux x86_64", "8 CPUs", "16 GB", "4 slots", "vm", "gpu"]));
    assert_eq!(
        w["agents"],
        json!([{"id": "builder-01", "role": "Builder", "state": "tool", "doing": "cargo test -p shop (1m 2s)",
                "task": "T-001", "task_title": "Checkout page", "since": null}])
    );
    s.start_agent_session("builder-01", "task", Some("T-001"), "packet").await.unwrap();
    assert!(rig.ok("/api/workers/w-02/agents").await["agents"][0]["since"].as_i64().unwrap() > 0);
    assert_eq!(rig.ok("/api/workers/w-01/agents").await["agents"], json!([]));

    let demo = rig.ok("/api/workers/w-01/agents?demo=1").await;
    assert_eq!((&demo["name"], &demo["state"]), (&json!("metal-01"), &json!("online")));
    assert_eq!(rig.get("/api/workers/w-99/agents?demo=1").await.0, 404);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_users_roles_sessions_audit_and_csrf() {
    use andaime_store::ProjectRole;
    let rig = Rig::start(true).await;
    rig.seed().await;
    let (base, http) = (rig.base.clone(), rig.http.clone());
    let bearer = format!("Bearer {}", rig.token);

    // No credential: 401.
    assert_eq!(http.get(format!("{base}/api/agents")).send().await.unwrap().status(), 401);
    let me: Value = http
        .get(format!("{base}/api/auth/me"))
        .header("authorization", &bearer)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!((me["global_role"].as_str(), me["user"]["username"].as_str()), (Some("admin"), Some("owner")));

    // Admin creates a user with a password and adds them as a viewer of the legacy project.
    let created: Value = http
        .post(format!("{base}/api/users"))
        .header("authorization", &bearer)
        .json(&json!({"username": "alice", "display_name": "Alice", "password": "correct horse battery staple"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let alice_id = created["user"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["user"]["global_role"], "member");
    let added = http
        .post(format!("{base}/api/projects/demo/members"))
        .header("authorization", &bearer)
        .json(&json!({"user_id": alice_id, "role": "viewer"}))
        .send()
        .await
        .unwrap();
    assert_eq!(added.status(), 200);

    // Password sign-in: a wrong password is the same generic 401, the right one gives a session.
    let wrong = http
        .post(format!("{base}/api/login"))
        .json(&json!({"username": "alice", "password": "wrong password 12345"}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401);
    let ok = http
        .post(format!("{base}/api/login"))
        .json(&json!({"username": "alice", "password": "correct horse battery staple"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    let set = ok.headers()["set-cookie"].to_str().unwrap().to_owned();
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict"), "{set}");
    let alice_cookie = set.split(';').next().unwrap().to_owned();

    let me: Value = http
        .get(format!("{base}/api/auth/me"))
        .header("cookie", &alice_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["memberships"][0]["project"], "demo");
    assert_eq!(me["memberships"][0]["role"], "viewer");

    // A viewer reads the project, but mutations need CSRF and a role that allows them.
    assert_eq!(
        http.get(format!("{base}/api/agents")).header("cookie", &alice_cookie).send().await.unwrap().status(),
        200
    );
    let pause = || {
        http.post(format!("{base}/api/agents/builder-01/pause"))
            .header("cookie", &alice_cookie)
            .header("x-andaime-request", "1")
    };
    assert_eq!(
        http.post(format!("{base}/api/agents/builder-01/pause"))
            .header("cookie", &alice_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        403,
        "a cookie mutation without X-Andaime-Request"
    );
    assert_eq!(pause().send().await.unwrap().status(), 403, "viewer cannot pause an agent");
    let retire = || {
        http.post(format!("{base}/api/tasks/T-002/retire"))
            .header("cookie", &alice_cookie)
            .header("x-andaime-request", "1")
            .json(&json!({"reason": "viewer attempt"}))
    };
    assert_eq!(retire().send().await.unwrap().status(), 403, "viewer cannot retire a task");
    assert_eq!(
        pause().header("origin", "https://evil.example").send().await.unwrap().status(),
        403,
        "a foreign Origin is refused even with the header"
    );
    assert_eq!(
        http.get(format!("{base}/api/workers")).header("cookie", &alice_cookie).send().await.unwrap().status(),
        403,
        "project roles get no global fleet access"
    );

    // Promote to operator: pause and retire now work, and the change is audited.
    let promoted = http
        .patch(format!("{base}/api/projects/demo/members/{alice_id}"))
        .header("authorization", &bearer)
        .json(&json!({"role": "operator"}))
        .send()
        .await
        .unwrap();
    assert_eq!(promoted.status(), 200);
    assert_eq!(pause().send().await.unwrap().status(), 200);
    assert_eq!(retire().send().await.unwrap().status(), 200, "operator may retire a task");

    // Audit rows name the actor and never contain passwords or session values.
    let audit: Value = http
        .get(format!("{base}/api/audit"))
        .header("authorization", &bearer)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = audit.as_array().unwrap();
    assert!(rows.iter().any(|r| r["action"] == "user.create" && r["actor_user_id"] == "owner"), "{rows:?}");
    assert!(rows.iter().any(|r| r["action"] == "auth.login" && r["outcome"] == "failed"), "{rows:?}");
    assert!(rows.iter().any(|r| r["action"] == "auth.login" && r["outcome"] == "ok" && r["actor_user_id"] == alice_id));
    assert!(rows.iter().any(|r| r["action"] == "project.member.update" && r["actor_user_id"] == "owner"));
    assert!(rows.iter().any(|r| r["action"] == "agent.pause" && r["actor_user_id"] == alice_id));
    assert!(rows.iter().any(|r| r["action"] == "task.retire" && r["actor_user_id"] == alice_id), "{rows:?}");
    let audit_text = audit.to_string();
    assert!(!audit_text.contains("correct horse"));
    assert!(!audit_text.contains("wrong password"));
    assert!(!audit_text.contains(&alice_cookie));
    let cookie_value = alice_cookie.split_once('=').unwrap().1;
    assert!(!audit_text.contains(cookie_value));

    // A non-member gets 404 for project resources and 403 for globals.
    let bob: Value = http
        .post(format!("{base}/api/users"))
        .header("authorization", &bearer)
        .json(&json!({"username": "bob", "display_name": "Bob"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bob_id = bob["user"]["id"].as_str().unwrap().to_owned();
    rig.store
        .create_session_for_user(&bob_id, "bob-cookie", Duration::from_secs(600), "password", "password")
        .await
        .unwrap();
    assert_eq!(
        http.get(format!("{base}/api/agents"))
            .header("cookie", "andaime_session=bob-cookie")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        http.get(format!("{base}/api/workers"))
            .header("cookie", "andaime_session=bob-cookie")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );

    // A global auditor reads global pages and the audit log but cannot mutate.
    let carol: Value = http
        .post(format!("{base}/api/users"))
        .header("authorization", &bearer)
        .json(&json!({"username": "carol", "display_name": "Carol", "global_role": "auditor"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let carol_id = carol["user"]["id"].as_str().unwrap().to_owned();
    rig.store
        .create_session_for_user(&carol_id, "carol-cookie", Duration::from_secs(600), "password", "password")
        .await
        .unwrap();
    let carol_cookie = "andaime_session=carol-cookie";
    assert_eq!(
        http.get(format!("{base}/api/workers")).header("cookie", carol_cookie).send().await.unwrap().status(),
        200
    );
    assert_eq!(
        http.get(format!("{base}/api/audit")).header("cookie", carol_cookie).send().await.unwrap().status(),
        200
    );
    assert_eq!(
        http.post(format!("{base}/api/tokens"))
            .header("cookie", carol_cookie)
            .header("x-andaime-request", "1")
            .json(&json!({"uses": 1}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );

    // Disabling a user revokes their sessions; enabling again does not revive them.
    let disabled =
        http.post(format!("{base}/api/users/{bob_id}/disable")).header("authorization", &bearer).send().await.unwrap();
    assert_eq!(disabled.status(), 200);
    assert_eq!(
        http.get(format!("{base}/api/auth/me"))
            .header("cookie", "andaime_session=bob-cookie")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        http.post(format!("{base}/api/users/{bob_id}/enable"))
            .header("authorization", &bearer)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        http.get(format!("{base}/api/auth/me"))
            .header("cookie", "andaime_session=bob-cookie")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    // Admin session revocation takes effect on the next request.
    assert_eq!(
        http.get(format!("{base}/api/workers")).header("cookie", carol_cookie).send().await.unwrap().status(),
        200
    );
    let revoked = http
        .delete(format!("{base}/api/users/{carol_id}/sessions"))
        .header("authorization", &bearer)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200);
    assert_eq!(
        http.get(format!("{base}/api/workers")).header("cookie", carol_cookie).send().await.unwrap().status(),
        401
    );

    // A project invitation is single-use and grants the role; it can be revoked before use.
    let invite: Value = http
        .post(format!("{base}/api/projects/demo/invitations"))
        .header("authorization", &bearer)
        .json(&json!({"project_role": "developer"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = invite["token"].as_str().unwrap().to_owned();
    let accepted: Value = http
        .post(format!("{base}/api/invitations/accept"))
        .json(&json!({"token": token, "username": "dave", "display_name": "Dave", "password": "correct horse battery staple"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let dave_id = accepted["user"]["id"].as_str().unwrap().to_owned();
    assert_eq!(rig.store.project_role("demo", &dave_id).await.unwrap(), Some(ProjectRole::Developer));
    let again = http
        .post(format!("{base}/api/invitations/accept"))
        .json(&json!({"token": token, "username": "dave2", "display_name": "Dave", "password": "correct horse battery staple"}))
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 400);
    let invite2: Value = http
        .post(format!("{base}/api/projects/demo/invitations"))
        .header("authorization", &bearer)
        .json(&json!({"project_role": "viewer"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let invite2_id = invite2["invitation"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        http.delete(format!("{base}/api/invitations/{invite2_id}"))
            .header("authorization", &bearer)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // Changing a password rotates the current session cookie and revokes the old one.
    rig.store
        .create_user(andaime_store::NewUser {
            id: "u-erin",
            username: "erin",
            display_name: "Erin",
            email: None,
            global_role: andaime_store::GlobalRole::Member,
            metadata: "{}",
        })
        .await
        .unwrap();
    rig.store
        .create_session_for_user("u-erin", "erin-cookie", Duration::from_secs(600), "password", "password")
        .await
        .unwrap();
    let changed = http
        .post(format!("{base}/api/auth/password"))
        .header("cookie", "andaime_session=erin-cookie")
        .header("x-andaime-request", "1")
        .json(&json!({"new_password": "correct horse battery staple"}))
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), 200);
    let rotated = changed.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    assert_ne!(rotated, "andaime_session=erin-cookie");
    assert_eq!(
        http.get(format!("{base}/api/auth/me"))
            .header("cookie", "andaime_session=erin-cookie")
            .send()
            .await
            .unwrap()
            .status(),
        401,
        "the old session is gone"
    );
    assert_eq!(
        http.get(format!("{base}/api/auth/me")).header("cookie", &rotated).send().await.unwrap().status(),
        200,
        "the rotated cookie works"
    );
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desk_answers_attribute_the_actor_guard_spend_and_race_once() {
    use andaime_store::{CardKind, Matter, NewCard, NewUser, ProjectRole};
    let rig = Rig::start(true).await;
    rig.seed().await;
    let s = &rig.store;
    let run_id = rig.ctx.run_id;
    for (id, name) in [("u-alice", "Alice"), ("u-olga", "Olga")] {
        s.create_user(NewUser {
            id,
            username: id,
            display_name: name,
            email: None,
            global_role: andaime_store::GlobalRole::Member,
            metadata: "{}",
        })
        .await
        .unwrap();
    }
    s.set_member("demo", "u-alice", ProjectRole::Operator, "owner").await.unwrap();
    s.set_member("demo", "u-olga", ProjectRole::Owner, "owner").await.unwrap();
    s.create_session_for_user("u-alice", "alice-cookie", Duration::from_secs(600), "password", "password")
        .await
        .unwrap();
    s.create_session_for_user("u-olga", "olga-cookie", Duration::from_secs(600), "password", "password").await.unwrap();
    let (base, http) = (rig.base.clone(), rig.http.clone());
    let add_card = |s: Store, matter: Matter, title: String| async move {
        s.add_card(NewCard {
            run_id,
            kind: CardKind::Decision,
            matter,
            source: "desk".into(),
            title,
            line: String::new(),
            options: json!([{"key": "a", "label": "Yes", "consequence": "ok", "recommended": true, "action": {"kind": "answer"}}]),
            details: String::new(),
            waiting: String::new(),
            covers: Vec::new(),
            asks: Vec::new(),
        })
        .await
        .unwrap()
    };
    let decide = |http: reqwest::Client, base: String, cookie: &'static str, id: i64| async move {
        http.post(format!("{base}/api/decisions/D-{id}"))
            .header("cookie", cookie)
            .header("x-andaime-request", "1")
            .json(&json!({"option": "a"}))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    };

    // A spend card needs spend approval: an operator is refused, the project owner may answer.
    let spend_id = add_card(s.clone(), Matter::Spend, "Raise the cap?".into()).await;
    assert_eq!(decide(http.clone(), base.clone(), "andaime_session=alice-cookie", spend_id).await, 403);
    assert_eq!(s.card(spend_id).await.unwrap().unwrap().state, andaime_store::CardState::Open);
    assert_eq!(decide(http.clone(), base.clone(), "andaime_session=olga-cookie", spend_id).await, 200);
    let attribution = s.card_attribution(spend_id).await.unwrap().unwrap();
    assert_eq!(attribution.answered_by.as_deref(), Some("u-olga"));
    assert_eq!((attribution.answered_by_name.as_str(), attribution.answered_role.as_str()), ("Olga", "owner"));
    assert_eq!(attribution.answered_via, "cookie");

    // An operator answers an ordinary card; the event names the actor and role, and audit records it.
    let scope_id = add_card(s.clone(), Matter::Scope, "Go past M0?".into()).await;
    assert_eq!(decide(http.clone(), base.clone(), "andaime_session=alice-cookie", scope_id).await, 200);
    let attribution = s.card_attribution(scope_id).await.unwrap().unwrap();
    assert_eq!((attribution.answered_by.as_deref(), attribution.answered_role.as_str()), (Some("u-alice"), "operator"));
    let events = s.recent_events(100).await.unwrap();
    assert!(events.iter().any(|e| e.title == "Alice (operator) decided: Go past M0? → Yes"), "{events:?}");
    let audit = s.audit_for_project("demo", 100).await.unwrap();
    assert!(audit.iter().any(|r| r.action == "desk.answer"
        && r.target == format!("D-{scope_id}")
        && r.actor_user_id.as_deref() == Some("u-alice")
        && r.outcome == andaime_store::AuditOutcome::Ok));
    assert!(audit.iter().any(|r| r.action == "desk.answer" && r.target == format!("D-{spend_id}")));

    // Two answers at once: exactly one wins.
    let race_id = add_card(s.clone(), Matter::Scope, "Which way?".into()).await;
    let (a, b) = tokio::join!(
        decide(http.clone(), base.clone(), "andaime_session=olga-cookie", race_id),
        decide(http.clone(), base.clone(), "andaime_session=olga-cookie", race_id)
    );
    let mut statuses = [a, b];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409], "one answer wins the atomic claim");
    assert_eq!(s.card_attribution(race_id).await.unwrap().unwrap().answered_by.as_deref(), Some("u-olga"));

    // A project owner who is not a global admin cannot grant the owner role or invite as one.
    let escalation = http
        .post(format!("{base}/api/projects/demo/members"))
        .header("cookie", "andaime_session=olga-cookie")
        .header("x-andaime-request", "1")
        .json(&json!({"user_id": "u-alice", "role": "owner"}))
        .send()
        .await
        .unwrap();
    assert_eq!(escalation.status(), 403);
    let invite_escalation = http
        .post(format!("{base}/api/projects/demo/invitations"))
        .header("cookie", "andaime_session=olga-cookie")
        .header("x-andaime-request", "1")
        .json(&json!({"project_role": "owner"}))
        .send()
        .await
        .unwrap();
    assert_eq!(invite_escalation.status(), 403);
    rig.stop().await;
}

/// The card that asks how something looks shows its pages as they are on main, and takes the owner's
/// own words with one of its answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_says_how_the_pages_look() {
    use andaime_core::{Picture, ToolOutput};
    use andaime_store::{CardKind, EnrollOutcome, Enrollment, Matter, NewCard, NewExec, NewToken, OwnerLook};
    let rig = Rig::start(true).await;
    rig.seed().await;
    let (s, run_id) = (&rig.store, rig.ctx.run_id);
    rig.ctx.repos.init("demo").await.unwrap();
    let data = json!({"says": "The pages look finished", "kind": "approval", "steps": [{"says": "the prices"}]});
    assert_eq!(rig.post("/api/outcomes/L1", json!({"rank": 1, "data": data})).await.0, 200);
    let ask = async || {
        let asked = OwnerLook { asked: 1, ..OwnerLook::default() };
        assert!(s.set_owner_look("demo", "L1", asked).await.unwrap());
        let option = |key: &str, good: bool| {
            let action = json!({"kind": "look", "id": "L1", "good": good});
            json!({"key": key, "label": key, "consequence": "", "recommended": good, "action": action})
        };
        let card = NewCard {
            run_id,
            kind: CardKind::Decision,
            matter: Matter::Scope,
            source: "rules".into(),
            title: "Have a look: The pages look finished".into(),
            line: String::new(),
            options: json!([option("a", true), option("b", false)]),
            details: String::new(),
            waiting: String::new(),
            covers: Vec::new(),
            asks: Vec::new(),
        };
        format!("/api/decisions/D-{}", s.add_card(card).await.unwrap())
    };
    let look = async || s.outcomes("demo").await.unwrap().remove(0).data.look;
    s.create_token(NewToken { id: "t1", secret: "s", label: "", max_uses: 1, ttl: Duration::from_secs(600) })
        .await
        .unwrap();
    let (token_id, secret, name) = ("t1".into(), "s".into(), "w-01".into());
    let enrollment = Enrollment { token_id, secret, name, capabilities: json!({}) };
    let enrolled = s.enroll_worker(enrollment, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap();
    let EnrollOutcome::Enrolled { worker_id: worker, .. } = enrolled else { panic!("the worker enrolled") };
    for (id, by, cwd, page) in [
        ("g.1", "gate", format!("gate-main/demo/{run_id}.0.a"), "/pricing"),
        ("g.2", "gate", format!("gate-main/demo/{run_id}.1.a"), "/blog"),
        ("b.1", "builder-01", "agents/builder-01/T-1".to_owned(), "/pricing"),
    ] {
        let new = NewExec {
            id: Some(id.into()),
            worker_id: worker.clone(),
            tool: "look".into(),
            input: json!({}),
            cwd: Some(cwd),
            timeout_secs: 1,
            requested_by: by.into(),
        };
        s.create_exec(new).await.unwrap();
        let label = format!("1. {page} at 1440 px, light");
        let picture = Picture { label, file: Some(format!("{id}.jpg")), ..Picture::default() };
        s.finish_exec(id, &ToolOutput { images: vec![picture], ..ToolOutput::ok("seen") }, 1).await.unwrap();
    }

    let path = ask().await;
    let overview = rig.ok("/api/overview").await;
    assert_eq!((&overview["outcomes"]["looks"], &overview["outcomes"]["list"][0]["look"]), (&json!(1), &json!(true)));
    let card = &overview["desk"]["decisions"][0];
    assert_eq!((card["options"][0].get("words"), &card["options"][1]["words"]), (None, &json!(true)));
    let shown = card["shots"].as_array().unwrap();
    assert_eq!((shown.len(), &shown[0]["page"], &shown[0]["agent"]), (1, &json!("/pricing"), &json!("gate")));

    for (body, why) in [
        (json!({"option": "b"}), "say what to change in 1 to 2000 characters, not 0"),
        (json!({"option": "b", "text": "x".repeat(2_001)}), "not 2001"),
        (json!({"option": "a", "text": "But bigger"}), "the answer `a` takes no words"),
    ] {
        let (status, said) = rig.post(&path, body).await;
        assert!(status == 400 && said["error"].as_str().unwrap().contains(why), "{status} {said}");
    }
    assert!(look().await.is_open(), "nothing was answered");
    assert_eq!(rig.post(&path, json!({"option": "b", "text": " Bigger prices.\n"})).await.0, 200);
    assert_eq!(look().await, OwnerLook { change: "Bigger prices.".into(), ..OwnerLook::default() });
    let said = s.recent_events(5).await.unwrap().into_iter().find(|e| e.kind == "desk").unwrap();
    assert_eq!(said.detail, "Bigger prices.");

    assert_eq!(rig.post(&ask().await, json!({"option": "a"})).await.0, 200);
    assert!(look().await.yes.is_some());
    let done = rig.ok("/api/overview").await["outcomes"].clone();
    assert_eq!(
        (&done["works"], &done["looks"], &done["list"][0]["steps"][0]["ok"]),
        (&json!(1), &json!(0), &json!(true))
    );
    let path = ask().await;
    assert_eq!(rig.post("/api/outcomes/L1/state", json!({"state": "retired"})).await.0, 200);
    assert_eq!(rig.post(&path, json!({"option": "a"})).await.0, 409, "it is not asked for any more");
    rig.stop().await;
}

/// The owner says what the finished product must do and how it is proven. What cannot be used is
/// refused with the reason, and the Overview shows the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_sets_outcomes_their_proofs_and_the_recipe() {
    let rig = Rig::start(true).await;
    assert_eq!(rig.ok("/api/outcomes").await, json!({"recipe": null, "proofs": {}, "outcomes": null}));
    assert!(rig.ok("/api/overview").await.get("outcomes").is_none(), "a project without outcomes");

    let refused = async |path: &str, body: Value, why: &str| {
        let (code, answer) = rig.post(path, body).await;
        assert!(code == 400 && answer["error"].as_str().unwrap().contains(why), "{path}: {code} {answer}");
    };
    let words = |says: &str, needs: &[&str]| json!({"says": says, "kind": "journey", "needs": needs, "steps": [{"says": "The page opens"}]});
    refused("/api/outcomes/a%20b", json!({"rank": 1, "data": words("x", &[])}), "an outcome's id").await;
    refused("/api/outcomes/A1", json!({"rank": 1, "data": words("", &[])}), "`says` must be one line").await;
    refused("/api/outcomes/A1", json!({"rank": 1, "data": words("x", &["A9"])}), "it needs `A9`").await;
    refused("/api/outcomes/A1", json!({"rank": 1, "data": words("x", &["A1"])}), "it needs `A1`").await;
    let proof = |run: &str, text: &str| json!({"run": run, "files": {"a.py": text}, "secs": 60});
    let body = json!({"rank": 1, "data": words("x", &[]), "proof": proof("", "")});
    refused("/api/outcomes/A1", body, "the proof cannot be used: `run` is empty").await;
    assert!(rig.store.outcomes("demo").await.unwrap().is_empty(), "nothing of a refused one is kept");

    let says = "A visitor makes an account";
    let body = json!({"rank": 1, "data": words(says, &[]), "proof": proof("python3 a.py", &"x".repeat(250_000))});
    assert_eq!(rig.post("/api/outcomes/A1", body).await, (200, json!({"ok": true, "id": "A1", "proof": 1})));
    let body = json!({"rank": 2, "data": words("A customer orders", &["A1"])});
    assert_eq!(rig.post("/api/outcomes/A2", body).await, (200, json!({"ok": true, "id": "A2", "proof": null})));

    // Another place in the order leaves the proof alone; other words have it written again.
    let kept = || async { rig.store.proof("demo", Some("A3")).await.unwrap().is_some() };
    let body = json!({"rank": 3, "data": words("A customer pays", &[]), "proof": proof("python3 a.py", "")});
    assert_eq!(rig.post("/api/outcomes/A3", body).await.0, 200);
    assert_eq!(
        rig.post("/api/outcomes/A3", json!({"rank": 4, "data": words("A customer pays", &["A1"])})).await.0,
        200
    );
    assert!(kept().await);
    assert!(rig.store.set_outcome_state("demo", "A3", andaime_store::OutcomeState::Stuck, "no way").await.unwrap());
    assert_eq!(rig.post("/api/outcomes/A3", json!({"rank": 4, "data": words("Nobody pays twice", &[])})).await.0, 200);
    let row = rig.store.outcomes("demo").await.unwrap().into_iter().find(|o| o.id == "A3").unwrap();
    assert!(!kept().await && row.state == andaime_store::OutcomeState::Active, "{row:?}");
    assert_eq!(rig.post("/api/outcomes/A3/state", json!({"state": "retired"})).await.0, 200);

    let recipe = |file: &str, secs: u32| {
        json!({
            "files": {"fake.py": file}, "build": "true", "build_secs": secs, "start_secs": 30,
            "start": [{"name": "app", "start": "run", "ready": "true"}]
        })
    };
    refused("/api/recipe", recipe("", 0), "`build_secs` must be 1 to").await;
    refused("/api/recipe", recipe(&"x".repeat(200_000), 60), "with the proof of A1").await;
    assert_eq!(rig.post("/api/recipe", recipe("", 60)).await, (200, json!({"ok": true, "version": 1})));

    refused("/api/outcomes/A2/state", json!({"state": "stuck"}), "nobody says so").await;
    assert_eq!(rig.post("/api/outcomes/A9/state", json!({"state": "waits"})).await.0, 404);
    let waits = json!({"state": "waits", "why": "It needs your bank's key"});
    assert_eq!(rig.post("/api/outcomes/A2/state", waits).await.1["changed"], true);
    assert_eq!(rig.post("/api/run/prove", json!(null)).await, (200, json!({"ok": true})));

    let shown = rig.ok("/api/outcomes").await;
    assert_eq!((&shown["recipe"], &shown["proofs"]), (&json!(1), &json!({"A1": 1, "A2": null, "A3": null})));
    let overview = rig.ok("/api/overview").await["outcomes"].clone();
    assert_eq!(overview, shown["outcomes"]);
    assert_eq!((&overview["works"], &overview["total"], &overview["resting"]), (&json!(0), &json!(2), &json!(false)));
    let (a1, a2) = (&overview["list"][0], &overview["list"][1]);
    assert_eq!((&a1["says"], &a1["state"], &a1["result"]), (&json!(says), &json!("untested"), &Value::Null));
    assert_eq!((&a2["state"], &a2["why"]), (&json!("waits"), &json!("It needs your bank's key")));
    assert_eq!((&a1["asks"], &a2["asks"]), (&json!(false), &json!(true)));

    refused("/api/outcomes/A2/answer", json!({"text": "  "}), "an answer has 1 to 2000 characters, not 0").await;
    refused("/api/outcomes/A2/answer", json!({"text": "x".repeat(2_001)}), "not 2001").await;
    assert_eq!(rig.post("/api/outcomes/A9/answer", json!({"text": "Yes"})).await.0, 404);
    let answer = json!({"text": " Take the test bank.\n"});
    assert_eq!(rig.post("/api/outcomes/A2/answer", answer.clone()).await, (200, json!({"ok": true, "id": "A2"})));
    assert_eq!(rig.post("/api/outcomes/A2/answer", answer).await.0, 409, "it is answered once");
    let a2 = rig.ok("/api/overview").await["outcomes"]["list"][1].clone();
    assert_eq!((&a2["state"], &a2["why"], &a2["asks"]), (&json!("untested"), &json!(""), &json!(false)));
    assert_eq!(rig.store.outcomes("demo").await.unwrap()[1].data.answer, "Take the test bank.");

    // What the owner is to look at waits too, and asks nothing yet.
    let mut look = words("The pages look finished", &[]);
    look["kind"] = json!("approval");
    assert_eq!(rig.post("/api/outcomes/A3", json!({"rank": 3, "data": look})).await.0, 200);
    assert_eq!(rig.post("/api/outcomes/A3/state", json!({"state": "waits"})).await.0, 200);
    let a3 = rig.ok("/api/overview").await["outcomes"]["list"][2].clone();
    assert_eq!((&a3["state"], &a3["asks"]), (&json!("waits"), &json!(false)));
    assert_eq!(rig.post("/api/outcomes/A3/state", json!({"state": "retired"})).await.0, 200);
    assert_eq!(rig.post("/api/outcomes/A2/state", json!({"state": "retired"})).await.0, 200);
    assert_eq!(rig.ok("/api/overview").await["outcomes"]["total"], 1);
}
