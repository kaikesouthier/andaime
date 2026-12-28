//! The merge gate's state machine against a real repository on the controller, a fake set of
//! workers (git plumbing stands in for the worker's merge) and a scripted audit model.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Priority, Routes, Scheduler, Ticket};
use andaime_controller::git::{MAIN, Repos};
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{ExecCall, Gate, GateError, GateExec, GateWorker, Step, run_gate_with};
use andaime_controller::run::{
    Check, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, SpendState, Unavailable,
};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{GateState, NewTask, Store, TaskData, TaskState, TestCounts};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;

// ---- git on the controller's bare repository ------------------------------------------------------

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

    /// A new commit on top of `parent` (same tree), put on `branch`.
    fn commit_on(&self, branch: &str, parent: &str, message: &str) -> String {
        let tree = self.rev(&format!("{parent}^{{tree}}"));
        let c = self.git(&["commit-tree", &tree, "-p", parent, "-m", message]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

    /// What the worker's merge does: `branch` merged into main, kept as `gate_branch`.
    fn merge(&self, branch: &str, gate_branch: &str) -> (String, String) {
        let main = self.rev("refs/heads/main");
        let task = self.rev(&format!("refs/heads/{branch}"));
        let tree = self.rev(&format!("{task}^{{tree}}"));
        let c = self.git(&["commit-tree", &tree, "-p", &main, "-p", &task, "-m", "merge"]);
        self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &c]);
        (main, c)
    }

    fn contains(&self, ancestor: &str, commit: &str) -> bool {
        std::process::Command::new("git")
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["merge-base", "--is-ancestor", ancestor, commit])
            .status()
            .unwrap()
            .success()
    }
}

// ---- fake workers ---------------------------------------------------------------------------------

/// Workers that answer from a journal by exec id, like real ones: a repeated id is not run again.
struct Fake {
    bare: Bare,
    workers: Mutex<Vec<String>>,
    journal: Mutex<HashMap<String, ToolOutput>>,
    ran: Mutex<Vec<ExecCall>>,
    conflict: AtomicBool,
    failing: Mutex<Vec<String>>,
    /// Failing commands end only after these models' audit gave its verdict.
    after_audit: Mutex<Option<Arc<TestModels>>>,
    /// Moves main once, before the first check runs.
    move_main: AtomicBool,
    /// Pauses the run when this shell command finishes (as the owner pausing does).
    pause_on: Mutex<Option<(String, Store)>>,
    /// Starts draining the call's worker once this call ("merge" or a shell command) finishes,
    /// when it runs on that worker: (what, worker).
    drain_on: Mutex<Option<(String, String)>>,
    /// The change shows on a page, on workers that run the gate's checkouts in sandboxes and can
    /// show pages.
    pages: AtomicBool,
}

impl Fake {
    fn new(bare: Bare) -> Arc<Self> {
        Arc::new(Self {
            bare,
            workers: Mutex::new(vec!["controller-box".into(), "w-01".into()]),
            journal: Mutex::default(),
            ran: Mutex::default(),
            conflict: AtomicBool::new(false),
            failing: Mutex::default(),
            after_audit: Mutex::default(),
            move_main: AtomicBool::new(false),
            pause_on: Mutex::default(),
            drain_on: Mutex::default(),
            pages: AtomicBool::new(false),
        })
    }

    fn is_shell(call: &ExecCall, command: &str) -> bool {
        call.tool == "shell" && call.input["command"].as_str() == Some(command)
    }

    fn ran(&self) -> Vec<String> {
        self.ran.lock().unwrap().iter().map(|c| c.id.clone()).collect()
    }

    /// The steps that ran, a check's without the fingerprint of its command.
    fn steps(&self) -> Vec<String> {
        self.ran()
            .iter()
            .map(|id| {
                let step = id.splitn(5, '.').nth(4).unwrap_or_default();
                let check = step.strip_prefix("check").and_then(|rest| rest.split_once('-'));
                check.map_or_else(|| step.to_owned(), |(i, _)| format!("check{i}"))
            })
            .collect()
    }

