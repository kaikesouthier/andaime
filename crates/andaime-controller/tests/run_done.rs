//! A run's end (`run::done`, `run::gate::settle`): it is done when its done-test passed on main
//! with no task open, or when the overseer finishes a run without a done-test; then nothing
//! starts and no provider is called, across restarts too.
//!
//! The first tests drive the merge gate against a real repository on the controller and fake
//! workers (git plumbing stands in for the worker's merge), as `gate.rs` does. The last one
//! starts the whole controller against `andaime-fake`, with no worker at all: it runs on every
//! platform.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing, clippy::string_slice)]

use andaime_agent::{LadderConfig, Routes};
use andaime_controller::config::{Config, Env};
use andaime_controller::git::{MAIN, Repos};
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::settle::Settle;
use andaime_controller::run::gate::{ExecCall, Gate, GateError, GateExec, Step, run_gate_with};
use andaime_controller::run::{Check, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, Unavailable};
use andaime_core::{ToolOutput, Usage, UsageRole};
use andaime_fake::{FakeHandle, FakeServer, Reply, Rule, Script, TEST_KEY};
use andaime_store::{Level, NewProofRun, NewTask, OutcomeData, OutcomeStep, ProofResult, Store, TaskData, TaskState};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(60);
/// The project's done-test in the gate tests.
const DONE_TEST: &str = "pytest -q";

// ---- git ------------------------------------------------------------------------------------------

fn git(dir: &Path, home: &Path, args: &[&str]) -> String {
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

#[derive(Clone)]
struct Bare {
    path: PathBuf,
    home: PathBuf,
}

impl Bare {
    fn git(&self, args: &[&str]) -> String {
        git(&self.path, &self.home, args)
    }

    fn rev(&self, r: &str) -> String {
        self.git(&["rev-parse", r])
    }

    fn commit_on(&self, branch: &str, parent: &str, message: &str) -> String {
        let tree = self.rev(&format!("{parent}^{{tree}}"));
        let c = self.git(&["commit-tree", &tree, "-p", parent, "-m", message]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

    /// What the worker's merge does: `branch` merged into main, pushed as `gate_branch`. Main
    /// merged into itself changes nothing: the clean tree of main.
    fn merge(&self, branch: &str, gate_branch: &str) -> (String, String) {
        let main = self.rev("refs/heads/main");
        if branch == MAIN {
            self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &main]);
            return (main.clone(), main);
        }
        let task = self.rev(&format!("refs/heads/{branch}"));
        let tree = self.rev(&format!("{task}^{{tree}}"));
        let c = self.git(&["commit-tree", &tree, "-p", &main, "-p", &task, "-m", "merge"]);
        self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &c]);
        (main, c)
    }
}

// ---- fake workers ---------------------------------------------------------------------------------

/// Workers that answer from a journal by exec id, like real ones: a repeated id is not run again.
struct Fake {
    bare: Bare,
    journal: Mutex<HashMap<String, ToolOutput>>,
    ran: Mutex<Vec<String>>,
    /// Commands that fail.
    failing: Mutex<Vec<String>>,
    /// While set, the project's done-test is taken but never answered: the controller stops
    /// while the worker runs it.
    hold: AtomicBool,
    held: Notify,
}

impl Fake {
    fn new(bare: Bare) -> Arc<Self> {
        Arc::new(Self {
            bare,
            journal: Mutex::default(),
            ran: Mutex::default(),
            failing: Mutex::default(),
            hold: AtomicBool::new(false),
            held: Notify::new(),
        })
    }

    fn ran(&self) -> Vec<String> {
        self.ran.lock().unwrap().clone()
    }

    fn run(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap();
                let (base, commit) = self.bare.merge(branch, call.input["gate_branch"].as_str().unwrap());
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["app.py"], "stat": " app.py | 2 +-", "patch": "-a\n+b", "truncated": false})
                    .to_string(),
            ),
            ("shell", _) => {
                let command = call.input["command"].as_str().unwrap();
                if self.failing.lock().unwrap().iter().any(|f| f == command) {
                    let log = "collected 5 items\nerror[E0308]: mismatched types\n[exit code: 1]";
                    ToolOutput::ok(log).with_metadata(json!({"exit_code": 1}))
                } else {
                    let log = "5 passed in 0.01s\n[exit code: 0]";
                    ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
                }
            }
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }
}

