//! A whole run, wired as the controller starts it: `andaime-fake` serves both providers (the
//! paid control lane and the bulk lane), and real workers connect over loopback.
//!
//! - `a_run_starts_places_its_agents_and_plans` runs everywhere: the run starts, its agents are
//!   created and placed (never on the excluded `w-01`), the plan master plans against the fake
//!   through a lazy turn and a 429, and `/api/status` and `/api/agents` show it all.
//! - `a_run_merges_its_tasks_and_passes_its_done_test_through_faults` (unix only: the worker's
//!   `repo` tool talks git over mutual TLS, and the `shell` tool needs a unix shell): two
//!   builders write their files and `finish` through a 502, an empty reply and an invented
//!   absolute path, the gate merges both to main, the run's done-test passes, and the run is
//!   done: it ends on main's commit, and no provider is called after.
//!
//! Nothing here sleeps to wait: waits follow the run's and the hub's events, under a generous
//! timeout that only fires when something is broken.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_controller::hub::Hub;
use andaime_controller::run::RunCtx;
use andaime_fake::{FakeHandle, FakeServer, Fault, FaultKind, Reply, Role, Rule, Script, TEST_KEY};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(60);
const KEY_VAR: &str = "RUN_E2E_FAKE_KEY";

/// The run's configuration: two clusters, the control lane and the bulk lane on two fakes.
fn config(dir: &Path, control: &FakeHandle, bulk: &FakeHandle, extra: &str) -> Config {
    let text = format!(
        r#"
        [project]
        name = "linkshort"
        goal = "Write links.txt and codes.txt."
        done_test = "test -f links.txt && test -f codes.txt && echo '2 passed in 0.01s'"
        exclude_workers = ["w-01"]
        review_every_mins = 60

        [[project.checks]]
        name = "files"
        command = "ls"
        timeout_secs = 60

        [[clusters]]
        id = "build"
        role = "builder"
        agents = 2

        {extra}

        [providers.control]
        base_url = "{control}"
        api_key_env = "{KEY_VAR}"
        model = "fake-large"
        lane = "control"
        streams = 4
        context_window = 32000
        max_tokens = 4096
        [providers.control.limits]
        max_rps = 50
        burst = 10

        [providers.bulk]
        base_url = "{bulk}"
        api_key_env = "{KEY_VAR}"
        model = "fake-large"
        streams = 8
        context_window = 32000
        max_tokens = 4096
        [providers.bulk.limits]
        max_rps = 50
        burst = 10

        [roles]
        overseer = {{ provider = "control", model = "fake-large" }}
        master = {{ provider = "control", model = "fake-large" }}
        watchdog = {{ provider = "control", model = "fake-large" }}
        worker = {{ provider = "bulk", model = "fake-large" }}
        "#,
        control = control.base_url(),
        bulk = bulk.base_url(),
    );
    let mut cfg = Config::parse(&text).unwrap();
    cfg.controller.data_dir = dir.join("controller");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.heartbeat_secs = 1;
    cfg.controller.offline_after_secs = 5;
    cfg.validated().unwrap()
}

fn env() -> Env {
    Env::new(HashMap::from([(KEY_VAR.to_owned(), TEST_KEY.to_owned())]))
}

fn on(kind: FaultKind, n: u64) -> Fault {
    Fault { on: vec![n], ..Fault::new(kind) }
}

/// The control lane: the plan master plans `tasks` (its first answer lazy, its retry a 429
/// with `Retry-After`), the audit lens approves, the overseer finds nothing to do.
fn control_script(tasks: &Value) -> Script {
    let mut rate_limit = on(FaultKind::RateLimit, 2);
    rate_limit.retry_after_secs = Some(1.0);
    let mut plan_done = Rule::new("plan-done").reply(Reply::call("finish", json!({"summary": "planned"})));
    plan_done.tools = vec!["add_tasks".into()];
    plan_done.last_message = Some(Role::Tool);
    plan_done.tool_result = Some("Added".into());
    let mut plan = Rule::new("plan")
        .reply(Reply::call("add_tasks", json!({"tasks": tasks})))
        .fault(on(FaultKind::Lazy, 1))
        .fault(rate_limit);
    plan.tools = vec!["add_tasks".into()];
    let mut audit = Rule::new("audit").reply(Reply::call("verdict", json!({"decision": "approve"})));
    audit.tools = vec!["verdict".into()];
    let mut review = Rule::new("review").reply(Reply::call("finish_review", json!({"summary": "all well"})));
    review.tools = vec!["finish_review".into()];
    Script { rules: vec![plan_done, plan, audit, review], ..Script::default() }
}

