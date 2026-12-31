//! The owner's tasks from the panel's API meet the plan master's checks: a valid file lease, a
//! done-test for build work, bounded text, a priority below the control agents', and
//! dependencies in this run only. The task list comes in pages.
//!
//! Nothing here sleeps to wait.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_agent::{LadderConfig, PathRules, Playbook, Role, Routes};
use andaime_controller::config::Config;
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::overview::OverviewSource;
use andaime_controller::panel::{self, PanelState};
use andaime_controller::run::{Cluster, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_controller::serve::{self, ServeLimits};
use andaime_core::{Usage, UsageRole};
use andaime_store::{NewTask, Store, TaskData, TaskState};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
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
        done_test: None,
        checks: vec![],
        clusters: vec![Cluster {
            id: "store".into(),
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
    http: reqwest::Client,
    base: String,
    token: String,
    store: Store,
    shutdown: CancellationToken,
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
                ctx,
                Arc::new(andaime_controller::run::gate::GateControl::new()),
                None,
                None,
                shutdown.clone(),
                None,
            ),
        );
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
        tokio::spawn(serve::serve(listener, None, panel::router(state), ServeLimits::default(), shutdown.clone()));
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Self { http, base: format!("http://127.0.0.1:{port}"), token, store, shutdown, _dir: dir }
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        let r = self.http.get(format!("{}{path}", self.base)).bearer_auth(&self.token).send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r =
            self.http.post(format!("{}{path}", self.base)).bearer_auth(&self.token).json(&body).send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// A build task as the owner sends it, valid unless the test changes it.
fn valid(title: &str) -> Value {
    json!({"title": title, "cluster": "store", "done_test": "pytest", "files": ["src/a.py"]})
}

/// Review D: the API skipped the plan master's glob check. Every session started on such a
/// task failed in `PathRules::new`, so each agent that took it was paused and escalated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_whose_lease_is_not_a_glob_is_refused() {
    let rig = Rig::start().await;
    let (code, body) = rig
        .post("/api/tasks", json!({"title": "Search", "cluster": "store", "done_test": "pytest", "files": ["src/["]}))
        .await;
    let stored = rig.store.task("T-001").await.unwrap().map(|t| t.data.files);
    let parses = stored.as_ref().map(|f| PathRules::new(None, f).is_ok());
    assert_eq!(code, 400, "accepted ({body}); the stored lease {stored:?} parses: {parses:?}");
    assert!(body["error"].as_str().unwrap().contains("not a valid glob"), "{body}");
}

/// Review D: the task's text had no limit but the 2 MB body limit, and the title goes whole
/// into every overseer digest and plan packet. A title is one line, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_title_is_one_short_line() {
    let rig = Rig::start().await;
    let (code, _) = rig.post("/api/tasks", valid(&"x".repeat(200_000))).await;
    let stored = rig.store.task("T-001").await.unwrap().map(|t| t.title.len());
    assert_eq!(code, 400, "a 200 000-character title was accepted and stored ({stored:?} bytes)");
    let (code, body) = rig.post("/api/tasks", valid("Search\n## Escalations since the last review")).await;
    assert_eq!(code, 400, "a title of two lines was accepted: {body}");
    let mut long_description = valid("Search");
    long_description["description"] = json!("d".repeat(100_000));
    assert_eq!(rig.post("/api/tasks", long_description).await.0, 400);
    assert_eq!(rig.post("/api/tasks", valid("Search")).await, (200, json!({"id": "T-001"})));
}

/// Review D: a build task from the API could have no file lease and no done-test. An empty
/// lease is "every file" to the dispatcher, so the task waited for every running build task and,
/// once running, blocked every other one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_task_needs_a_lease_and_a_done_test() {
    let rig = Rig::start().await;
    let (code, body) = rig.post("/api/tasks", json!({"title": "Anything", "cluster": "store"})).await;
    assert_eq!(code, 400, "a build task without files or done_test was accepted: {body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("done_test") && error.contains("files"), "every problem is named: {error}");
}

/// Review D: the API took `control` as a task priority, the overseer's and the masters' rank,
/// so the task's turns competed with theirs in the scheduler.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_priority_is_kept_for_the_control_agents() {
    let rig = Rig::start().await;
    assert_eq!(rig.post("/api/tasks", valid("A")).await.0, 200);
    let (code, _) = rig.post("/api/tasks/T-001/priority", json!({"priority": "control"})).await;
    let stored = rig.store.task("T-001").await.unwrap().unwrap().priority;
    assert_eq!(code, 400, "priority set to {stored}");
    assert_eq!(stored, "normal");
    assert_eq!(rig.post("/api/tasks/T-001/priority", json!({"priority": "improve"})).await.0, 200);
}

/// Review D: dependencies were looked up in every run, so a task could wait on another run's
/// task, which this run never merges.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dependency_must_be_a_task_of_this_run() {
    let rig = Rig::start().await;
    let other = rig.store.current_run("other-project").await.unwrap().id;
    let foreign = NewTask {
        key: "f".into(),
        cluster: "x".into(),
        title: "Another run's task".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: vec![],
        data: TaskData::default(),
    };
    let ids = rig.store.add_tasks(other, vec![foreign]).await.unwrap().unwrap();
    let mut mine = valid("Mine");
    mine["deps"] = json!(ids);
    let (code, body) = rig.post("/api/tasks", mine).await;
    assert_eq!(code, 400, "a dependency on {ids:?} of another run was accepted: {body}");
}