    fn run(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let out = match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                if self.conflict.load(Ordering::SeqCst) {
                    let base = self.bare.rev("refs/heads/main");
                    return ToolOutput::ok(json!({"merged": false, "base": base, "conflicts": ["app.py"]}).to_string());
                }
                let branch = call.input["branch"].as_str().unwrap();
                let (base, commit) = self.bare.merge(branch, call.input["gate_branch"].as_str().unwrap());
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": [if self.pages.load(Ordering::SeqCst) { "site/home.css" } else { "app.py" }], "stat": " app.py | 2 +-", "patch": "-a\n+b", "truncated": false})
                    .to_string(),
            ),
            ("shell", _) => {
                let command = call.input["command"].as_str().unwrap();
                if command == "pwd" && self.pages.load(Ordering::SeqCst) {
                    ToolOutput::ok("/work\n")
                } else if command == "pwd" {
                    let cwd = call.cwd.as_deref().unwrap_or_default();
                    ToolOutput::ok(format!("/work/{cwd}\n"))
                } else {
                    if self.move_main.swap(false, Ordering::SeqCst) {
                        let main = self.bare.rev("refs/heads/main");
                        self.bare.commit_on(MAIN, &main, "someone else's merge");
                    }
                    if self.failing.lock().unwrap().iter().any(|f| f == command) {
                        let log = format!("{}error[E0308]: mismatched types\n[exit code: 101]", "noise\n".repeat(2000));
                        ToolOutput::ok(log).with_metadata(json!({"exit_code": 101}))
                    } else {
                        let log = "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; \
                                   finished in 0.01s\n[exit code: 0]";
                        ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
                    }
                }
            }
            ("read", _) => ToolOutput::ok("print('b')"),
            ("look", _) => ToolOutput::ok("/ at 375 px: no problems").with_metadata(json!({"looked": true})),
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        };
        // The worker starts draining right after this call, as a worker does: the call it has
        // finishes, and it takes no new one.
        let drains = self.drain_on.lock().unwrap().clone().is_some_and(|(what, worker)| {
            worker == call.worker
                && ((what == "merge" && call.tool == "repo" && action == "merge") || Self::is_shell(call, &what))
        });
        if drains {
            let worker = call.worker.clone();
            self.workers.lock().unwrap().retain(|w| w != &worker);
        }
        out
    }
}

#[async_trait]
impl GateExec for Fake {
    fn workers(&self) -> Vec<String> {
        self.workers.lock().unwrap().clone()
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        let look = self.pages.load(Ordering::SeqCst);
        look.then(|| GateWorker { id: worker.to_owned(), look, ..GateWorker::default() })
    }

    fn sandboxed(&self, _worker: &str, _dir: &str) -> bool {
        self.pages.load(Ordering::SeqCst)
    }

    async fn exec(&self, call: ExecCall, _cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
        assert_ne!(call.worker, "controller-box", "excluded workers are never used");
        if let Some(out) = self.journal.lock().unwrap().get(&call.id) {
            return Ok(out.clone());
        }
        assert!(
            self.workers.lock().unwrap().contains(&call.worker),
            "the gate sent {} to {}, which cannot host it",
            call.id,
            call.worker
        );
        self.ran.lock().unwrap().push(call.clone());
        let audited = self.after_audit.lock().unwrap().clone();
        if let Some(models) = audited.filter(|_| self.failing.lock().unwrap().iter().any(|f| Self::is_shell(&call, f)))
        {
            while models.used.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // The verdict is a call in the answer that was just booked.
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let out = self.run(&call);
        self.journal.lock().unwrap().insert(call.id.clone(), out.clone());
        // The run is paused right after the chosen command, as the owner pausing does.
        let pause = self
            .pause_on
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(command, _)| Self::is_shell(&call, command))
            .map(|(_, store)| store.clone());
        if let Some(store) = pause {
            let run = store.current_run("demo").await.unwrap();
            store.set_run_paused(run.id, true).await.unwrap();
        }
        Ok(out)
    }
}

// ---- a scripted audit model -----------------------------------------------------------------------

struct Script {
    answers: Mutex<VecDeque<Vec<Result<StreamEvent, ProviderError>>>>,
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "bulk"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        let events = self.answers.lock().unwrap().pop_front().expect("the audit script ran out");
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn call(id: &str, name: &str, args: &Value) -> Vec<Result<StreamEvent, ProviderError>> {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: name.into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args.to_string() }),
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

struct TestModels {
    routes: Option<Routes>,
    /// The role of each request booked.
    used: Mutex<Vec<(UsageRole, Usage)>>,
    /// Whether DeepSeek's day is capped, so the masters run on the bulk route.
    capped: AtomicBool,
    /// Told each time a session asks for its routes.
    routed: Notify,
}

impl Models for TestModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        assert!(matches!(role, ModelRole::Master | ModelRole::Audit), "{role:?}");
        self.routed.notify_one();
        self.routes.clone().ok_or(Unavailable::NotConfigured(role))
    }

    fn usage(&self, role: UsageRole, _provider: &str, _model: &str, usage: &Usage) {
        self.used.lock().unwrap().push((role, *usage));
    }

    fn spend(&self) -> Vec<Spend> {
        if !self.capped.load(Ordering::SeqCst) {
            return Vec::new();
        }
        vec![Spend {
            provider: "deepseek".into(),
            day: "2026-12-18".into(),
            dollars: 5.2,
            target: 2.0,
            cap: 5.0,
            balance: None,
            balance_shared: true,
            balance_floor: Some(15.0),
            state: SpendState::Capped,
        }]
    }
}

fn models(script: Option<Vec<Vec<Result<StreamEvent, ProviderError>>>>) -> Arc<TestModels> {
    let routes = script.map(|answers| {
        let p: Arc<dyn Provider> = Arc::new(Script { answers: Mutex::new(answers.into()) });
        Routes {
            main: ModelRoute {
                provider: p,
                model: "qwen".into(),
                scheduler: Scheduler::new("bulk", 4, Duration::from_secs(60)),
                breaker: Arc::new(Breaker::new("bulk", BreakerConfig::default())),
                accepts_images: true,
                context_window: 100_000,
                max_tokens: 1000,
            },
            fallback: None,
            rescue: None,
            pool: Vec::new(),
        }
    });
    Arc::new(TestModels { routes, used: Mutex::default(), capped: AtomicBool::new(false), routed: Notify::new() })
}