#[async_trait]
impl GateExec for Fake {
    fn workers(&self) -> Vec<String> {
        vec!["w-02".into(), "controller-box".into(), "w-01".into()]
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
        assert_ne!(call.worker, "controller-box", "excluded workers are never used");
        if call.id.starts_with("settle.") {
            assert_eq!(call.worker, "w-01", "the check of main takes the first worker in order");
        }
        let known = self.journal.lock().unwrap().get(&call.id).cloned();
        let out = if let Some(out) = known {
            out
        } else {
            self.ran.lock().unwrap().push(call.id.clone());
            let out = self.run(&call);
            self.journal.lock().unwrap().insert(call.id.clone(), out.clone());
            out
        };
        let project_test = call.tool == "shell" && call.input["command"] == DONE_TEST;
        if project_test && self.hold.load(Ordering::SeqCst) {
            self.held.notify_one();
            cancel.cancelled().await;
            return Err(GateError::Stopped);
        }
        Ok(out)
    }
}

// ---- the world ------------------------------------------------------------------------------------

/// No audit model: changes merge on their checks alone.
struct NoModels;

impl Models for NoModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

struct World {
    _dir: tempfile::TempDir,
    ctx: RunCtx,
    fake: Arc<Fake>,
    bare: Bare,
}

/// Project `demo` with one commit on main and one task, T-001: in the gate, or (`merged`)
/// merged already by an older controller, which recorded no verdict on main.
async fn world(done_test: Option<&str>, merged: bool) -> World {
    let dir = tempfile::tempdir().unwrap();
    let src = seed(dir.path());
    let repos = Arc::new(Repos::new(dir.path()).unwrap());
    let path = repos.init("demo").await.unwrap();
    let main = repos.import("demo", &src).await.unwrap();
    let bare = Bare { path, home: dir.path().join("home") };

    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    let task = NewTask {
        key: "a".into(),
        cluster: "build".into(),
        title: "Parse the links".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { done_test: "cargo test".into(), ..TaskData::default() },
    };
    store.add_tasks(run_id, vec![task]).await.unwrap().unwrap();
    if merged {
        store.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
    } else {
        bare.commit_on("task/T-001", &main, "work");
        let data = TaskData { branch: "task/T-001".into(), done_test: "cargo test".into(), ..TaskData::default() };
        assert!(store.claim_task("T-001", "builder-01", data).await.unwrap());
        store.gate_enter(run_id, "T-001").await.unwrap();
    }

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: done_test.map(str::to_owned),
        checks: vec![Check {
            name: "build".into(),
            command: "cargo build".into(),
            timeout_secs: 600,
            ..Check::default()
        }],
        clusters: Vec::new(),
        exclude_workers: vec!["controller-box".into()],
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
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    };
    let (events, _) = broadcast::channel(256);
    let ctx = RunCtx {
        store,
        hub,
        repos,
        models: Arc::new(NoModels),
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Fake::new(bare.clone());
    World { _dir: dir, ctx, fake, bare }
}

impl World {
    fn exec(&self) -> Arc<dyn GateExec> {
        Arc::clone(&self.fake) as Arc<dyn GateExec>
    }

    fn gate(&self) -> Gate {
        Gate::new(self.ctx.clone(), self.exec())
    }

    fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    /// The same run, as a controller started again would have it.
    fn restarted(&self) -> RunCtx {
        RunCtx { shutdown: CancellationToken::new(), ..self.ctx.clone() }
    }

    async fn run(&self) -> andaime_store::RunRow {
        self.ctx.store.run_by_id(self.ctx.run_id).await.unwrap().unwrap()
    }

    async fn ends(&self) -> Vec<andaime_store::EventRow> {
        self.ctx.store.recent_events(50).await.unwrap().into_iter().filter(|e| e.title == "Run done").collect()
    }
}

fn escalations(events: &mut broadcast::Receiver<RunEvent>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(e) = events.try_recv() {
        if let RunEvent::Escalation { agent, reason } = e {
            assert_eq!(agent, "gate");
            out.push(reason);
        }
    }
    out
}

// ---- the gate's tests -----------------------------------------------------------------------------