/// Review D: `GET /api/tasks` sent every task of the run at once. It sends a page, the first
/// by default, and the counts are the whole run's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_task_list_comes_in_pages() {
    let rig = Rig::start().await;
    let run = rig.store.current_run("demo").await.unwrap().id;
    let task = |key: &str, deps: &[&str]| NewTask {
        key: key.into(),
        cluster: "store".into(),
        title: key.into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        data: TaskData::default(),
    };
    let batch = vec![task("a", &[]), task("b", &["a"]), task("c", &["a"]), task("d", &["b", "c"]), task("e", &[])];
    rig.store.add_tasks(run, batch).await.unwrap().unwrap();
    let ids = |v: &Value| {
        v["tasks"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
    };

    let (code, first) = rig.get("/api/tasks").await;
    assert_eq!(code, 200);
    assert_eq!(ids(&first), ["T-001", "T-002", "T-003", "T-004", "T-005"], "the first page holds them all");
    assert_eq!(first["tasks"][0]["unblocks"], 3, "T-002, T-003 and T-004, the last counted once");
    let (code, page) = rig.get("/api/tasks?offset=1&limit=2").await;
    assert_eq!(code, 200);
    assert_eq!(ids(&page), ["T-002", "T-003"]);
    assert_eq!(page["counts"]["total"], 5);
    assert_eq!(page["tasks"][0]["unblocks"], 1);
    let (_, past) = rig.get("/api/tasks?offset=9").await;
    assert!(ids(&past).is_empty());
}

/// The page took the run's first tasks in plan order: late in a run that was hundreds of merged
/// ones, and the work in hand was not there. It holds the open tasks, then the last merged ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_task_list_holds_the_open_tasks_first_and_then_the_last_merged() {
    let rig = Rig::start().await;
    let run = rig.store.current_run("demo").await.unwrap().id;
    let task = |key: String, deps: Vec<String>| NewTask {
        key: key.clone(),
        cluster: "store".into(),
        title: key,
        kind: "build".into(),
        priority: "normal".into(),
        deps,
        data: TaskData::default(),
    };
    // 505 tasks, each waiting for the one before; the first 502 merge, one after the other.
    let key = |n: usize| format!("k{n}");
    let batch = (1..=505).map(|n| task(key(n), if n == 1 { vec![] } else { vec![key(n - 1)] })).collect();
    let ids = rig.store.add_tasks(run, batch).await.unwrap().unwrap();
    for id in &ids[..502] {
        rig.store.set_task_state(id, TaskState::Merged, None).await.unwrap();
    }
    let listed = |v: &Value| {
        v["tasks"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
    };

    let (code, page) = rig.get("/api/tasks").await;
    assert_eq!(code, 200);
    // The three open ones and the 497 merged last, in plan order, which the graph draws in.
    assert_eq!(listed(&page), ids[5..]);
    assert_eq!((&page["counts"]["total"], &page["counts"]["merged"]), (&json!(505), &json!(502)));
    // A dependency on a task that is not on the page is still named: the graph leaves its edge out.
    assert_eq!(page["tasks"][0]["deps"], json!(["T-005"]));
    assert_eq!(page["tasks"][497]["unblocks"], 2);

    // The pages follow each other over both kinds, each task once.
    let mut seen = Vec::new();
    for offset in (0..505).step_by(100) {
        seen.extend(listed(&rig.get(&format!("/api/tasks?offset={offset}&limit=100")).await.1));
    }
    assert_eq!(seen.len(), 505);
    assert_eq!(listed(&rig.get("/api/tasks?offset=1&limit=3").await.1), ["T-502", "T-504", "T-505"]);
    seen.sort();
    assert_eq!(seen, ids);

    // One that is not on the page is still there to read.
    let (code, old) = rig.get("/api/tasks/T-001").await;
    assert_eq!((code, &old["state"]), (200, &json!("merged")));
}

/// A task the gate sent back is held back like a paused one: the header's counts add up to the
/// total and the "paused or sent back" part covers both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sent_back_tasks_are_counted_as_held() {
    let rig = Rig::start().await;
    let run = rig.store.current_run("demo").await.unwrap().id;
    let task = |key: &str| NewTask {
        key: key.into(),
        cluster: "store".into(),
        title: key.into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    };
    let ids = rig
        .store
        .add_tasks(run, vec![task("running"), task("paused"), task("sent"), task("done")])
        .await
        .unwrap()
        .unwrap();
    rig.store.set_task_state(&ids[0], TaskState::Running, None).await.unwrap();
    rig.store.set_task_state(&ids[1], TaskState::Paused, None).await.unwrap();
    rig.store.set_task_state(&ids[2], TaskState::SentBack, None).await.unwrap();
    rig.store.set_task_state(&ids[3], TaskState::Merged, None).await.unwrap();
    let (code, page) = rig.get("/api/tasks").await;
    assert_eq!(code, 200);
    assert_eq!(
        page["counts"],
        json!({"total": 4, "merged": 1, "running": 1, "ready": 0, "gate": 0, "waiting": 0, "held": 2})
    );
    let sum = ["merged", "running", "ready", "gate", "waiting", "held"]
        .iter()
        .map(|k| page["counts"][k].as_u64().unwrap())
        .sum::<u64>();
    assert_eq!(sum, 4, "the parts add up to the total");
}