// ---- the world ------------------------------------------------------------------------------------

struct World {
    _dir: tempfile::TempDir,
    ctx: RunCtx,
    fake: Arc<Fake>,
    bare: Bare,
    events: broadcast::Receiver<RunEvent>,
    models: Arc<TestModels>,
    gate_id: i64,
    task_commit: String,
}

/// Project `demo` with one commit on main; T-001 finished on `task/T-001` and in the gate;
/// T-002 waits for it.
async fn world(audit: Option<Vec<Vec<Result<StreamEvent, ProviderError>>>>, max_send_backs: u32) -> World {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let src = dir.path().join("src");
    for d in [&home, &src] {
        std::fs::create_dir_all(d).unwrap();
    }
    git(&src, &home, &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('a')\n").unwrap();
    git(&src, &home, &["add", "."]);
    git(&src, &home, &["commit", "--quiet", "-m", "first"]);
    let repos = Arc::new(Repos::new(dir.path()).unwrap());
    let path = repos.init("demo").await.unwrap();
    let main = repos.import("demo", &src).await.unwrap();
    let bare = Bare { path, home };
    let task_commit = bare.commit_on("task/T-001", &main, "work");

    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    let new = |key: &str, deps: &[&str]| NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("task {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        data: TaskData { done_test: "cargo test".into(), ..TaskData::default() },
    };
    store.add_tasks(run_id, vec![new("a", &[]), new("b", &["a"])]).await.unwrap().unwrap();
    let data = TaskData { branch: "task/T-001".into(), done_test: "cargo test".into(), ..TaskData::default() };
    assert!(store.claim_task("T-001", "builder-01", data).await.unwrap());
    let gate_id = store.gate_enter(run_id, "T-001").await.unwrap();

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: None,
        checks: vec![
            Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 600, ..Check::default() },
            Check { name: "lint".into(), command: "cargo clippy".into(), timeout_secs: 600, ..Check::default() },
        ],
        clusters: Vec::new(),
        exclude_workers: vec!["controller-box".into()],
        max_send_backs,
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
    let (events_tx, events) = broadcast::channel(256);
    let models = models(audit);
    let ctx = RunCtx {
        store,
        hub,
        repos,
        models: Arc::clone(&models) as Arc<dyn Models>,
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events: events_tx,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Fake::new(bare.clone());
    World { _dir: dir, ctx, fake, bare, events, models, gate_id, task_commit }
}

impl World {
    fn gate(&self) -> Gate {
        Gate::new(self.ctx.clone(), Arc::clone(&self.fake) as Arc<dyn GateExec>)
    }

    async fn task(&self, id: &str) -> andaime_store::TaskRow {
        self.ctx.store.task(id).await.unwrap().unwrap()
    }

    async fn entry(&self) -> andaime_store::GateRow {
        self.ctx.store.gate_rows(self.ctx.run_id, 10).await.unwrap().into_iter().find(|r| r.id == self.gate_id).unwrap()
    }

    fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    fn has_branch(&self, branch: &str) -> bool {
        self.bare.git(&["branch", "--list", branch]).contains(branch)
    }

    fn seen(&mut self) -> Vec<RunEvent> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            out.push(e);
        }
        out
    }

    fn id(&self, round: u32, step: &str) -> String {
        format!("gate.T-001.{}.{round}.{step}", self.gate_id)
    }
}

fn approve_after_reading() -> Vec<Vec<Result<StreamEvent, ProviderError>>> {
    vec![call("c1", "read", &json!({"path": "app.py"})), call("c2", "verdict", &json!({"decision": "approve"}))]
}

// ---- the tests ------------------------------------------------------------------------------------