/// Rule 2: the gate records the project test's verdict with the commit it ran on; when its merge
/// moves main there and nothing is open, the run is done, and the gate stops.
#[tokio::test]
async fn the_last_merge_with_a_passing_done_test_ends_the_run() {
    let w = world(Some(DONE_TEST), false).await;
    let mut events = w.ctx.events.subscribe();
    let gate = tokio::spawn(run_gate_with(w.ctx.clone(), w.exec()));
    tokio::time::timeout(PATIENCE, gate).await.expect("the gate stops once the run is done").unwrap();

    let run = w.run().await;
    assert!(run.is_done());
    assert_eq!(run.done_commit.as_deref(), Some(w.main().as_str()), "done on the merge");
    assert_eq!(run.done_summary.as_deref(), Some("5 tests passed"));
    assert!(w.ctx.shutdown.is_cancelled(), "the run's own stop fired");
    let ran = w.fake.ran();
    assert!(ran.iter().any(|id| id.contains(".project-test-")), "{ran:?}");
    assert!(ran.iter().all(|id| !id.starts_with("settle.")), "the merge's verdict was main's: {ran:?}");
    let ends = w.ends().await;
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].level, Level::Info);
    let short = &w.main()[..7];
    assert!(ends[0].detail.contains(short) && ends[0].detail.contains("5 passed, 0 failed"), "{}", ends[0].detail);
    let mut seen = Vec::new();
    while let Ok(e) = events.try_recv() {
        seen.push(e);
    }
    assert!(seen.contains(&RunEvent::Run), "{seen:?}");
    assert!(!seen.iter().any(|e| matches!(e, RunEvent::Escalation { .. })), "{seen:?}");

    // A task the owner (or a late plan) adds now is refused: a done run takes no work.
    let late = NewTask { key: "late".into(), cluster: "build".into(), title: "Late".into(), ..NewTask::default() };
    let refused = w.ctx.store.add_tasks(w.ctx.run_id, vec![late]).await.unwrap();
    assert_eq!(refused, Err(andaime_store::TaskProblem::RunDone));
}

/// A project with outcomes and no done-test is done when all of them work on main as it is.
#[tokio::test]
async fn outcomes_that_all_work_on_main_end_the_run() {
    let w = world(None, true).await;
    let store = &w.ctx.store;
    let mut events = w.ctx.events.subscribe();
    let data = OutcomeData { says: "A link is made short".into(), ..OutcomeData::default() };
    let step = OutcomeStep { says: "it is short".into(), ..OutcomeStep::default() };
    store.put_outcome("demo", "A", 1, OutcomeData { steps: vec![step], ..data }).await.unwrap();
    let mut gate = w.gate();
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    assert!(escalations(&mut events).is_empty(), "what does not work asks for its work itself");

    let ran = |commit: &str| NewProofRun {
        project: "demo".into(),
        outcome: "A".into(),
        proof: 1,
        recipe: 1,
        commit: commit.into(),
        worker: "w-01".into(),
        task: None,
        result: ProofResult::Green,
        green: 1,
        detail: String::new(),
        log: String::new(),
        began: 1,
        ms: 1,
    };
    store.add_proof_run(ran("an earlier commit")).await.unwrap();
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle, "it was not tried on what main is now");
    store.add_proof_run(ran(&w.main())).await.unwrap();
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    let run = w.run().await;
    assert_eq!((run.done_commit, run.done_summary.as_deref()), (Some(w.main()), Some("all 1 outcomes work")));
    assert!(w.fake.ran().is_empty(), "nothing else had to run");
}

/// Rule 3: everything is merged but the done-test fails on main: the overseer is told at once,
/// with the first failing line, and once per main commit while nothing is open.
#[tokio::test]
async fn all_merged_with_a_failing_done_test_escalates_to_the_overseer() {
    let w = world(Some(DONE_TEST), false).await;
    w.fake.failing.lock().unwrap().push(DONE_TEST.into());
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let task = w.ctx.store.task("T-001").await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged, "the project's done-test does not decide the merge");

    let mut events = w.ctx.events.subscribe();
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    let told = escalations(&mut events);
    assert_eq!(told.len(), 1, "{told:?}");
    let short = &w.main()[..7];
    assert!(told[0].contains(&format!("fails on main at {short}: error[E0308]: mismatched types")), "{}", told[0]);
    assert!(told[0].contains("Re-plan"), "{}", told[0]);
    assert!(!w.run().await.is_done());
    assert!(!w.ctx.shutdown.is_cancelled());
    let warned = w.ctx.store.recent_events(50).await.unwrap();
    assert!(warned.iter().any(|e| e.level == Level::Warn && e.title.contains("done-test fails on main")));

    // Waking again on the same main says nothing new.
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    assert!(escalations(&mut events).is_empty());

    // A re-plan's task opens the run; once it closes on the same failing main, the overseer is
    // told again.
    let more =
        NewTask { key: "r".into(), cluster: "study".into(), title: "Read the logs".into(), ..NewTask::default() };
    w.ctx.store.add_tasks(w.ctx.run_id, vec![more]).await.unwrap().unwrap();
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    assert!(escalations(&mut events).is_empty(), "a task is open");
    w.ctx.store.set_task_state("T-002", TaskState::Merged, None).await.unwrap();
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    assert_eq!(escalations(&mut events).len(), 1);
    assert!(w.fake.ran().iter().all(|id| !id.starts_with("settle.")), "main's verdict was known");
    assert!(w.ends().await.is_empty());
}

