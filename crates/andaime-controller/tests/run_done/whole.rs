//! A whole controller whose run ends, and that starts again.

use crate::bare::seed;
use crate::world::PATIENCE;
use andaime_controller::config::{Config, Env};
use andaime_controller::git::{MAIN, Repos};
use andaime_controller::run::{RunCtx, RunEvent};
use andaime_fake::{FakeHandle, FakeServer, Reply, Rule, Script, TEST_KEY};
use andaime_store::{NewTask, Store, TaskData, TaskState};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const KEY_VAR: &str = "RUN_DONE_FAKE_KEY";

/// Project `linkshort` without a done-test, on two fakes, with no worker.
fn config(dir: &Path, control: &FakeHandle, bulk: &FakeHandle) -> Config {
    let text = format!(
        r#"
        [project]
        name = "linkshort"
        goal = "Write links.txt and codes.txt."
        review_every_mins = 60

        [[clusters]]
        id = "build"
        role = "builder"
        agents = 1

        [providers.control]
        base_url = "{control}"
        api_key_env = "{KEY_VAR}"
        model = "fake-large"
        lane = "control"
        streams = 4
        context_window = 32000
        max_tokens = 4096

        [providers.bulk]
        base_url = "{bulk}"
        api_key_env = "{KEY_VAR}"
        model = "fake-large"
        streams = 8
        context_window = 32000
        max_tokens = 4096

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

/// The overseer ends the run at its first review.
fn control_script() -> Script {
    let mut finish = Rule::new("finish-run")
        .reply(Reply::call("finish_run", json!({"summary": "Links and codes are written; every task merged."})));
    finish.tools = vec!["finish_run".into()];
    Script { rules: vec![finish], ..Script::default() }
}

struct Panel {
    http: reqwest::Client,
    base: String,
    auth: String,
}

impl Panel {
    fn new(ctl: &andaime_controller::Controller) -> Self {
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

    async fn post(&self, path: &str, body: &Value) -> (u16, Value) {
        let r = self
            .http
            .post(format!("{}{path}", self.base))
            .header("authorization", &self.auth)
            .json(body)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
}

/// Waits until `ok` holds, checking again after every run event.
async fn until_run<F, Fut>(ctx: &RunCtx, what: &str, mut ok: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let mut events = ctx.events.subscribe();
    let wait = async {
        while !ok().await {
            match events.recv().await {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("the run closed while waiting for {what}"),
            }
        }
    };
    tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// Gives anything that would still run a moment to call a provider.
async fn quiet() {
    tokio::time::sleep(Duration::from_millis(1500)).await;
}

/// The project as the first real run left it: every task merged, main imported, nothing done.
async fn first_run_left(data_dir: &Path, dir: &Path) {
    std::fs::create_dir_all(data_dir).unwrap();
    let repos = Repos::new(data_dir).unwrap();
    repos.init("linkshort").await.unwrap();
    repos.import("linkshort", &seed(dir)).await.unwrap();
    let store = Store::open(&data_dir.join("andaime.db")).await.unwrap();
    let run = store.current_run("linkshort").await.unwrap().id;
    let task = |key: &str| NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("Write {key}.txt"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    };
    store.add_tasks(run, vec![task("links"), task("codes")]).await.unwrap().unwrap();
    for id in ["T-001", "T-002"] {
        store.set_task_state(id, TaskState::Merged, None).await.unwrap();
    }
    store.close().await;
}

/// Rule 4 and rule 7 with the real controller and the fake provider: the overseer's
/// `finish_run` ends the run, then no provider is called, the panel's actions that would start
/// work answer 409 while pause still works, and a restart starts nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_ends_done_then_calls_no_provider_even_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (_, control) = FakeServer::start(control_script()).await.unwrap();
    let (_, bulk) = FakeServer::start(Script::default()).await.unwrap();
    let cfg = config(dir.path(), &control, &bulk);
    first_run_left(&cfg.controller.data_dir, dir.path()).await;

    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(cfg.clone(), env(), shutdown.clone()).await.unwrap();
    let ctx = ctl.run.clone().expect("the configuration asks for a run");
    let store = ctx.store.clone();
    until_run(&ctx, "the run to be done", || {
        let store = store.clone();
        async move { store.run_by_id(ctx.run_id).await.unwrap().unwrap().is_done() }
    })
    .await;
    let run = store.run_by_id(ctx.run_id).await.unwrap().unwrap();
    let main = ctl.repos.rev("linkshort", MAIN).await.unwrap();
    assert_eq!(run.done_commit, main);
    assert_eq!(run.done_summary.as_deref(), Some("Links and codes are written; every task merged."));
    assert_eq!(control.stats().rules.get("finish-run"), Some(&1), "{:?}", control.stats());
    tokio::time::timeout(PATIENCE, ctx.shutdown.cancelled()).await.expect("the run's own stop fires");

    // Nothing calls a provider any more, whatever happens.
    let calls = control.stats().requests;
    ctx.emit(RunEvent::Escalation { agent: "builder-01".into(), reason: "look again".into() });
    ctx.emit(RunEvent::Plan);
    let panel = Panel::new(&ctl);
    let task = json!({"title": "One more", "cluster": "build", "done_test": "true", "files": ["more.txt"]});
    let (status, body) = panel.post("/api/tasks", &task).await;
    assert_eq!((status, body["error"].as_str()), (409, Some("the run is done")), "{body}");
    for path in ["/api/agents/builder-01/resume", "/api/agents/builder-01/restart"] {
        let (status, body) = panel.post(path, &json!({})).await;
        assert_eq!(status, 409, "{path}: {body}");
    }
    let (status, body) = panel.post("/api/agents/overseer/message", &json!({"text": "go on"})).await;
    assert_eq!(status, 409, "{body}");
    let (status, body) = panel.post("/api/tasks/T-001/split", &json!({"instructions": "in two"})).await;
    assert_eq!(status, 409, "{body}");
    let (status, body) = panel.post("/api/agents/builder-01/pause", &json!({})).await;
    assert_eq!(status, 200, "pausing still works: {body}");
    let (status, body) = panel.post("/api/agents/builder-01/stop", &json!({})).await;
    assert_eq!(status, 200, "stopping still works: {body}");
    let api = panel.get("/api/status").await;
    assert_eq!(api["run"]["done_at"], json!(run.done_at), "{api}");
    assert_eq!(api["run"]["done_commit"], json!(main), "{api}");
    assert_eq!(api["tasks"], json!({"merged": 2}), "{api}");
    let overview = panel.get("/api/overview").await;
    assert_eq!(overview["project"]["done_summary"], json!(run.done_summary), "{}", overview["project"]);
    let done_at = run.done_at.unwrap();
    let elapsed = done_at - run.started_at;
    assert_eq!(overview["elapsed_ms"], json!(elapsed), "a done run's clock stops when it was done");
    let expected_hours = (elapsed as f64 / 3_600_000.0).max(1.0);
    let got_hours = overview["chart"]["hours"].as_f64().unwrap();
    assert!((got_hours - expected_hours).abs() < 1e-9, "chart horizon {got_hours} vs {expected_hours}");
    quiet().await;
    let later = panel.get("/api/overview").await;
    assert_eq!(later["elapsed_ms"], json!(elapsed), "time passing after the end does not move the clock");
    assert_eq!(later["chart"]["hours"].as_f64().unwrap(), got_hours);
    assert_eq!(control.stats().requests, calls, "no provider call after the run is done");
    assert_eq!(bulk.stats().requests, 0);
    let ends = store.recent_events(100).await.unwrap().into_iter().filter(|e| e.title == "Run done").count();
    assert_eq!(ends, 1);

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.expect("the controller stops");

    // A restart keeps the done run as the current one and starts nothing.
    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(cfg, env(), shutdown.clone()).await.unwrap();
    let again = ctl.run.clone().expect("the configuration asks for a run");
    assert_eq!(again.run_id, ctx.run_id, "no new run");
    assert!(again.shutdown.is_cancelled(), "nothing of the done run runs");
    quiet().await;
    assert_eq!(control.stats().requests, calls);
    assert_eq!(bulk.stats().requests, 0);
    let agents = again.store.agents(again.run_id).await.unwrap();
    let builder = agents.iter().find(|a| a.id == "builder-01").unwrap();
    assert_eq!(builder.state, andaime_store::AgentState::Stopped, "nothing resumed the owner's stop");
    let panel = Panel::new(&ctl);
    let api = panel.get("/api/status").await;
    assert_eq!(api["run"]["done_summary"], json!(run.done_summary), "{api}");
    let (status, _) = panel.post("/api/tasks", &task).await;
    assert_eq!(status, 409);

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.expect("the controller stops");
    control.shutdown().await;
    bulk.shutdown().await;
}