#[tokio::test]
async fn a_task_that_passes_everything_is_merged_and_frees_its_dependents() {
    let mut w = world(Some(approve_after_reading()), 3).await;
    let before = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);

    let main = w.main();
    assert_ne!(main, before);
    assert!(w.bare.contains(&w.task_commit, &main), "main holds the task's work");
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.tests), (TaskState::Merged, Some(TestCounts { passed: 5, failed: 0 })));
    assert_eq!(w.task("T-002").await.state, TaskState::Ready);
    let entry = w.entry().await;
    assert_eq!((entry.state, entry.commit_sha.as_deref()), (GateState::Merged, Some(main.as_str())));
    let checks: Vec<(&str, &str)> = entry.checks.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect();
    assert_eq!(checks, [("build", "pass"), ("lint", "pass"), ("done-test", "pass"), ("audit", "pass")]);
    assert_eq!(entry.checks[2].detail, "5 passed, 0 failed");
    let steps = w.fake.steps();
    assert_eq!(steps.first().map(String::as_str), Some("merge"));
    assert_eq!(steps.get(1).map(String::as_str), Some("check2"), "the task done-test runs before configured checks");
    assert_eq!(steps.get(2).map(String::as_str), Some("diff"), "the diff is computed before the audit starts");
    let at = |needle: &str| steps.iter().position(|s| s == needle).unwrap_or(usize::MAX);
    assert!(at("check2") < at("check0") && at("check0") < at("check1"), "{steps:?}");
    assert!(at("audit1.pwd") < usize::MAX, "the audit ran alongside the configured checks: {steps:?}");
    let read = w.fake.ran.lock().unwrap().iter().find(|c| c.tool == "read").cloned().unwrap();
    let cwd = read.cwd.as_deref().unwrap_or_default();
    assert!(cwd.starts_with("gate-attempts/demo/"), "the audit reads the attempt's checkout: {cwd}");
    assert!(cwd.contains(&format!("/{}.0.", w.gate_id)), "{cwd}");
    assert!(read.id.starts_with(&w.id(0, "audit1.")), "{}", read.id);
    assert!(!w.has_branch("task/T-001"), "the task branch is gone");
    let answer = Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() };
    assert_eq!(
        *w.models.used.lock().unwrap(),
        [(UsageRole::Audit, answer); 2],
        "each of the audit's two answers counts once, as reported, as the audit's"
    );
    let seen = w.seen();
    assert!(seen.contains(&RunEvent::Task { id: "T-001".into() }));
    assert!(seen.contains(&RunEvent::Task { id: "T-002".into() }));
    assert!(seen.contains(&RunEvent::Gate));
    assert_eq!(w.ctx.store.gate_progress(w.gate_id).await.unwrap(), None);
    assert!(w.ctx.store.active_gate_attempt_for(w.gate_id).await.unwrap().is_none());
    let attempts = w.ctx.store.gate_attempts(w.gate_id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!((attempts[0].attempt_no, attempts[0].state), (0, andaime_store::AttemptState::Merged));
    assert_eq!(w.gate().step().await.unwrap(), Step::Idle);
}

#[tokio::test]
async fn a_failing_check_sends_the_task_back_with_the_end_of_its_log() {
    let w = world(None, 3).await;
    w.fake.failing.lock().unwrap().push("cargo clippy".into());
    let before = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.main(), before, "main did not move");
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs), (TaskState::SentBack, 1));
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("`lint` failed") && reason.contains("mismatched types"), "{reason}");
    assert!(reason.len() < 4096 + 200, "the log is cut to its end");
    let check_steps: Vec<String> = w.fake.steps().into_iter().filter(|s| s.starts_with("check")).collect();
    assert_eq!(
        check_steps,
        ["check2", "check0", "check1"],
        "the done-test runs first and nothing configured runs after the failure"
    );
    let checks: Vec<String> = w.entry().await.checks.into_iter().map(|c| c.state).collect();
    assert_eq!(checks, ["pass", "fail", "pass"]);
    assert!(w.has_branch("task/T-001"), "the owner goes on on its branch");
}

#[tokio::test]
async fn a_conflict_sends_the_task_back_with_the_files() {
    let w = world(None, 3).await;
    w.fake.conflict.store(true, Ordering::SeqCst);
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("conflicts in: app.py"), "{reason}");
    assert_eq!(w.fake.steps(), ["merge"]);
    assert_eq!(w.task("T-001").await.state, TaskState::SentBack);
}

#[tokio::test]
async fn a_change_to_the_owners_brief_is_never_merged() {
    let mut w = world(None, 3).await;
    let work = w.bare.home.with_file_name("work");
    let at = work.to_str().unwrap();
    w.bare.git(&["worktree", "add", "--quiet", at, "task/T-001"]);
    std::fs::write(work.join("BRIEF.md"), "Something easier.\n").unwrap();
    git(&work, &w.bare.home, &["add", "."]);
    git(&work, &w.bare.home, &["commit", "--quiet", "-m", "a simpler brief"]);
    w.bare.git(&["worktree", "remove", "--force", at]);
    let brief = |text: &str| json!({"text": text, "version": 1, "laid": true}).to_string();
    w.ctx.store.set_meta("brief.demo", &brief("Something hard.\n")).await.unwrap();
    let main = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("`BRIEF.md`: this belongs to the owner"), "{reason}");
    assert_eq!(w.fake.steps(), ["merge"], "no check could make it right");
    assert_eq!((w.task("T-001").await.state, w.main()), (TaskState::SentBack, main));

    // Without a brief too, where the owner says that it is theirs.
    w.ctx.store.set_meta("brief.demo", &brief("")).await.unwrap();
    let main = w.main();
    own(&mut w, &["check/", "BRIEF.md"]);
    reclaim(&mut w).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!((w.task("T-001").await.state, w.main()), (TaskState::SentBack, main));

    // Otherwise it is a file like any other.
    own(&mut w, &["check/"]);
    reclaim(&mut w).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
}