/// Rule 5: after a restart with nothing open and main's verdict unknown (the first real run's
/// state), the done-test runs once on main, even when the controller stops while it runs and
/// restarts twice; then the run is done.
#[tokio::test]
async fn a_restart_with_nothing_open_checks_main_exactly_once() {
    let w = world(Some(DONE_TEST), true).await;
    let main = w.main();
    let run = w.ctx.run_id;

    // The first start: the check of main begins, and the controller stops while the worker
    // runs the done-test.
    w.fake.hold.store(true, Ordering::SeqCst);
    let first = w.restarted();
    let gate = tokio::spawn(run_gate_with(first.clone(), w.exec()));
    tokio::time::timeout(PATIENCE, w.fake.held.notified()).await.expect("the done-test was sent");
    first.shutdown.cancel();
    tokio::time::timeout(PATIENCE, gate).await.expect("the gate stops").unwrap();
    assert!(!w.run().await.is_done());
    let prefix = format!("settle.{run}.{}.0", &main[..12]);
    let ran = w.fake.ran();
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert_eq!(ran[0], format!("{prefix}.checkout"));
    assert!(ran[1].starts_with(&format!("{prefix}.project-test-")), "{ran:?}");

    // The second start asks for the same execs: the worker's journal answers them.
    w.fake.hold.store(false, Ordering::SeqCst);
    let second = w.restarted();
    let gate = tokio::spawn(run_gate_with(second.clone(), w.exec()));
    tokio::time::timeout(PATIENCE, gate).await.expect("the gate stops once the run is done").unwrap();
    assert_eq!(w.fake.ran(), ran, "nothing ran twice");
    let done = w.run().await;
    assert!(done.is_done());
    assert_eq!(
        (done.done_commit.as_deref(), done.done_summary.as_deref()),
        (Some(main.as_str()), Some("5 tests passed"))
    );
    assert!(second.shutdown.is_cancelled());
    let verdict = w.ctx.store.main_test(run).await.unwrap().unwrap();
    assert_eq!((verdict.commit.as_str(), verdict.passed), (main.as_str(), true));
    assert_eq!(w.ctx.store.test_samples(run).await.unwrap().len(), 1, "the check feeds the chart once");
    let branches = w.bare.git(&["branch", "--list", "gate/*"]);
    assert!(branches.is_empty(), "the check's branch is deleted: {branches}");

    // The third start finds the run done: it runs nothing.
    let third = w.restarted();
    let gate = tokio::spawn(run_gate_with(third, w.exec()));
    tokio::time::timeout(PATIENCE, gate).await.expect("the gate stops at once").unwrap();
    assert_eq!(w.fake.ran(), ran);
    assert_eq!(w.ends().await.len(), 1);
}

/// Rule 4: without a done-test, nothing open tells the overseer to end the run with
/// `finish_run`, once; nothing runs on a worker.
#[tokio::test]
async fn without_a_done_test_the_overseer_is_told_to_finish_the_run() {
    let w = world(None, true).await;
    let mut events = w.ctx.events.subscribe();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Idle);
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    let told = escalations(&mut events);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("`finish_run`") && told[0].contains("no done-test"), "{}", told[0]);
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    assert!(escalations(&mut events).is_empty());
    assert!(w.fake.ran().is_empty());
    assert!(!w.run().await.is_done());
}

/// A run that has no task yet is being planned, not done.
#[tokio::test]
async fn a_run_with_no_task_is_not_settled() {
    let w = world(Some(DONE_TEST), true).await;
    let ctx = RunCtx { run_id: w.ctx.store.current_run("fresh").await.unwrap().id, ..w.ctx.clone() };
    let mut events = ctx.events.subscribe();
    let mut gate = Gate::new(ctx, w.exec());
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    assert!(escalations(&mut events).is_empty());
    assert!(w.fake.ran().is_empty());
}

// ---- the whole controller -------------------------------------------------------------------------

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
