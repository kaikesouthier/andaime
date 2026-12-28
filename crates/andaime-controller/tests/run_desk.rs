//! The owner's desk with the real controller and the fake provider: the overseer asks the owner
//! with `ask_owner`, the desk turns the question into a decision card, the owner answers it with
//! `POST /api/decisions/{id}` and the answer reaches the overseer's next review. The endpoint's
//! sign-in, unknown ids and a second answer are refused.
//!
//! No worker at all: it runs on every platform.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::config::{Config, Env};
use andaime_controller::git::Repos;
use andaime_controller::run::RunCtx;
use andaime_fake::{Cursor, FakeHandle, FakeServer, Reply, Rule, Script, TEST_KEY};
use andaime_store::{CardState, NewTask, Store, TaskData, TaskState};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(60);
const KEY_VAR: &str = "RUN_DESK_FAKE_KEY";

fn git(dir: &Path, home: &Path, args: &[&str]) {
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
}

/// A checkout with one commit, to import as the project's main.
fn seed(dir: &Path) -> PathBuf {
    let (home, src) = (dir.join("home"), dir.join("src"));
    for d in [&home, &src] {
        std::fs::create_dir_all(d).unwrap();
    }
    git(&src, &home, &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('a')\n").unwrap();
    git(&src, &home, &["add", "."]);
    git(&src, &home, &["commit", "--quiet", "-m", "first"]);
    src
}

/// Project `linkshort` without a done-test, on two fakes, with no worker. The desk has no role
/// of its own: it takes the overseer's model.
fn config(dir: &Path, control: &FakeHandle, bulk: &FakeHandle) -> Config {
    let text = format!(
        r#"
        [project]
        name = "linkshort"
        goal = "Write links.txt and codes.txt."
        review_every_mins = 60

        [desk]
        every_secs = 1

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

/// The overseer asks the owner whether to go past M0, then finishes; once the owner's answer
/// is in its packet, it only finishes. The desk turns the question into its own card.
fn control_script() -> Script {
    let finish = || Reply::call("finish_review", json!({"summary": "All tasks merged; waiting on the owner."}));
    let mut answered = Rule::new("answered").reply(finish());
    answered.tools = vec!["finish_review".into()];
    answered.first_user = Some("Answer to D-1".into());

    let mut ask = Rule::new("ask")
        .reply(Reply::call(
            "ask_owner",
            json!({
                "matter": "scope",
                "question": "M0 is done. Go on into M1, past the stated milestone?",
                "options": [
                    {"label": "Go on into M1", "consequence": "Planning starts on M1's tasks.", "recommended": true},
                    {"label": "Stop at M0", "consequence": "The run ends with M0.", "recommended": false}
                ],
                "waiting": "Planning the next milestone waits."
            }),
        ))
        .reply(finish());
    ask.tools = vec!["ask_owner".into(), "finish_review".into()];
    ask.cursor = Cursor::Turn;

    let mut desk = Rule::new("desk")
        .reply(Reply::call(
            "decision_card",
            json!({
                "matter": "scope",
                "question": "Go on into M1?",
                "options": [
                    {"label": "Go on", "consequence": "M1 planning starts.", "recommended": true,
                     "action": "message_overseer", "message": "Go on into M1."},
                    {"label": "Stop at M0", "consequence": "The run ends with M0.", "recommended": false,
                     "action": "message_overseer", "message": "Stop at M0 and finish the run."}
                ],
                "waiting": "Planning M1 waits; nothing else does.",
                "asks": ["D-{{card}}"]
            }),
        ))
        .reply(Reply::call("finish_desk", json!({})));
    desk.tools = vec!["decision_card".into()];
    desk.first_user_regex = Some(r"- D-(?P<card>\d+) \(scope\)".into());
    desk.cursor = Cursor::Turn;
    Script { rules: vec![answered, ask, desk], ..Script::default() }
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

/// Waits until `ok` holds, checking again after every run event and at least every 200 ms.
async fn until<F, Fut>(ctx: &RunCtx, what: &str, mut ok: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let mut events = ctx.events.subscribe();
    let wait = async {
        while !ok().await {
            tokio::select! {
                e = events.recv() => {
                    if let Err(broadcast::error::RecvError::Closed) = e {
                        panic!("the run closed while waiting for {what}");
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    };
    tokio::time::timeout(PATIENCE, wait).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// The project as a first run left it: every task merged, main imported, no done-test.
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owner_answers_the_overseers_question_on_the_desk() {
    let dir = tempfile::tempdir().unwrap();
    let (_, control) = FakeServer::start(control_script()).await.unwrap();
    let (_, bulk) = FakeServer::start(Script::default()).await.unwrap();
    let cfg = config(dir.path(), &control, &bulk);
    first_run_left(&cfg.controller.data_dir, dir.path()).await;

    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(cfg, env(), shutdown.clone()).await.unwrap();
    let ctx = ctl.run.clone().expect("the configuration asks for a run");
    let store = ctx.store.clone();

    // The overseer asks; the desk puts its own card up and folds the question under it.
    until(&ctx, "the desk's card", || {
        let store = store.clone();
        async move { store.open_cards(ctx.run_id).await.unwrap().iter().any(|c| c.source == "desk") }
    })
    .await;
    let open = store.open_cards(ctx.run_id).await.unwrap();
    assert_eq!(open.len(), 1, "{open:?}");
    let card = &open[0];
    assert_eq!((card.title.as_str(), card.asks.as_slice()), ("Go on into M1?", [1].as_slice()));
    assert_eq!(store.card(1).await.unwrap().unwrap().state, CardState::Merged);

    let panel = Panel::new(&ctl);
    let overview = panel.get("/api/overview").await;
    let desk = &overview["desk"];
    assert_eq!(desk["decisions"].as_array().unwrap().len(), 1, "{desk}");
    let shown = &desk["decisions"][0];
    assert_eq!(shown["id"], card.id);
    assert_eq!(shown["title"], "Go on into M1?");
    assert_eq!(shown["waiting"], "Planning M1 waits; nothing else does.");
    assert_eq!(
        shown["options"][0],
        json!({"key": "a", "label": "Go on", "consequence": "M1 planning starts.",
        "recommended": true, "does": "Tells the overseer: Go on into M1."})
    );
    assert_eq!(overview["attention"], json!([]), "nothing else needs the owner");

    // Signed in only, with a known card and option.
    let path = format!("/api/decisions/{}", card.id);
    let anonymous =
        panel.http.post(format!("{}{path}", panel.base)).json(&json!({"option": "a"})).send().await.unwrap();
    assert_eq!(anonymous.status().as_u16(), 401);
    let (status, _) = panel.post("/api/decisions/999", &json!({"option": "a"})).await;
    assert_eq!(status, 404);
    let (status, _) = panel.post("/api/decisions/D-x", &json!({"option": "a"})).await;
    assert_eq!(status, 404);
    let (status, body) = panel.post(&path, &json!({"option": "z"})).await;
    assert_eq!(status, 400, "{body}");
    let (status, _) = panel.post("/api/decisions/1", &json!({"option": "a"})).await;
    assert_eq!(status, 409, "the merged question is answered through the desk's card");

    let (status, body) = panel.post(&path, &json!({"option": "a"})).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = panel.post(&path, &json!({"option": "b"})).await;
    assert_eq!((status, body["error"].as_str()), (409, Some("this decision is already answered")), "{body}");
    let answered = store.card(card.id).await.unwrap().unwrap();
    assert_eq!((answered.state, answered.answer.as_deref()), (CardState::Answered, Some("a")));
    let events = store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title == "Owner decided: Go on into M1? → Go on"), "{events:?}");

    // The answer reaches the overseer as the owner's words.
    let read = || control.stats().rules.get("answered").copied().unwrap_or(0) >= 1;
    until(&ctx, "the overseer to read the answer", || std::future::ready(read())).await;
    let overview = panel.get("/api/overview").await;
    assert_eq!(overview["desk"]["decisions"], json!([]), "an answered card leaves the desk");

    shutdown.cancel();
    tokio::time::timeout(PATIENCE, ctl.join()).await.expect("the controller stops");
    control.shutdown().await;
    bulk.shutdown().await;
}
