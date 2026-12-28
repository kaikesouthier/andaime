//! From the owner's brief to the first work, over the panel's API and with the real pieces.
//!
//! - `a_project_begins_with_its_owners_brief` runs everywhere: a project is made from a brief, its
//!   repository begins with it, it is read as soon as the project runs, and its owner replaces it.
//! - `a_brief_becomes_a_list_a_test_and_a_product_that_works` (unix only, as in `run_e2e.rs`): an
//!   agent writes the list, code and the auditor each send it back once, the first outcome gets its
//!   test and its first task, the gate lands that, and the outcome works on main.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_fake::{FakeHandle, FakeServer, Reply, Rule, Script, TEST_KEY};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const KEY_VAR: &str = "BRIEF_FAKE_KEY";
const BRIEF: &str = "A command that greets, called `hello`.\n\nIt prints hello and ends well.\nWith a name it greets that \
                     name instead.\n";

/// A controller with both lanes and no project of its own to run.
fn config(dir: &Path, control: &FakeHandle, bulk: &FakeHandle) -> Config {
    let lane = |name: &str, url: &str, more: &str| {
        format!(
            "[providers.{name}]\nbase_url = \"{url}\"\napi_key_env = \"{KEY_VAR}\"\nmodel = \"fake-large\"\n{more}\n\
             streams = 8\ncontext_window = 64000\nmax_tokens = 4096\n[providers.{name}.limits]\nmax_rps = 50\nburst = 10\n"
        )
    };
    let role = |name: &str, lane: &str| format!("{name} = {{ provider = \"{lane}\", model = \"fake-large\" }}\n");
    let text = [
        "[project]\nname = \"own\"\n".to_owned(),
        lane("control", &control.base_url(), "lane = \"control\""),
        lane("bulk", &bulk.base_url(), ""),
        "[roles]\n".to_owned(),
        role("overseer", "control"),
        role("master", "control"),
        role("watchdog", "control"),
        role("worker", "bulk"),
    ]
    .concat();
    let mut cfg = Config::parse(&text).unwrap();
    cfg.controller.data_dir = dir.join("controller");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.heartbeat_secs = 1;
    cfg.controller.offline_after_secs = 5;
    cfg.validated().unwrap()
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
        let base = format!("https://127.0.0.1:{}", ctl.panel_addr.port());
        Self { http, base, auth: format!("Bearer {}", ctl.owner_token) }
    }

    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut r = self.http.request(method, format!("{}{path}", self.base)).header("authorization", &self.auth);
        if let Some(body) = body {
            r = r.json(&body);
        }
        let r = r.send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.call(reqwest::Method::GET, path, None).await
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.call(reqwest::Method::POST, path, Some(body)).await
    }

    /// Asks for `path` until `ok` likes the answer.
    async fn until(&self, what: &str, patience: Duration, path: &str, ok: impl Fn(&Value) -> bool) -> Value {
        let end = tokio::time::Instant::now() + patience;
        loop {
            let (_, seen) = self.get(path).await;
            if ok(&seen) {
                return seen;
            }
            assert!(tokio::time::Instant::now() < end, "timed out waiting for {what}: {seen:#}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

async fn on_main(ctl: &Controller, file: &str) -> Option<String> {
    let main = ctl.repos.rev("greeter", "main").await.unwrap()?;
    ctl.repos.text("greeter", &main, file, 1 << 20).await.unwrap()
}

fn env() -> Env {
    Env::new(HashMap::from([(KEY_VAR.to_owned(), TEST_KEY.to_owned())]))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_project_begins_with_its_owners_brief() {
    let dir = tempfile::tempdir().unwrap();
    let quiet = || Script { rules: vec![Rule::new("any").reply(Reply::text("Nothing to do."))], ..Script::default() };
    let (_, control) = FakeServer::start(quiet()).await.unwrap();
    let (_, bulk) = FakeServer::start(quiet()).await.unwrap();
    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(config(dir.path(), &control, &bulk), env(), shutdown.clone()).await.unwrap();
    let panel = Panel::new(&ctl);

    // What cannot be a brief makes no project.
    let refused = [
        (json!({"id": "greeter", "brief": "x".repeat(201 * 1024)}), "at most 200"),
        (json!({"id": "greeter", "brief": BRIEF, "brief_outside": true}), "cannot lie outside"),
    ];
    for (body, why) in refused {
        let (status, said) = panel.post("/api/projects", body).await;
        assert!(status == 400 && said["error"].as_str().unwrap().contains(why), "{status} {said}");
    }
    assert_eq!(panel.get("/api/projects/greeter").await.0, 404);

    let body = json!({"id": "greeter", "name": "Greeter", "brief": BRIEF, "show_list_first": true});
    let (status, made) = panel.post("/api/projects", body).await;
    assert_eq!(status, 200, "{made}");
    assert_eq!(made["goal"], BRIEF.trim(), "a short brief is the goal");
    let file = std::fs::read_to_string(dir.path().join("controller/projects/greeter/project.toml")).unwrap();
    for part in ["lease_model = \"optimistic\"", "gate_batch_size = 8", "id = \"build\"", "id = \"research\"", "ci.sh"]
    {
        assert!(file.contains(part), "{part}\n---\n{file}");
    }
    let (_, brief) = panel.get("/api/projects/greeter/brief").await;
    assert_eq!((brief["text"].as_str(), brief["version"].as_u64()), (Some(BRIEF), Some(1)), "{brief}");
    assert_eq!((&brief["show_first"], &brief["looking"]), (&json!(true), &json!(null)));
    assert_eq!(on_main(&ctl, "BRIEF.md").await, None, "a repository could still be imported");

    // It starts: the brief is the first commit, and somebody reads it.
    let (status, started) = panel.post("/api/projects/greeter/start", json!(null)).await;
    assert_eq!(status, 200, "{started}");
    assert_eq!(on_main(&ctl, "BRIEF.md").await.as_deref(), Some(BRIEF));
    let main = ctl.repos.rev("greeter", "main").await.unwrap().unwrap();
    assert!(ctl.repos.parents("greeter", &main).await.unwrap().is_empty(), "the first commit");
    let patience = Duration::from_secs(60);
    let seen = panel
        .until("the first look", patience, "/api/projects/greeter/overview", |o| o["brief"]["task"].is_string())
        .await;
    assert_eq!(seen["brief"]["state"], "reading");
    assert!(seen.get("outcomes").is_none(), "{seen}");
    let task = seen["brief"]["task"].as_str().unwrap();
    let (_, task) = panel.get(&format!("/api/projects/greeter/tasks/{task}")).await;
    assert!(task.to_string().contains("Read the brief and list what the product must do"), "{task}");

    // The owner writes a better one while it is read.
    let better = "A command that greets.\n\nIt prints hello.\n";
    let (status, new) = panel.post("/api/projects/greeter/brief", json!({"text": better})).await;
    assert_eq!((status, &new["version"], &new["outside"]), (200, &json!(2), &json!(false)), "{new}");
    assert_eq!(on_main(&ctl, "BRIEF.md").await.as_deref(), Some(better));
    assert_eq!(panel.get("/api/projects/greeter").await.1["goal"], better.trim());
    assert_eq!(panel.post("/api/projects/greeter/brief", json!({"text": " "})).await.0, 400);
    assert_eq!(panel.post("/api/projects/greeter/brief/agree", json!(null)).await.0, 200);

    // One that is made without a word has no brief until it has a goal, and one from before never.
    assert_eq!(panel.post("/api/projects", json!({"id": "later"})).await.0, 200);
    assert_eq!(panel.get("/api/projects/later/brief").await.0, 404);
    let goal = Some(json!({"goal": "Count words."}));
    assert_eq!(panel.call(reqwest::Method::PATCH, "/api/projects/later", goal.clone()).await.0, 200);
    assert_eq!(panel.get("/api/projects/later/brief").await.1["text"], "Count words.\n");
    assert_eq!(panel.call(reqwest::Method::PATCH, "/api/projects/own", goal).await.0, 200);
    assert_eq!(panel.get("/api/projects/own/brief").await.0, 404);

    shutdown.cancel();
    tokio::time::timeout(patience, ctl.join()).await.expect("the controller stops");
    control.shutdown().await;
    bulk.shutdown().await;
}

/// The files `files` in one shell command that says `said` at its end.
#[cfg(unix)]
fn writes(files: &[(&str, &str)], said: &str) -> Reply {
    use std::fmt::Write as _;
    let mut command = String::from("set -e\n");
    for (name, text) in files {
        let _ = write!(command, "mkdir -p \"$(dirname {name})\"\ncat > {name} <<'END_OF_FILE'\n{text}\nEND_OF_FILE\n");
    }
    let _ = write!(command, "echo {said}");
    Reply::call("shell", json!({"command": command}))
}

/// Rules of the agent whose task is called `title`: `first` is its first answer, and after a tool
/// result that holds the text it gives the reply. In the end it finishes.
#[cfg(unix)]
fn agent(name: &str, title: &str, first: Reply, then: Vec<(&str, Reply)>) -> Vec<Rule> {
    let finish = json!({"summary": "it is written", "done": "all of it", "confidence": "high", "tests": ""});
    let mut rules = Vec::new();
    for (n, (after, reply)) in then.into_iter().chain([("wrote-", Reply::call("finish", finish))]).enumerate() {
        let mut rule = Rule::new(format!("{name}-{n}")).reply(reply);
        rule.first_user = Some(title.into());
        rule.tool_result = Some(after.into());
        rules.push(rule);
    }
    let mut begin = Rule::new(format!("{name}-first")).reply(first);
    begin.first_user = Some(title.into());
    begin.turn = Some(0);
    rules.push(begin);
    rules
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_brief_becomes_a_list_a_test_and_a_product_that_works() {
    let hello = json!({
        "rank": 1, "kind": "journey", "says": "Someone runs the command and is greeted",
        "from": [1, 2], "quotes": ["It prints hello and ends well."],
        "steps": [{"says": "The command runs and ends well"},
                  {"says": "It prints hello, also when it is run again", "after_restart": true}],
    });
    let name = |from: Value| {
        json!({
            "rank": 2, "kind": "journey", "says": "Someone is greeted by their name", "needs": ["HELLO"],
            "from": from, "quotes": ["With a name it greets that name instead."],
            "steps": [{"says": "Called with a name it prints that name"}, {"says": "It does not say hello to anybody else"}],
        })
        .to_string()
    };
    let hello = hello.to_string();
    let list = |name: &str, said: &str| {
        let files = [
            ("outcome-list/outcomes/HELLO.json", hello.as_str()),
            ("outcome-list/outcomes/NAME.json", name),
            ("outcome-list/rest.json", "{}"),
        ];
        writes(&files, said)
    };
    let (wrong, right) = (name(json!([2])), name(json!([3])));
    let mut rules = agent(
        "list",
        "Read the brief and list what the product must do",
        list(&wrong, "wrote-1"),
        vec![("is not right yet", list(&right, "wrote-2")), ("sends it back", list(&right, "wrote-3"))],
    );
    let fault = |name: &str, step: u32| json!({"name": name, "step": step, "says": format!("it is {name}")});
    let about = json!({
        "run": "sh \"$PROOF/hello.sh\"", "secs": 30,
        "names": [["the command at $TOOL"], ["it prints: hello"]],
        "pretend": {
            "env": {"TOOL": "$RUN/hello"}, "start": "sh \"$PROOF/small.sh\"", "ready": "test -x \"$RUN/hello\"",
            "faults": [fault("broken", 1), fault("rude", 2)],
        },
    })
    .to_string();
    let recipe = json!({"build": "sh ./build.sh", "build_secs": 60, "start_secs": 10, "env": {"TOOL": "$PWD/hello"}})
        .to_string();
    let test = "a=$(\"$TOOL\") || { echo 'STEP 1 wrong it did not end well'; exit 0; }\necho 'STEP 1 ok'\n\
                if [ \"$a\" = hello ] && [ \"$(\"$TOOL\")\" = hello ]; then echo 'STEP 2 ok'\n\
                else echo 'STEP 2 wrong it printed something else'; fi";
    let small = "case \"$FAULT\" in broken) do='exit 1' ;; rude) do='echo go away' ;; *) do='echo hello' ;; esac\n\
                 printf '#!/bin/sh\\n%s\\n' \"$do\" > \"$RUN/hello\"\nchmod +x \"$RUN/hello\"";
    let draft = [
        ("outcome-test/HELLO/test.json", about.as_str()),
        ("outcome-test/HELLO/recipe.json", recipe.as_str()),
        ("outcome-test/HELLO/test/hello.sh", test),
        ("outcome-test/HELLO/pretend/small.sh", small),
    ];
    rules.extend(agent("test", "Write the test of HELLO", writes(&draft, "wrote-t"), Vec::new()));
    let build = "printf '#!/bin/sh\\necho hello\\n' > hello\nchmod +x hello";
    rules.extend(agent(
        "build",
        "HELLO step 1: The command runs and ends well",
        writes(&[("build.sh", build)], "wrote-b"),
        Vec::new(),
    ));
    // Others may begin when the first outcome works: they are not what this is about.
    rules.push(Rule::new("rest").reply(Reply::text("I wait.")));
    let (_, bulk) = FakeServer::start(Script { rules, ..Script::default() }).await.unwrap();

    let on = |name: &str, tool: &str, reply: Reply| {
        let mut rule = Rule::new(name).reply(reply);
        rule.tools = vec![tool.into()];
        rule
    };
    let back = json!({"decision": "send_back", "reasons": ["line 3: say what happens with two names"]});
    let audit = on("audit", "verdict", Reply::call("verdict", back))
        .reply(Reply::call("verdict", json!({"decision": "approve"})));
    let rules = vec![
        audit,
        on("review", "finish_review", Reply::call("finish_review", json!({"summary": "all well"}))),
        Rule::new("rest").reply(Reply::text("Nothing to do.")),
    ];
    let (_, control) = FakeServer::start(Script { rules, ..Script::default() }).await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(config(dir.path(), &control, &bulk), env(), shutdown.clone()).await.unwrap();
    let panel = Panel::new(&ctl);
    let (_, token) = panel.post("/api/tokens", json!({"label": "run", "uses": 1, "ttl_hours": 1})).await;
    let worker = andaime_worker::WorkerConfig {
        controller: format!("127.0.0.1:{}", ctl.worker_addr.port()),
        token: Some(token["token"].as_str().unwrap().to_owned()),
        data_dir: dir.path().join("w/data"),
        workspace: dir.path().join("w/workspace"),
        name: "box".into(),
        labels: vec![],
        slots: 4,
        services_port: 0,
    };
    let worker = tokio::spawn(andaime_worker::run(worker, shutdown.clone()));
    let patience = Duration::from_secs(60);
    tokio::time::timeout(patience, async {
        while ctl.hub.live_workers().is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the worker comes online");

    assert_eq!(panel.post("/api/projects", json!({"id": "greeter", "brief": BRIEF})).await.0, 200);
    // Nobody here finds anything out or plans: the building would wait an hour for them.
    let alone = panel.call(reqwest::Method::PATCH, "/api/projects/greeter", Some(json!({"wave_tasks": 0}))).await;
    assert_eq!(alone.0, 200, "{}", alone.1);
    let (status, started) = panel.post("/api/projects/greeter/start", json!(null)).await;
    assert_eq!(status, 200, "{started}");

    // The list, after code and the auditor sent it back once each.
    let overview = "/api/projects/greeter/overview";
    let seen = panel.until("the list", 2 * patience, overview, |o| o["outcomes"]["total"] == 2).await;
    assert_eq!(seen["outcomes"]["list"][0]["says"], "Someone runs the command and is greeted", "{seen:#}");
    let stats = bulk.stats();
    for rule in ["list-first", "list-0", "list-1"] {
        assert_eq!(stats.rules.get(rule), Some(&1), "{rule}: {stats:?}");
    }

    // Its test, the first piece of work without a planner in between, the gate, and then it works on main.
    let works = |o: &Value| o["outcomes"]["list"][0]["state"] == "works";
    let seen = panel.until("the first outcome to work", 5 * patience, overview, works).await;
    assert_eq!(seen["outcomes"]["works"], 1, "{seen:#}");
    assert!(on_main(&ctl, "build.sh").await.is_some());
    assert_eq!(on_main(&ctl, "BRIEF.md").await.as_deref(), Some(BRIEF), "the owner's");
    assert_eq!(on_main(&ctl, "outcome-list/rest.json").await, None, "no part of the product");

    shutdown.cancel();
    tokio::time::timeout(patience, worker).await.expect("the worker stops").unwrap().unwrap();
    tokio::time::timeout(patience, ctl.join()).await.expect("the controller stops");
    control.shutdown().await;
    bulk.shutdown().await;
}