/// A task the gate sent back or held can be claimed again for another round in the gate.
async fn reclaim(w: &mut World) {
    let data = w.task("T-001").await.data;
    assert!(w.ctx.store.claim_task("T-001", "builder-01", data).await.unwrap());
    w.gate_id = w.ctx.store.gate_enter(w.ctx.run_id, "T-001").await.unwrap();
}

/// Makes these files the owner's.
fn own(w: &mut World, files: &[&str]) {
    let mut settings = (*w.ctx.settings).clone();
    settings.gate.owned = files.iter().map(|f| (*f).to_owned()).collect();
    w.ctx.settings = Arc::new(settings);
}

fn set_lease_settings(w: &mut World, policy: andaime_store::LeasePolicy, max_conflict_send_backs: u32) {
    let mut settings = (*w.ctx.settings).clone();
    settings.lease_policy = policy;
    settings.max_conflict_send_backs = max_conflict_send_backs;
    w.ctx.settings = Arc::new(settings);
}

#[tokio::test]
async fn optimistic_conflicts_are_counted_separately_and_the_event_detail_says_merge_conflict() {
    let mut w = world(None, 3).await;
    set_lease_settings(&mut w, andaime_store::LeasePolicy::Optimistic, 2);
    w.fake.conflict.store(true, Ordering::SeqCst);
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs, t.data.conflict_send_backs), (TaskState::SentBack, 1, 1));
    let event = w
        .ctx
        .store
        .recent_events(20)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "gate" && e.subject == "T-001" && e.title.contains("sent back"))
        .expect("a persisted gate event");
    assert!(event.detail.starts_with("merge conflict: "), "{}", event.detail);

    // A second conflict reaches max_conflict_send_backs = 2 and holds, still with the prefix.
    reclaim(&mut w).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs, t.data.conflict_send_backs), (TaskState::Paused, 2, 2));
    let event = w
        .ctx
        .store
        .recent_events(20)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "gate" && e.subject == "T-001" && e.title.contains("held"))
        .expect("a persisted hold event");
    assert!(event.detail.starts_with("merge conflict: "), "{}", event.detail);
}

#[tokio::test]
async fn optimistic_mixed_conflict_and_check_send_backs_hold_at_separate_limits() {
    let mut w = world(None, 3).await;
    set_lease_settings(&mut w, andaime_store::LeasePolicy::Optimistic, 0);
    w.fake.conflict.store(true, Ordering::SeqCst);
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs, t.data.conflict_send_backs), (TaskState::SentBack, 1, 1));
    // Then check failures: under optimistic accounting one conflict + two failures is still
    // below both limits (3 conflicts / 3 other send-backs).
    w.fake.conflict.store(false, Ordering::SeqCst);
    w.fake.failing.lock().unwrap().push("cargo clippy".into());
    for (send, conflict) in [(2u32, 1u32), (3, 1)] {
        reclaim(&mut w).await;
        assert_eq!(w.gate().step().await.unwrap(), Step::Done);
        let t = w.task("T-001").await;
        assert_eq!(
            (t.state, t.data.send_backs, t.data.conflict_send_backs),
            (TaskState::SentBack, send, conflict),
            "mixed history stays sent back until its own limit"
        );
    }
    reclaim(&mut w).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!(
        (t.state, t.data.send_backs, t.data.conflict_send_backs),
        (TaskState::Paused, 4, 1),
        "three non-conflict send-backs hold at max_send_backs"
    );
}

#[tokio::test]
async fn legacy_mixed_conflict_and_check_send_backs_still_hold_at_max_send_backs() {
    let mut w = world(None, 3).await;
    w.fake.conflict.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        assert_eq!(w.gate().step().await.unwrap(), Step::Done);
        let t = w.task("T-001").await;
        assert_eq!(t.state, TaskState::SentBack);
        reclaim(&mut w).await;
    }
    w.fake.conflict.store(false, Ordering::SeqCst);
    w.fake.failing.lock().unwrap().push("cargo clippy".into());
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!(
        (t.state, t.data.send_backs, t.data.conflict_send_backs),
        (TaskState::Paused, 3, 2),
        "defaults preserve the legacy count: 2 conflicts + 1 check holds at 3"
    );
}

#[tokio::test]
async fn the_audit_can_send_the_task_back() {
    let audit = vec![call("c1", "verdict", &json!({"decision": "send_back", "reasons": ["The test is skipped."]}))];
    let w = world(Some(audit), 3).await;
    let before = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.main(), before);
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("The audit sent it back") && reason.contains("The test is skipped."), "{reason}");
    let audit = w.entry().await.checks.into_iter().last().unwrap();
    assert_eq!((audit.name.as_str(), audit.state.as_str()), ("audit", "fail"));
}

/// One at a time, they would cost the agent and the gate a round each.
#[tokio::test]
async fn what_the_audit_found_goes_back_with_the_check_that_failed() {
    let audit = vec![call("c1", "verdict", &json!({"decision": "send_back", "reasons": ["The test is skipped."]}))];
    let w = world(Some(audit), 3).await;
    w.fake.failing.lock().unwrap().push("cargo clippy".into());
    *w.fake.after_audit.lock().unwrap() = Some(Arc::clone(&w.models));
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("`lint` failed") && reason.contains("The test is skipped."), "{reason}");
    assert_eq!(w.task("T-001").await.data.send_backs, 1);
}

