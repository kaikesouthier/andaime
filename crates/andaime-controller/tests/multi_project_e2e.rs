//! Several projects at once in one controller, wired as it starts them: `andaime-fake` serves the
//! providers all of them share, and real workers connect over loopback and serve all of them.
//!
//! - `projects_run_side_by_side_and_each_sees_only_its_own` runs everywhere: three projects with the
//!   same clusters and roles plan and are placed over the same workers, one that cannot start leaves
//!   the others alone, and what happens in one is in no other's overview, events or desk. One is
//!   paused and one archived while the third goes on.
//! - `what_ran_runs_again_after_a_restart` runs everywhere: the controller starts again what was not
//!   stopped, under the same names, and one that cannot start any more stops nothing.
//! - `a_repair_leaves_the_agents_of_every_project_spread_again` runs everywhere.
//! - `three_projects_merge_at_once_on_shared_workers` needs a unix worker, as in `run_e2e.rs`: each
//!   project merges its task, in folders of its own, and archiving one leaves the others' checkouts.
//!
//! Nothing here sleeps to wait: waits look again after every event of the hub or a short while, under
//! a generous timeout that only fires when something is broken.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env};
use andaime_controller::run::RunCtx;
use andaime_core::{Picture, ToolOutput};
use andaime_fake::{FakeHandle, FakeServer, Reply, Role, Rule, Script, TEST_KEY};
use andaime_store::{AgentRow, CardKind, Matter, NewCard, NewExec, TaskState};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(60);
const KEY_VAR: &str = "MULTI_E2E_FAKE_KEY";
/// The inline project, whose agents have the plain names, and two with a file of their own.
const PROJECTS: [&str; 3] = ["linkshort", "shop", "blog"];

/// `[project]` and its clusters: each project writes one file, named after it. Nobody does research.
fn project(name: &str) -> String {
    project_of(name, 2)
}

