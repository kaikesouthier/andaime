//! A controller with several projects, a fake provider for all of them, and workers over loopback.

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_controller::run::RunCtx;
use andaime_fake::{FakeHandle, Reply, Role, Rule, Script, TEST_KEY};
use andaime_store::AgentRow;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(60);
const KEY_VAR: &str = "MULTI_E2E_FAKE_KEY";
/// The inline project, whose agents have the plain names, and two with a file of their own.
pub(super) const PROJECTS: [&str; 3] = ["linkshort", "shop", "blog"];

/// `[project]` and its clusters: each project writes one file, named after it. Nobody does research.
pub(super) fn project(name: &str) -> String {
    project_of(name, 2)
}

pub(super) fn project_of(name: &str, builders: u32) -> String {
    format!(
        r#"
        [project]
        name = "{name}"
        goal = "Write {name}.txt."
        done_test = "test -f {name}.txt && echo '1 passed in 0.01s'"
        review_every_mins = 60

        [[project.checks]]
        name = "files"
        command = "ls"
        timeout_secs = 60

        [[clusters]]
        id = "research"
        role = "researcher"
        agents = 0

        [[clusters]]
        id = "build"
        role = "builder"
        agents = {builders}
        "#
    )
}

/// The controller's configuration, with the inline project in it.
fn config(dir: &Path, fake: &FakeHandle, builders: u32) -> Config {
    let text = format!(
        r#"
        {project}

        [providers.fake]
        base_url = "{url}"
        api_key_env = "{KEY_VAR}"
        model = "fake-large"
        lane = "control"
        streams = 12
        context_window = 32000
        max_tokens = 4096
        [providers.fake.limits]
        max_rps = 100
        burst = 50

        [roles]
        overseer = {{ provider = "fake", model = "fake-large" }}
        master = {{ provider = "fake", model = "fake-large" }}
        watchdog = {{ provider = "fake", model = "fake-large" }}
        worker = {{ provider = "fake", model = "fake-large" }}
        "#,
        project = project_of(PROJECTS[0], builders),
        url = fake.base_url(),
    );
    let mut cfg = Config::parse(&text).unwrap();
    cfg.controller.data_dir = dir.join("controller");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.heartbeat_secs = 1;
    cfg.controller.offline_after_secs = 5;
    cfg.validated().unwrap()
}

pub(super) fn folder(dir: &Path, name: &str) -> PathBuf {
    dir.join("controller").join("projects").join(name)
}

pub(super) fn write_project(dir: &Path, name: &str, text: &str) {
    std::fs::create_dir_all(folder(dir, name)).unwrap();
    std::fs::write(folder(dir, name).join("project.toml"), text).unwrap();
}

/// A project file that is valid and whose run cannot start: its cluster's playbook is a file of its
/// own, which only the start reads.
pub(super) fn with_playbook(name: &str) -> String {
    format!("{}\nplaybook = \"build.md\"\n", project(name))
}

/// The provider of every project: each plan master plans its project's one task, whoever builds it
/// writes the file and finishes, the audit approves and the overseer finds nothing to do. With
/// `waits`, the task waits for research no agent takes, so nothing is dispatched.
pub(super) fn script(waits: bool) -> Script {
    let mut rules = Vec::new();
    let rule = |name: String, tool: &str, of: Option<String>, reply: Reply| {
        let mut rule = Rule::new(name).reply(reply);
        rule.tools = vec![tool.into()];
        rule.first_user = of;
        rule
    };
    for name in PROJECTS {
        let goal = Some(format!("Write {name}.txt."));
        let mut tasks = vec![json!({"key": "file", "title": format!("The file of {name}"), "kind": "build",
            "description": format!("Write {name}.txt, no more."), "cluster": "build",
            "done_test": format!("grep -q {name} {name}.txt"), "files": [format!("{name}.txt")]})];
        if waits {
            tasks[0]["deps"] = json!(["survey"]);
            tasks.push(json!({"key": "survey", "title": format!("Survey {name}"), "description": "Look around.",
                "kind": "research", "cluster": "research", "done_test": "", "files": []}));
        }
        let mut done =
            rule(format!("{name}-planned"), "add_tasks", goal.clone(), Reply::call("finish", json!({"summary": "ok"})));
        done.last_message = Some(Role::Tool);
        done.tool_result = Some("Added".into());
        rules.push(done);
        rules.push(rule(format!("{name}-plan"), "add_tasks", goal, Reply::call("add_tasks", json!({"tasks": tasks}))));

        let task = Some(format!("The file of {name}"));
        let status = json!({"summary": format!("{name}.txt is written"), "done": "the file", "confidence": "high",
                            "tests": "1 passed, 0 failed"});
        let mut finish = rule(format!("{name}-finish"), "write", task.clone(), Reply::call("finish", status));
        finish.tool_result = Some(format!("Created {name}.txt"));
        rules.push(finish);
        let file = json!({"path": format!("{name}.txt"), "content": format!("{name}\n")});
        rules.push(rule(format!("{name}-write"), "write", task, Reply::call("write", file)));
    }
    rules.push(rule("audit".into(), "verdict", None, Reply::call("verdict", json!({"decision": "approve"}))));
    let review = Reply::call("finish_review", json!({"summary": "all well"}));
    rules.push(rule("review".into(), "finish_review", None, review));
    Script { rules, ..Script::default() }
}

/// A controller with its panel, and the workers that serve it.
pub(super) struct World {
    pub(super) ctl: Controller,
    http: reqwest::Client,
    stop: CancellationToken,
    workers: Vec<JoinHandle<Result<(), andaime_worker::WorkerError>>>,
}