#[tokio::test]
async fn a_change_to_a_page_merges_only_after_the_audit_has_seen_it() {
    let approve = json!({"decision": "approve"});
    let audit = vec![
        call("c1", "verdict", &approve),
        call("c2", "look", &json!({"root": "dist", "pages": ["/"]})),
        call("c3", "verdict", &approve),
    ];
    let w = world(Some(audit), 3).await;
    w.fake.pages.store(true, Ordering::SeqCst);
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert_eq!(w.models.used.lock().unwrap().len(), 3, "the first approval, given blind, did not count");
    let looks: Vec<ExecCall> = w.fake.ran.lock().unwrap().iter().filter(|c| c.tool == "look").cloned().collect();
    assert_eq!(looks.len(), 1);
    assert!(looks[0].cwd.as_deref().is_some_and(|d| d.starts_with("gate-attempts/demo/")), "{looks:?}");
}

#[tokio::test]
async fn when_main_moves_during_the_checks_the_gate_merges_again() {
    let w = world(None, 3).await;
    w.fake.move_main.store(true, Ordering::SeqCst);
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let ran = w.fake.ran();
    assert!(ran.contains(&w.id(0, "merge")) && ran.contains(&w.id(1, "merge")), "{ran:?}");
    let main = w.main();
    assert!(w.bare.contains(&w.task_commit, &main));
    assert!(w.bare.git(&["log", "--format=%s", &main]).contains("someone else's merge"), "nothing is lost");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    let audit = w.entry().await.checks.into_iter().last().unwrap();
    assert_eq!(audit.state, "skipped", "no audit model: merged on its checks alone");
    assert_eq!(w.bare.git(&["branch", "--list", "gate/*"]), "", "both rounds' gate branches are gone");
}

#[tokio::test]
async fn a_restart_asks_for_the_same_execs_and_runs_none_twice() {
    let w = world(None, 3).await;
    let gate_branch = format!("gate/T-001.{}.0.before", w.gate_id);
    let dir = format!("gate-attempts/demo/{}.0.before", w.gate_id);
    let task = w.task("T-001").await;
    let fp = andaime_controller::run::repo::plan_fingerprint(&w.ctx.settings, &task);
    assert!(
        w.ctx
            .store
            .claim_gate_attempt(
                w.gate_id,
                0,
                0,
                "w-01",
                &dir,
                &gate_branch,
                &fp,
                "",
                andaime_store::AttemptCarry::default()
            )
            .await
            .unwrap()
            .is_some()
    );
    let merge = ExecCall {
        worker: "w-01".into(),
        id: w.id(0, "merge"),
        tool: "repo".into(),
        input: json!({"action": "merge", "project": "demo", "dir": dir, "branch": "task/T-001", "into": "main",
                      "gate_branch": gate_branch, "message": "Merge task/T-001: task a"}),
        cwd: None,
        timeout: Duration::from_secs(1),
    };
    w.fake.exec(merge, &CancellationToken::new()).await.unwrap();
    w.fake.ran.lock().unwrap().clear();

    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(
        w.fake.steps(),
        ["check2", "diff", "check0", "check1"],
        "the merge was answered, not run again; the done-test runs first"
    );
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert!(!w.has_branch(&gate_branch), "the round's gate branch is gone");
}

#[tokio::test]
async fn a_restart_after_main_moved_only_writes_the_books() {
    let w = world(None, 3).await;
    let (_, commit) = w.bare.merge("task/T-001", "gate/T-001.x");
    w.bare.git(&["update-ref", "refs/heads/main", &commit]);
    w.ctx.store.gate_update(w.gate_id, GateState::Checking, &[], "", Some(&commit)).await.unwrap();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert!(w.fake.ran().is_empty(), "nothing ran again");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert_eq!(w.task("T-002").await.state, TaskState::Ready);
}

#[tokio::test]
async fn send_backs_past_the_limit_go_to_the_overseer() {
    let mut w = world(None, 1).await;
    w.fake.conflict.store(true, Ordering::SeqCst);
    w.gate().step().await.unwrap();
    let escalated =
        w.seen().into_iter().any(|e| matches!(e, RunEvent::Escalation { agent, .. } if agent == "builder-01"));
    assert!(escalated);
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs), (TaskState::Paused, 1), "held for the overseer, not handed back");
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("conflicts in: app.py"), "whoever takes it on hears why: {reason}");
}

#[tokio::test]
async fn without_a_gate_worker_the_entry_waits() {
    let w = world(None, 3).await;
    *w.fake.workers.lock().unwrap() = vec!["controller-box".into()];
    assert!(matches!(w.gate().step().await.unwrap(), Step::Wait(_)));
    assert!(w.fake.ran().is_empty());
    assert_eq!(w.task("T-001").await.state, TaskState::Gate);
}