/// Waits until `ok` holds, checking again after every hub event.
async fn until_hub(hub: &Hub, what: &str, ok: impl Fn(&Hub) -> bool) {
    let mut events = hub.subscribe();
    let wait = async {
        while !ok(hub) {
            match events.recv().await {
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => panic!("the hub closed while waiting for {what}"),
            }
        }
    };
    tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// Waits until `ok` holds, checking again after every run event.
async fn until_run<F, Fut>(ctx: &RunCtx, what: &str, patience: Duration, mut ok: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let mut events = ctx.events.subscribe();
    let wait = async {
        while !ok().await {
            match events.recv().await {
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => panic!("the run closed while waiting for {what}"),
            }
        }
    };
    tokio::time::timeout(patience, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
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
            .build()
            .unwrap();
        Self {
            http,
            base: format!("https://127.0.0.1:{}", ctl.panel_addr.port()),
            auth: format!("Bearer {}", ctl.owner_token),
        }
    }

    async fn get(&self, path: &str) -> Value {
        let r = self.http.get(format!("{}{path}", self.base)).header("authorization", &self.auth).send().await.unwrap();
        assert!(r.status().is_success(), "GET {path}: {}", r.status());
        r.json().await.unwrap()
    }

    async fn token(&self) -> String {
        let r = self
            .http
            .post(format!("{}/api/tokens", self.base))
            .header("authorization", &self.auth)
            .json(&json!({"label": "run", "uses": 1, "ttl_hours": 1}))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "POST /api/tokens: {}", r.status());
        r.json::<Value>().await.unwrap().get("token").and_then(Value::as_str).unwrap().to_owned()
    }
}

/// Enrolls and connects a worker named `name`, and waits until `count` workers are online.
async fn worker(
    ctl: &Controller,
    panel: &Panel,
    dir: &Path,
    name: &str,
    count: usize,
    shutdown: &CancellationToken,
) -> tokio::task::JoinHandle<Result<(), andaime_worker::WorkerError>> {
    let cfg = andaime_worker::WorkerConfig {
        controller: format!("127.0.0.1:{}", ctl.worker_addr.port()),
        token: Some(panel.token().await),
        data_dir: dir.join(name).join("data"),
        workspace: dir.join(name).join("workspace"),
        name: name.to_owned(),
        labels: vec![],
        slots: 4,
        services_port: 0,
    };
    let task = tokio::spawn(andaime_worker::run(cfg, shutdown.clone()));
    until_hub(&ctl.hub, "the worker to come online", |h| h.live_workers().len() == count).await;
    task
}