impl World {
    pub(super) async fn start(dir: &Path, fake: &FakeHandle) -> Self {
        Self::with(dir, fake, 2).await
    }

    /// The inline project has so many builders.
    pub(super) async fn with(dir: &Path, fake: &FakeHandle, builders: u32) -> Self {
        let stop = CancellationToken::new();
        let env = Env::new(HashMap::from([(KEY_VAR.to_owned(), TEST_KEY.to_owned())]));
        let ctl = andaime_controller::start(config(dir, fake, builders), env, stop.clone()).await.unwrap();
        let http = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([reqwest::Certificate::from_pem(ctl.ca_pem.as_bytes()).unwrap()])
            .build()
            .unwrap();
        Self { ctl, http, stop, workers: Vec::new() }
    }

    pub(super) async fn stop(self) {
        self.stop.cancel();
        for worker in self.workers {
            tokio::time::timeout(PATIENCE, worker).await.expect("a worker stops").unwrap().unwrap();
        }
        tokio::time::timeout(PATIENCE, self.ctl.join()).await.expect("the controller stops");
    }

    async fn ask(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let url = format!("https://127.0.0.1:{}{path}", self.ctl.panel_addr.port());
        let mut request = self.http.request(method, url).bearer_auth(&self.ctl.owner_token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let answer = request.send().await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap_or(Value::Null))
    }

    pub(super) async fn get(&self, path: &str) -> Value {
        let (status, body) = self.ask(reqwest::Method::GET, path, None).await;
        assert_eq!(status, 200, "GET {path}: {body}");
        body
    }

    pub(super) async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.ask(reqwest::Method::POST, path, Some(body)).await
    }

    /// Enrolls and connects a worker, or connects again the one of `dir/name`.
    pub(super) async fn worker(&mut self, dir: &Path, name: &str) {
        let (_, token) = self.post("/api/tokens", json!({"label": name, "uses": 1, "ttl_hours": 1})).await;
        let cfg = andaime_worker::WorkerConfig {
            controller: format!("127.0.0.1:{}", self.ctl.worker_addr.port()),
            token: Some(token["token"].as_str().unwrap().to_owned()),
            data_dir: dir.join(name).join("data"),
            workspace: dir.join(name).join("workspace"),
            name: name.to_owned(),
            labels: vec![],
            slots: 4,
            services_port: 0,
        };
        self.workers.push(tokio::spawn(andaime_worker::run(cfg, self.stop.clone())));
        let count = self.workers.len();
        self.until("the worker to come online", async || self.ctl.hub.live_workers().len() == count).await;
    }

    /// Waits until `ok` holds, looking again after every event of the hub and a few times a second.
    pub(super) async fn until(&self, what: &str, ok: impl AsyncFn() -> bool) {
        let mut events = self.ctl.hub.subscribe();
        let wait = async {
            while !ok().await {
                let _ = tokio::time::timeout(Duration::from_millis(200), events.recv()).await;
            }
        };
        if tokio::time::timeout(PATIENCE, wait).await.is_err() {
            let said = self.ctl.store.recent_events(30).await.unwrap();
            let said: Vec<String> =
                said.into_iter().map(|e| format!("{}: {} ({})", e.kind, e.title, e.detail)).collect();
            panic!("timed out waiting for {what}; the latest events:\n{}", said.join("\n"));
        }
    }

    pub(super) fn run(&self, project: &str) -> RunCtx {
        self.ctl.projects.run_ctx(project).unwrap_or_else(|| panic!("{project} does not run"))
    }

    pub(super) async fn agents(&self, project: &str) -> Vec<AgentRow> {
        let run = self.run(project);
        run.store.agents(run.run_id).await.unwrap()
    }

    pub(super) async fn status(&self, project: &str) -> String {
        self.get(&format!("/api/projects/{project}")).await["status"].as_str().unwrap().to_owned()
    }

    pub(super) async fn planned(&self, project: &str, tasks: usize) {
        let run = self.run(project);
        self.until(&format!("the plan of {project}"), async || {
            run.store.tasks(run.run_id).await.unwrap().len() == tasks
        })
        .await;
    }

    /// Waits until each of `projects` has its builders on a worker, and says how many each worker has.
    pub(super) async fn spread(&self, projects: &[&str]) -> BTreeMap<String, usize> {
        self.until("the builders to be spread", async || {
            let on = self.builders(projects).await;
            let (most, least) = (on.values().max().copied(), on.values().min().copied());
            on.values().sum::<usize>() == projects.len() * 2
                && on.len() == self.workers.len()
                && most.zip(least).is_some_and(|(most, least)| most - least <= 1)
        })
        .await;
        self.builders(projects).await
    }

    /// Waits until an operation on a worker is done.
    pub(super) async fn operation(&self, id: &str) {
        self.until("the worker's operation to be done", async || {
            let op = self.ctl.hub.worker_operation(id).await.unwrap().unwrap();
            assert_ne!(op["state"], "failed", "{op}");
            op["state"] == "done"
        })
        .await;
    }

    async fn builders(&self, projects: &[&str]) -> BTreeMap<String, usize> {
        let mut on = BTreeMap::new();
        for project in projects {
            for agent in self.agents(project).await {
                if let Some(worker) = agent.worker_id {
                    *on.entry(worker).or_default() += 1;
                }
            }
        }
        on
    }
}

/// What goes before the names of a project's agents.
pub(super) fn prefix(project: &str) -> String {
    if project == PROJECTS[0] { String::new() } else { format!("{project}_") }
}