fn project_of(name: &str, builders: u32) -> String {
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

fn folder(dir: &Path, name: &str) -> PathBuf {
    dir.join("controller").join("projects").join(name)
}

fn write_project(dir: &Path, name: &str, text: &str) {
    std::fs::create_dir_all(folder(dir, name)).unwrap();
    std::fs::write(folder(dir, name).join("project.toml"), text).unwrap();
}

/// A project file that is valid and whose run cannot start: its cluster's playbook is a file of its
/// own, which only the start reads.
fn with_playbook(name: &str) -> String {
    format!("{}\nplaybook = \"build.md\"\n", project(name))
}

/// The provider of every project: each plan master plans its project's one task, whoever builds it
/// writes the file and finishes, the audit approves and the overseer finds nothing to do. With
/// `waits`, the task waits for research no agent takes, so nothing is dispatched.
fn script(waits: bool) -> Script {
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
struct World {
    ctl: Controller,
    http: reqwest::Client,
    stop: CancellationToken,
    workers: Vec<JoinHandle<Result<(), andaime_worker::WorkerError>>>,
}

impl World {
    async fn start(dir: &Path, fake: &FakeHandle) -> Self {
        Self::with(dir, fake, 2).await
    }

    /// The inline project has so many builders.
    async fn with(dir: &Path, fake: &FakeHandle, builders: u32) -> Self {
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

    async fn stop(self) {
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

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.ask(reqwest::Method::GET, path, None).await;
        assert_eq!(status, 200, "GET {path}: {body}");
        body
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.ask(reqwest::Method::POST, path, Some(body)).await
    }

    /// Enrolls and connects a worker, or connects again the one of `dir/name`.
    async fn worker(&mut self, dir: &Path, name: &str) {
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
    async fn until(&self, what: &str, ok: impl AsyncFn() -> bool) {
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

    fn run(&self, project: &str) -> RunCtx {
        self.ctl.projects.run_ctx(project).unwrap_or_else(|| panic!("{project} does not run"))
    }

    async fn agents(&self, project: &str) -> Vec<AgentRow> {
        let run = self.run(project);
        run.store.agents(run.run_id).await.unwrap()
    }

    async fn status(&self, project: &str) -> String {
        self.get(&format!("/api/projects/{project}")).await["status"].as_str().unwrap().to_owned()
    }

    async fn planned(&self, project: &str, tasks: usize) {
        let run = self.run(project);
        self.until(&format!("the plan of {project}"), async || {
            run.store.tasks(run.run_id).await.unwrap().len() == tasks
        })
        .await;
    }

    /// Waits until each of `projects` has its builders on a worker, and says how many each worker has.
    async fn spread(&self, projects: &[&str]) -> BTreeMap<String, usize> {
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
    async fn operation(&self, id: &str) {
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
fn prefix(project: &str) -> String {
    if project == PROJECTS[0] { String::new() } else { format!("{project}_") }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn projects_run_side_by_side_and_each_sees_only_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let (_, fake) = FakeServer::start(script(true)).await.unwrap();
    write_project(dir.path(), "shop", &project("shop"));
    write_project(dir.path(), "blog", &project("blog"));
    write_project(dir.path(), "broken", &with_playbook("broken"));
    let mut world = World::start(dir.path(), &fake).await;
    for name in ["shop", "blog"] {
        let (status, started) = world.post(&format!("/api/projects/{name}/start"), json!(null)).await;
        assert_eq!((status, started["project"]["status"].as_str()), (200, Some("running")), "{started}");
    }
    // One that cannot start says why, and the others do not notice.
    let (status, failed) = world.post("/api/projects/broken/start", json!(null)).await;
    assert_ne!(status, 200, "{failed}");
    let broken = world.get("/api/projects/broken").await;
    assert_eq!(broken["status"], "error", "{broken}");
    assert!(broken["error"].as_str().unwrap().contains("build.md"), "{broken}");

    world.worker(dir.path(), "one").await;
    world.worker(dir.path(), "two").await;
    for name in PROJECTS {
        world.planned(name, 2).await;
        assert_eq!(world.status(name).await, "running");
        let agents: Vec<String> = world.agents(name).await.into_iter().map(|a| a.id).collect();
        for role in ["overseer", "master-plan", "desk", "builder-01", "builder-02"] {
            assert!(agents.contains(&format!("{}{role}", prefix(name))), "{name}: {agents:?}");
        }
        assert!(agents.iter().all(|id| id.starts_with(&prefix(name))), "{name}: {agents:?}");
    }
    // The workers are shared, and no project takes one for its own.
    let spread = world.spread(&PROJECTS).await;
    assert_eq!(spread.into_values().collect::<Vec<_>>(), [3, 3]);

    // Something happens in each: the owner holds an agent, called by the name all of them have, and
    // each desk asks a question.
    for name in PROJECTS {
        let (status, held) = world.post(&format!("/api/projects/{name}/agents/builder-01/pause"), json!({})).await;
        assert_eq!(status, 200, "{held}");
        let run = world.run(name);
        let card = NewCard {
            run_id: run.run_id,
            kind: CardKind::Decision,
            matter: Matter::Scope,
            source: "desk".into(),
            title: format!("How should {name} look?"),
            line: String::new(),
            options: json!([]),
            details: String::new(),
            waiting: String::new(),
            covers: Vec::new(),
            asks: Vec::new(),
        };
        run.store.add_card(card).await.unwrap();
        // And an agent looked at the page all of them have.
        let agent = format!("{}builder-02", prefix(name));
        let id = format!("{agent}.99.1.0");
        let look = NewExec {
            id: Some(id.clone()),
            worker_id: world.ctl.hub.live_workers()[0].id.clone(),
            tool: "look".into(),
            input: json!({}),
            cwd: None,
            timeout_secs: 60,
            requested_by: agent,
        };
        run.store.create_exec(look).await.unwrap();
        let picture = Picture {
            label: "/pricing at 1280 px, light".into(),
            file: Some(format!("{}.jpg", name.repeat(8))),
            ..Picture::default()
        };
        let seen = ToolOutput { images: vec![picture], ..ToolOutput::ok("seen") };
        run.store.finish_exec(&id, &seen, 1).await.unwrap();
    }
    for name in PROJECTS {
        let held = world.agents(name).await.into_iter().filter(|a| a.paused_reason == "Paused by the owner.");
        assert_eq!(held.map(|a| a.id).collect::<Vec<_>>(), [format!("{}builder-01", prefix(name))]);
        let said = format!("The owner paused {}builder-01", prefix(name));
        let titles: Vec<String> =
            world.run(name).store.recent_events(200).await.unwrap().into_iter().map(|e| e.title).collect();
        assert_eq!(titles.iter().filter(|t| t.starts_with("The owner paused")).collect::<Vec<_>>(), [&said]);

        let overview = world.get(&format!("/api/projects/{name}/overview")).await;
        let shots = overview["shots"].as_array().unwrap_or_else(|| panic!("{name} has no picture: {overview}"));
        let shown: Vec<_> = shots.iter().map(|s| (&s["agent"], &s["pictures"][0]["file"])).collect();
        let own = (json!(format!("{}builder-02", prefix(name))), json!(format!("{}.jpg", name.repeat(8))));
        assert_eq!(shown, [(&own.0, &own.1)]);
        let overview = overview.to_string();
        assert!(overview.contains(&said) && overview.contains(&format!("How should {name} look?")), "{overview}");
        for other in PROJECTS.into_iter().filter(|other| *other != name) {
            assert!(!overview.contains(&format!("How should {other} look?")), "{name} shows {other}'s: {overview}");
            assert!(!overview.contains(&format!("The file of {other}")), "{name} shows {other}'s: {overview}");
            assert!(other == PROJECTS[0] || !overview.contains(&prefix(other)), "{name} shows {other}'s: {overview}");
        }
    }

    // A list of projects says of each what is done and whether the owner is needed.
    let list = world.get("/api/projects").await;
    for name in PROJECTS {
        let row = list.as_array().unwrap().iter().find(|p| p["id"] == name).unwrap();
        assert_eq!((row["agents_total"].as_u64(), row["waits_for_owner"].as_u64()), (Some(5), Some(1)), "{row}");
        assert_eq!((row["outcomes_total"].as_u64(), row["outcomes_proven"].as_u64()), (Some(0), Some(0)), "{row}");
    }

    // One pauses and one is archived; the third goes on, and is given what they left.
    assert_eq!(world.post("/api/projects/shop/pause", json!({"paused": true})).await.0, 200);
    let (status, archived) = world.post("/api/projects/blog/archive", json!(null)).await;
    assert_eq!(status, 200, "{archived}");
    assert_eq!(world.status("shop").await, "paused");
    assert_eq!(world.status("blog").await, "archived");
    assert_eq!(world.status("linkshort").await, "running");
    assert!(!world.run("linkshort").shutdown.is_cancelled());
    assert!(!world.run("linkshort").store.run_by_id(world.run("linkshort").run_id).await.unwrap().unwrap().paused);
    assert_eq!(world.post("/api/projects/linkshort/agents/builder-01/resume", json!({})).await.0, 200);
    assert_eq!(world.post("/api/projects/shop/pause", json!({"paused": false})).await.0, 200);
    assert_eq!(world.status("shop").await, "running");

    world.stop().await;
    fake.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_ran_runs_again_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (_, fake) = FakeServer::start(script(true)).await.unwrap();
    write_project(dir.path(), "shop", &with_playbook("shop"));
    std::fs::write(folder(dir.path(), "shop").join("build.md"), "Build it.").unwrap();
    write_project(dir.path(), "blog", &project("blog"));
    write_project(dir.path(), "idle", &project("idle"));
    let world = World::start(dir.path(), &fake).await;
    for name in ["shop", "blog"] {
        assert_eq!(world.post(&format!("/api/projects/{name}/start"), json!(null)).await.0, 200);
    }
    let mut before = BTreeMap::new();
    for name in PROJECTS {
        world.planned(name, 2).await;
        let agents: Vec<String> = world.agents(name).await.into_iter().map(|a| a.id).collect();
        before.insert(name, (world.run(name).run_id, agents));
    }
    world.stop().await;

    // All of them, in the runs they were in and with the agents they had. One nobody started stays.
    let world = World::start(dir.path(), &fake).await;
    for name in PROJECTS {
        assert_eq!(world.status(name).await, "running", "{name}");
        let agents: Vec<String> = world.agents(name).await.into_iter().map(|a| a.id).collect();
        assert_eq!(before[name], (world.run(name).run_id, agents), "{name}");
    }
    assert_eq!(world.status("idle").await, "created");
    // What the owner archives, and what cannot start any more, does not come back. The rest does.
    assert_eq!(world.post("/api/projects/blog/archive", json!(null)).await.0, 200);
    world.stop().await;
    std::fs::remove_file(folder(dir.path(), "shop").join("build.md")).unwrap();

    let world = World::start(dir.path(), &fake).await;
    assert_eq!(world.status("linkshort").await, "running");
    assert_eq!(world.status("blog").await, "archived");
    let shop = world.get("/api/projects/shop").await;
    assert_eq!(shop["status"], "error", "{shop}");
    assert!(shop["error"].as_str().unwrap().contains("build.md"), "{shop}");
    let said = world.ctl.store.recent_events(50).await.unwrap();
    let said = said.iter().find(|e| e.title == "shop could not start with the controller").expect("an event");
    assert_eq!(said.run_id, Some(before["shop"].0), "it is in that project's news: {said:?}");
    // Mended, it starts from the panel, and with the next controller again.
    std::fs::write(folder(dir.path(), "shop").join("build.md"), "Build it.").unwrap();
    assert_eq!(world.post("/api/projects/shop/start", json!(null)).await.0, 200);
    assert_eq!(world.status("shop").await, "running");
    world.stop().await;
    let world = World::start(dir.path(), &fake).await;
    assert_eq!(world.status("shop").await, "running");
    world.stop().await;
    fake.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repair_leaves_the_agents_of_every_project_spread_again() {
    let dir = tempfile::tempdir().unwrap();
    let (_, fake) = FakeServer::start(script(true)).await.unwrap();
    write_project(dir.path(), "shop", &project("shop"));
    let mut world = World::start(dir.path(), &fake).await;
    assert_eq!(world.post("/api/projects/shop/start", json!(null)).await.0, 200);
    let two = ["linkshort", "shop"];
    world.worker(dir.path(), "one").await;
    world.worker(dir.path(), "two").await;
    world.spread(&two).await;
    // One of each project on each worker. (That a repair waits for the work of both is tested beside
    // `evacuate_worker`: here nobody has any, and the drain alone may move them first.)
    let store = &world.ctl.store;
    for (agent, on) in
        [("builder-01", "w-01"), ("builder-02", "w-02"), ("shop_builder-01", "w-01"), ("shop_builder-02", "w-02")]
    {
        store.set_agent_work(agent, None, Some(on)).await.unwrap();
    }

    let hub = &world.ctl.hub;
    let op = hub.request_worker_operation("w-01", "repair", json!({"reason": "test"})).await.unwrap();
    world.operation(op["id"].as_str().unwrap()).await;
    // It serves both again afterwards.
    world.spread(&two).await;
    world.stop().await;
    fake.shutdown().await;
}

/// Runs git in `dir`, and gives what it printed.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[cfg_attr(not(unix), ignore = "the worker's git and shell tools need unix, as in run_e2e.rs")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_projects_merge_at_once_on_shared_workers() {
    let dir = tempfile::tempdir().unwrap();
    let (_, fake) = FakeServer::start(script(false)).await.unwrap();
    for name in ["shop", "blog"] {
        write_project(dir.path(), name, &project_of(name, 1));
    }
    let mut world = World::with(dir.path(), &fake, 1).await;
    for name in PROJECTS {
        let seed = dir.path().join("seed").join(name);
        std::fs::create_dir_all(&seed).unwrap();
        std::fs::write(seed.join("README.md"), format!("{name}\n")).unwrap();
        git(&seed, &["init", "--quiet", "--initial-branch", "main"]);
        git(&seed, &["add", "README.md"]);
        git(&seed, &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "--quiet", "-m", "first"]);
        world.ctl.repos.import(name, &seed).await.unwrap();
    }
    for name in ["shop", "blog"] {
        assert_eq!(world.post(&format!("/api/projects/{name}/start"), json!(null)).await.0, 200);
    }
    // One worker: every checkout of every project is on it.
    world.worker(dir.path(), "one").await;

    for name in PROJECTS {
        let run = world.run(name);
        world
            .until(&format!("the task of {name} to merge"), async || {
                let tasks = run.store.tasks(run.run_id).await.unwrap();
                let done = run.store.run_by_id(run.run_id).await.unwrap().unwrap().is_done();
                // The run is done a moment before its event is written.
                let told = run.store.recent_events(500).await.unwrap().iter().any(|e| e.title == "Run done");
                done && told && tasks.len() == 1 && tasks[0].state == TaskState::Merged
            })
            .await;
    }
    let mut tasks = Vec::new();
    for name in PROJECTS {
        // Main has the project's own file and no other's.
        let files = git(&world.ctl.repos.path(name).unwrap(), &["ls-tree", "--name-only", "main"]);
        assert_eq!(files.lines().collect::<Vec<_>>(), ["README.md", &format!("{name}.txt")]);
        let run = world.run(name);
        let task = run.store.tasks(run.run_id).await.unwrap().remove(0).id;
        // Each wrote in a folder no other project's agent has, though all are called alike.
        let calls = run.store.recent_execs(1000).await.unwrap();
        let wrote: Vec<_> = calls.iter().filter(|e| e.tool == "write").collect();
        let [write] = wrote.as_slice() else { panic!("one write in {name}: {wrote:?}") };
        assert_eq!(write.cwd.as_deref(), Some(format!("agents/{}/{task}", write.requested_by).as_str()));
        assert_eq!(write.requested_by, format!("{}builder-01", prefix(name)));
        let events = run.store.recent_events(500).await.unwrap();
        assert_eq!(events.iter().filter(|e| e.title == "Run done").count(), 1, "{name}: {events:?}");
        tasks.push(task);
    }
    assert_eq!(tasks.iter().collect::<BTreeSet<_>>().len(), 3, "tasks are numbered over all projects");

    // One project goes and the worker is cleaned: what the others' agents have there stays as it was.
    let checkout = |name: &str, task: &str| {
        dir.path().join("one/workspace/agents").join(format!("{}builder-01", prefix(name))).join(task)
    };
    for (name, task) in PROJECTS.iter().zip(&tasks) {
        std::fs::write(checkout(name, task).join("unsaved.txt"), *name).unwrap();
    }
    assert_eq!(world.post("/api/projects/shop/archive", json!(null)).await.0, 200);
    let op = world.ctl.hub.request_worker_operation("w-01", "repair", json!({"reason": "test"})).await.unwrap();
    world.operation(op["id"].as_str().unwrap()).await;
    for (name, task) in PROJECTS.iter().zip(&tasks) {
        let unsaved = std::fs::read_to_string(checkout(name, task).join("unsaved.txt"));
        assert_eq!(unsaved.unwrap(), *name);
    }

    world.stop().await;
    fake.shutdown().await;
}