/// The agents and the worker each is placed on.
async fn placements(ctx: &RunCtx) -> Vec<(String, Option<String>)> {
    ctx.store.agents(ctx.run_id).await.unwrap().into_iter().map(|a| (a.id, a.worker_id)).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_starts_places_its_agents_and_plans() {
    let dir = tempfile::tempdir().unwrap();
    // A build task that waits for research no agent takes: nothing is dispatched.
    let tasks = json!([
        {"key": "survey", "title": "Survey", "description": "Look around.", "kind": "research",
         "cluster": "research", "done_test": "", "files": []},
        {"key": "build", "title": "Build", "description": "Build it.", "kind": "build", "cluster": "build",
         "deps": ["survey"], "done_test": "python3 -m unittest discover", "files": ["src/**"]},
    ]);
    let (_, control) = FakeServer::start(control_script(&tasks)).await.unwrap();
    let (_, bulk) = FakeServer::start(Script::default()).await.unwrap();
    let extra = "[[clusters]]\nid = \"research\"\nrole = \"researcher\"\nagents = 0";
    let shutdown = CancellationToken::new();
    let ctl =
        andaime_controller::start(config(dir.path(), &control, &bulk, extra), env(), shutdown.clone()).await.unwrap();
    let ctx = ctl.run.clone().expect("the configuration asks for a run");
    let panel = Panel::new(&ctl);

    // The plan master plans at once, through a lazy turn and a 429.
    let store = ctx.store.clone();
    until_run(&ctx, "the plan", PATIENCE, || {
        let store = store.clone();
        async move { store.tasks(ctx.run_id).await.unwrap().len() == 2 }
    })
    .await;
    let stats = control.stats();
    assert_eq!(stats.faults.get(&FaultKind::Lazy), Some(&1), "{stats:?}");
    assert_eq!(stats.faults.get(&FaultKind::RateLimit), Some(&1), "{stats:?}");
    assert_eq!(stats.rules.get("plan"), Some(&3), "lazy, 429, then the plan: {stats:?}");

    // Agents exist before any worker; they are placed on w-02, never on the excluded w-01.
    let before = placements(&ctx).await;
    assert!(before.iter().any(|(id, _)| id == "builder-01") && before.iter().any(|(id, _)| id == "builder-02"));
    assert!(before.iter().all(|(_, w)| w.is_none()), "{before:?}");
    let first = worker(&ctl, &panel, dir.path(), "next-to-controller", 1, &shutdown).await;
    let second = worker(&ctl, &panel, dir.path(), "builder-box", 2, &shutdown).await;
    until_run(&ctx, "the builders to be placed", PATIENCE, || {
        let ctx = ctx.clone();
        async move {
            let p = placements(&ctx).await;
            p.iter().filter(|(id, _)| id.starts_with("builder-")).all(|(_, w)| w.as_deref() == Some("w-02"))
        }
    })
    .await;
    let placed = placements(&ctx).await;
    assert!(placed.iter().all(|(_, w)| w.as_deref() != Some("w-01")), "{placed:?}");
    let center: Vec<_> =
        placed.iter().filter(|(id, _)| ["overseer", "master-plan", "desk"].contains(&id.as_str())).collect();
    assert!(center.len() == 3 && center.iter().all(|(_, w)| w.is_none()), "the center runs on no worker: {placed:?}");

    // The panel shows the run: its tasks, its agents, the scheduler's pools.
    let status = panel.get("/api/status").await;
    assert_eq!(status["configured"], true, "{status}");
    assert_eq!(status["project"], "linkshort");
    assert_eq!(status["tasks"], json!({"ready": 1, "waiting": 1}), "{status}");
    assert_eq!(status["agents"]["idle"], 5, "two builders, the plan master, the overseer and the desk: {status}");
    let agents = panel.get("/api/agents").await;
    assert_eq!(agents["streams"]["total"], 12, "the two accounts' pools: {agents}");
    let ids: Vec<&str> = agents["agents"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap()).collect();
    assert!(["builder-01", "master-plan", "overseer"].iter().all(|id| ids.contains(id)), "{ids:?}");

    // Nothing ran on a worker: nothing was dispatched.
    let execs = ctx.store.recent_execs(100).await.unwrap();
    assert!(execs.is_empty(), "{execs:?}");

    shutdown.cancel();
    for w in [first, second] {
        tokio::time::timeout(PATIENCE, w).await.expect("a worker stops").unwrap().unwrap();
    }
    tokio::time::timeout(PATIENCE, ctl.join()).await.expect("the controller stops");
    control.shutdown().await;
    bulk.shutdown().await;
}

/// A builder's rules: write `file` (through `faults`), then `finish`.
#[cfg(unix)]
fn builder_rules(title: &str, file: &str, faults: Vec<Fault>) -> [Rule; 2] {
    let status = json!({"summary": format!("{file} is written"), "done": "the file", "confidence": "high",
                        "tests": "1 passed, 0 failed"});
    let mut finish = Rule::new(format!("{file}-finish")).reply(Reply::call("finish", status));
    finish.first_user = Some(title.into());
    finish.tool_result = Some(format!("Created {file}"));
    let mut write = Rule::new(format!("{file}-write"))
        .reply(Reply::call("write", json!({"path": file, "content": format!("{file}\n")})));
    write.first_user = Some(title.into());
    write.faults = faults;
    [finish, write]
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_merges_its_tasks_and_passes_its_done_test_through_faults() {
    use andaime_store::{ExecRow, TaskState};
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let tasks = json!([
        {"key": "links", "title": "Link store", "description": "Write links.txt.", "kind": "build",
         "cluster": "build", "done_test": "grep -q links links.txt", "files": ["links.txt"]},
        {"key": "codes", "title": "Short codes", "description": "Write codes.txt.", "kind": "build",
         "cluster": "build", "done_test": "grep -q codes codes.txt", "files": ["codes.txt"]},
    ]);
    let (_, control) = FakeServer::start(control_script(&tasks)).await.unwrap();
    let mut rules = Vec::new();
    rules.extend(builder_rules(
        "Link store",
        "links.txt",
        vec![
            Fault { status: Some(502), ..on(FaultKind::HttpError, 1) },
            // The retry invents an absolute path: refused before it reaches the worker.
            on(FaultKind::AbsolutePath, 2),
        ],
    ));
    rules.extend(builder_rules("Short codes", "codes.txt", vec![on(FaultKind::Empty, 1)]));
    let (_, bulk) = FakeServer::start(Script { rules, ..Script::default() }).await.unwrap();

    // The project's repository: one commit on main.
    let seed = dir.path().join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    std::fs::write(seed.join("README.md"), "linkshort\n").unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git").arg("-C").arg(&seed).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "--quiet", "--initial-branch", "main"]);
    git(&["add", "README.md"]);
    git(&["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "--quiet", "-m", "first"]);

    let shutdown = CancellationToken::new();
    let ctl =
        andaime_controller::start(config(dir.path(), &control, &bulk, ""), env(), shutdown.clone()).await.unwrap();
    ctl.repos.import("linkshort", &seed).await.unwrap();
    let ctx = ctl.run.clone().expect("the configuration asks for a run");
    let panel = Panel::new(&ctl);
    let first = worker(&ctl, &panel, dir.path(), "next-to-controller", 1, &shutdown).await;
    let second = worker(&ctl, &panel, dir.path(), "builder-box", 2, &shutdown).await;

    // The plan, two builders, the gate: both tasks reach main.
    let store = ctx.store.clone();
    until_run(&ctx, "both tasks to merge", Duration::from_secs(150), || {
        let store = store.clone();
        async move {
            let tasks = store.tasks(ctx.run_id).await.unwrap();
            tasks.len() == 2 && tasks.iter().all(|t| t.state == TaskState::Merged)
        }
    })
    .await;

    // Main holds both files, and the run's done-test passed on it.
    let repo = ctl.repos.path("linkshort").unwrap();
    for file in ["links.txt", "codes.txt"] {
        let out = Command::new("git").arg("--git-dir").arg(&repo).args(["show", &format!("main:{file}")]).output();
        let out = out.unwrap();
        assert!(out.status.success(), "{file} is not on main");
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{file}\n"));
    }
    let samples = ctx.store.test_samples(ctx.run_id).await.unwrap();
    let last = samples.last().expect("the gate ran the done-test");
    assert_eq!((last.passing, last.defined), (2, 2), "{samples:?}");

    // The run is done on main's commit, without another run of the done-test.
    until_run(&ctx, "the run to be done", PATIENCE, || {
        let store = store.clone();
        async move { store.run_by_id(ctx.run_id).await.unwrap().unwrap().is_done() }
    })
    .await;
    let run = ctx.store.run_by_id(ctx.run_id).await.unwrap().unwrap();
    let main = ctl.repos.rev("linkshort", "main").await.unwrap();
    assert_eq!(run.done_commit, main);
    assert_eq!(run.done_summary.as_deref(), Some("2 tests passed"));
    let ends = ctx.store.recent_events(200).await.unwrap();
    assert_eq!(ends.iter().filter(|e| e.title == "Run done").count(), 1);
    tokio::time::timeout(PATIENCE, ctx.shutdown.cancelled()).await.expect("the run's own stop fires");
    let calls = (control.stats().requests, bulk.stats().requests);
    let status = panel.get("/api/status").await;
    assert_eq!(status["run"]["done_summary"], "2 tests passed", "{status}");

    // Every fault fired, and the turns recovered.
    let (c, b) = (control.stats(), bulk.stats());
    for (stats, kind) in [
        (&c, FaultKind::Lazy),
        (&c, FaultKind::RateLimit),
        (&b, FaultKind::HttpError),
        (&b, FaultKind::Empty),
        (&b, FaultKind::AbsolutePath),
    ] {
        assert_eq!(stats.faults.get(&kind), Some(&1), "{kind:?}: {stats:?}");
    }

    // Nothing ran twice or on w-01, and the invented path never reached a worker.
    let execs: Vec<ExecRow> = ctx.store.recent_execs(1000).await.unwrap();
    assert!(execs.iter().all(|e| e.worker_id == "w-02"), "{execs:?}");
    let writes: Vec<&str> =
        execs.iter().filter(|e| e.tool == "write").map(|e| e.input["path"].as_str().unwrap()).collect();
    assert_eq!(writes.len(), 2, "one write per task: {writes:?}");
    assert!(writes.contains(&"links.txt") && writes.contains(&"codes.txt"), "{writes:?}");
    let commits = execs.iter().filter(|e| e.tool == "repo" && e.input["action"] == "commit").count();
    assert_eq!(commits, 2, "one commit per task");
    let mut ids: Vec<&str> = execs.iter().map(|e| e.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), execs.len());
    assert!(ids.iter().all(|id| !id.starts_with("settle.")), "the last merge's verdict was main's: {ids:?}");
    assert_eq!((control.stats().requests, bulk.stats().requests), calls, "no provider call after the run is done");

    shutdown.cancel();
    for w in [first, second] {
        tokio::time::timeout(PATIENCE, w).await.expect("a worker stops").unwrap().unwrap();
    }
    tokio::time::timeout(PATIENCE, ctl.join()).await.expect("the controller stops");
    control.shutdown().await;
    bulk.shutdown().await;
}