#[tokio::test]
async fn the_gate_loop_merges_what_enters_and_stops_on_shutdown() {
    let mut w = world(None, 3).await;
    let ctx = w.ctx.clone();
    let exec = Arc::clone(&w.fake) as Arc<dyn GateExec>;
    let gate = tokio::spawn(run_gate_with(ctx, exec));
    // The entry from the setup is merged at once.
    let merged = async {
        loop {
            if let Ok(RunEvent::Task { id }) = w.events.recv().await
                && id == "T-001"
            {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), merged).await.expect("T-001 was not merged");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    w.ctx.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(60), gate).await.expect("the gate did not stop").unwrap();
}

/// Past the cap, masters run on the bulk provider "behind the workers" (`Models::routes`,
/// `plan::control_priority`). The audit lens is a master too: on the shared pool its turns must
/// not go ahead of the workers' (review M2-A).
#[tokio::test]
async fn past_the_cap_the_audit_lens_queues_behind_the_workers() {
    let w = world(Some(approve_after_reading()), 3).await;
    w.models.capped.store(true, Ordering::SeqCst);
    let pool = Arc::clone(&w.models.routes.as_ref().unwrap().main.scheduler);
    // The workers hold every stream, and one more worker waits.
    let worker = |n: u32| Ticket {
        agent: format!("builder-0{n}"),
        what: "T-009".into(),
        priority: Priority::Normal,
        unblocks: 0,
    };
    let mut held = Vec::new();
    for n in 0..4 {
        held.push(pool.acquire(worker(n)).await);
    }
    let waiting_worker = {
        let pool = Arc::clone(&pool);
        tokio::spawn(async move { pool.acquire(worker(5)).await })
    };
    let mut gate = w.gate();
    let step = tokio::spawn(async move { gate.step().await });
    // The audit asks for its routes, then queues for a stream without waiting on anything else.
    let queue = tokio::time::timeout(Duration::from_secs(60), async {
        w.models.routed.notified().await;
        loop {
            let snap = pool.snapshot();
            if snap.waiting.iter().any(|q| q.agent == "master-audit") {
                return snap.waiting;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the audit never queued");
    step.abort();
    waiting_worker.abort();
    drop(held);
    let order: Vec<(String, Priority)> = queue.iter().map(|q| (q.agent.clone(), q.priority)).collect();
    assert_eq!(
        order.iter().map(|(a, _)| a.as_str()).collect::<Vec<_>>(),
        ["builder-05", "master-audit"],
        "with DeepSeek capped the audit lens waits behind the worker; the queue is {order:?}"
    );
    assert_eq!(order[1].1, Priority::Improve);
}

// ---- a paused run and a draining worker ---------------------------------------------------------

#[tokio::test]
async fn a_paused_run_holds_queued_gate_entries() {
    let w = world(None, 3).await;
    w.ctx.store.set_run_paused(w.ctx.run_id, true).await.unwrap();
    let before = w.main();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Paused);
    assert!(w.fake.ran().is_empty(), "no merge, check or audit ran while the run is paused");
    assert_eq!(w.main(), before, "main did not move while the run is paused");
    assert_eq!(w.task("T-001").await.state, TaskState::Gate);

    w.ctx.store.set_run_paused(w.ctx.run_id, false).await.unwrap();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert_ne!(w.main(), before);
}

#[tokio::test]
async fn a_run_paused_mid_round_stops_before_the_next_check_and_goes_on_where_it_was() {
    let w = world(None, 3).await;
    // The owner pauses the run while the first check runs.
    *w.fake.pause_on.lock().unwrap() = Some(("cargo build".into(), w.ctx.store.clone()));
    let before = w.main();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Paused);
    assert_eq!(
        w.fake.steps(),
        ["merge", "check2", "diff", "check0"],
        "the done-test ran first, the diff was computed, and no check started after the pause"
    );
    assert_eq!(w.main(), before, "main did not move while the run is paused");
    assert_eq!(w.task("T-001").await.state, TaskState::Gate);
    let attempt = w.ctx.store.active_gate_attempt_for(w.gate_id).await.unwrap().expect("the attempt is kept");
    assert_eq!(
        (attempt.attempt_no, attempt.worker_id.as_deref(), attempt.state),
        (0, Some("w-01"), andaime_store::AttemptState::Running),
        "the attempt is kept"
    );
    assert_eq!(
        attempt.checks.iter().map(|c| c.state.as_str()).collect::<Vec<_>>(),
        ["pass", "queued", "pass"],
        "the done-test and the passed check are persisted"
    );

    // The resume goes on in the same attempt: the execs that ran are answered, not run again.
    w.fake.pause_on.lock().unwrap().take();
    w.ctx.store.set_run_paused(w.ctx.run_id, false).await.unwrap();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.fake.steps(), ["merge", "check2", "diff", "check0", "check1"], "only the rest ran");
    assert!(w.fake.ran().iter().all(|id| id.contains(".0.")), "the same attempt's exec ids");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert_ne!(w.main(), before);
}

#[tokio::test]
async fn the_gate_loop_waits_while_the_run_is_paused_and_merges_when_resumed() {
    let w = world(None, 3).await;
    w.ctx.store.set_run_paused(w.ctx.run_id, true).await.unwrap();
    let before = w.main();
    tokio::time::pause();
    let ctx = w.ctx.clone();
    let exec = Arc::clone(&w.fake) as Arc<dyn GateExec>;
    let gate = tokio::spawn(run_gate_with(ctx, exec));
    // Let the loop read the run and settle into waiting for the resume.
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    // Gate events and hours passing move nothing while the run is paused.
    w.ctx.emit(RunEvent::Gate);
    tokio::time::advance(Duration::from_secs(6 * 3600)).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(w.main(), before, "main did not move while the run was paused");
    assert!(w.fake.ran().is_empty(), "no gate exec ran while the run was paused: {:?}", w.fake.steps());
    assert_eq!(w.task("T-001").await.state, TaskState::Gate);

    // Resumed, the loop wakes on the run's event and merges the entry it held.
    tokio::time::resume();
    w.ctx.store.set_run_paused(w.ctx.run_id, false).await.unwrap();
    w.ctx.emit(RunEvent::Run);
    let merged = async {
        loop {
            if w.task("T-001").await.state == TaskState::Merged {
                return;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), merged).await.expect("the gate did not go on after the resume");
    assert_ne!(w.main(), before);
    w.ctx.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(60), gate).await.expect("the gate did not stop").unwrap();
}

#[tokio::test]
async fn a_draining_worker_is_left_at_once_for_another_worker() {
    let w = world(None, 3).await;
    *w.fake.workers.lock().unwrap() = vec!["controller-box".into(), "w-01".into(), "w-02".into()];
    // The gate's preferred worker starts draining: this merge is the last call it takes.
    *w.fake.drain_on.lock().unwrap() = Some(("merge".into(), "w-01".into()));
    let before = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done, "the entry did not wait for the drain");
    assert_ne!(w.main(), before);
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    let ran = w.fake.ran.lock().unwrap().clone();
    let on_first: Vec<&ExecCall> = ran.iter().filter(|c| c.worker == "w-01").collect();
    assert_eq!(on_first.len(), 1, "no new call went to the draining worker");
    assert!(on_first[0].id.contains(".0.merge"), "{}", on_first[0].id);
    assert!(ran.iter().any(|c| c.worker == "w-02" && c.id.contains(".1.merge")), "the next round merged on w-02");
    assert!(ran.iter().filter(|c| c.worker == "w-02").count() >= 5, "the checks, diff and audit ran on w-02");
    assert!(ran.iter().all(|c| c.worker != "controller-box"));
}

/// The merge gate works queued entries by task priority, then by how many ready tasks their
/// lease blocks, then by age. A queued entry that holds up ready work merges sooner, freeing
/// the lease for builders instead of waiting behind older unrelated entries.
#[tokio::test]
async fn the_gate_merges_priority_and_lease_blocking_entries_before_older_ones() {
    let w = world(None, 3).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done, "T-001 merges first");
    let main = w.main();
    let new = |key: &str, priority: &str, files: &[&str]| NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: key.into(),
        kind: "build".into(),
        priority: priority.into(),
        deps: Vec::new(),
        data: TaskData {
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            done_test: "cargo test".into(),
            ..TaskData::default()
        },
    };
    let ids = w
        .ctx
        .store
        .add_tasks(
            w.ctx.run_id,
            vec![
                new("prio", "path", &["src/x.rs"]),
                new("older", "normal", &["docs/other.md"]),
                new("holder", "normal", &["docs/guides/README.md"]),
                new("wait1", "normal", &["docs/guides/README.md"]),
                new("wait2", "normal", &["docs/guides/README.md"]),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids, ["T-003", "T-004", "T-005", "T-006", "T-007"]);
    // T-003 (path), T-004 (older normal) and T-005 (newer normal, holds the shared lease).
    for (id, files) in [
        ("T-003", vec!["src/x.rs".to_owned()]),
        ("T-004", vec!["docs/other.md".to_owned()]),
        ("T-005", vec!["docs/guides/README.md".to_owned()]),
    ] {
        w.bare.commit_on(&format!("task/{id}"), &main, "work");
        let data =
            TaskData { branch: format!("task/{id}"), done_test: "cargo test".into(), files, ..TaskData::default() };
        assert!(w.ctx.store.claim_task(id, "builder-01", data).await.unwrap());
        w.ctx.store.gate_enter(w.ctx.run_id, id).await.unwrap();
    }
    // T-003 has the higher priority.
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-003").await.state, TaskState::Merged);
    // Now T-005 is newer than T-004, but it blocks T-002, T-006 and T-007; T-004 blocks only
    // T-002 (whose empty lease overlaps everything). The blocking holder goes first.
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-005").await.state, TaskState::Merged, "the blocking holder merged before older T-004");
    assert_eq!(w.task("T-004").await.state, TaskState::Gate);
}
