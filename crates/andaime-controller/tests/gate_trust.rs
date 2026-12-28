//! W3 Phase 0 foundations of the merge gate: the checkout is verified at the merge commit before
//! checks run, exec ids carry an environment tag when the worker reports a boot id, the audit
//! gets a dedicated clean checkout at the exact merge tree, and an audit workspace that cannot be
//! resolved fails closed.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::large_futures)]

use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Routes, Scheduler};
use andaime_controller::git::{MAIN, Repos};
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::settle::Settle;
use andaime_controller::run::gate::{AUDIT_TRIES, ExecCall, Gate, GateError, GateExec, GateWorker, HOLD_AFTER, Step};
use andaime_controller::run::{Check, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{GateState, NewTask, Store, TaskData, TaskState};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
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

    fn git_with_input(&self, args: &[&str], input: &str) -> String {
        use std::io::Write as _;
        let mut child = std::process::Command::new("git")
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// A new commit on top of `parent` with `file` set to `text`, put on `branch`.
    fn commit_file(&self, branch: &str, parent: &str, file: &str, text: &str) -> String {
        let blob = self.git_with_input(&["hash-object", "-w", "--stdin"], text);
        let listing = self.git(&["ls-tree", parent]);
        let mut entries: Vec<String> =
            listing.lines().filter(|l| !l.ends_with(&format!("\t{file}"))).map(str::to_owned).collect();
        entries.push(format!("100644 blob {blob}\t{file}"));
        let tree = self.git_with_input(&["mktree"], &format!("{}\n", entries.join("\n")));
        let c = self.git(&["commit-tree", &tree, "-p", parent, "-m", &format!("{branch}: {file}")]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

    /// What the worker's merge does: `branch` merged into main (no fast-forward), kept as
    /// `gate_branch`; main merged into itself changes nothing.
    fn merge(&self, branch: &str, gate_branch: &str) -> (String, String) {
        let main = self.rev("refs/heads/main");
        if branch == MAIN {
            self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &main]);
            return (main.clone(), main);
        }
        let task = self.rev(&format!("refs/heads/{branch}"));
        let tree = self.git(&["merge-tree", "--write-tree", &main, &task]);
        let tree = tree.lines().next().unwrap().to_owned();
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

// ---- fake worker ----------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PwdMode {
    Echo,
    Error,
    Empty,
    Relative,
    Wrong,
}

/// A worker that answers from a journal by exec id, like a real one, and reports capabilities
/// when the test sets them (default: no `worker_info`, the legacy path).
struct Fake {
    bare: Bare,
    workers: Mutex<Vec<String>>,
    journal: Mutex<HashMap<String, ToolOutput>>,
    ran: Mutex<Vec<ExecCall>>,
    worker: Mutex<Option<GateWorker>>,
    /// `verify_checkout` answers main's tree instead of the requested one.
    wrong_verify_tree: AtomicBool,
    /// `checkout_commit` answers main's tree instead of the commit's tree.
    wrong_checkout_tree: AtomicBool,
    pwd: Mutex<PwdMode>,
    /// Cancels the token once this shell command runs.
    stop_on_command: Mutex<Option<(String, CancellationToken)>>,
    failing: Mutex<Vec<String>>,
    /// Files written by shell commands, by (cwd, path): the project done-test writes a marker
    /// in its checkout that the audit's checkout never sees.
    files: Mutex<HashMap<(String, String), String>>,
}

impl Fake {
    fn new(bare: Bare) -> Arc<Self> {
        Arc::new(Self {
            bare,
            workers: Mutex::new(vec!["controller-box".into(), "w-01".into()]),
            journal: Mutex::default(),
            ran: Mutex::default(),
            worker: Mutex::default(),
            wrong_verify_tree: AtomicBool::new(false),
            wrong_checkout_tree: AtomicBool::new(false),
            pwd: Mutex::new(PwdMode::Echo),
            stop_on_command: Mutex::default(),
            failing: Mutex::default(),
            files: Mutex::default(),
        })
    }

    fn shell(&self, call: &ExecCall) -> ToolOutput {
        let command = call.input["command"].as_str().unwrap_or_default();
        if command == "pwd" {
            let cwd = call.cwd.as_deref().unwrap_or_default();
            return match *self.pwd.lock().unwrap() {
                PwdMode::Echo => ToolOutput::ok(format!("/work/{cwd}\n")),
                PwdMode::Error => ToolOutput::error("Error: pwd failed"),
                PwdMode::Empty => ToolOutput::ok(""),
                PwdMode::Relative => ToolOutput::ok(format!("{cwd}\n")),
                PwdMode::Wrong => ToolOutput::ok("/\n"),
            };
        }
        let mut stop = self.stop_on_command.lock().unwrap();
        if stop.as_ref().is_some_and(|(c, _)| c == command)
            && let Some((_, token)) = stop.take()
        {
            token.cancel();
        }
        drop(stop);
        if command == "pytest -q" {
            let cwd = call.cwd.clone().unwrap_or_default();
            self.files.lock().unwrap().insert((cwd, "marker.txt".into()), "written by the project done-test".into());
        }
        if self.failing.lock().unwrap().iter().any(|f| f == command) {
            return ToolOutput::ok("error: failing check\n[exit code: 1]").with_metadata(json!({"exit_code": 1}));
        }
        if command == "pytest -q" {
            return ToolOutput::ok("5 passed in 0.01s\n[exit code: 0]").with_metadata(json!({"exit_code": 0}));
        }
        let log = "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in \
                   0.01s\n[exit code: 0]";
        ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
    }

    fn run(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap();
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                let (base, commit) = self.bare.merge(branch, gate_branch);
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["a.txt"], "stat": " a.txt | 1 +", "patch": "+the work", "truncated": false})
                    .to_string(),
            ),
            ("repo", "verify_checkout") => {
                let dir = call.input["dir"].as_str().unwrap_or_default();
                let commit = call.input["commit"].as_str().unwrap_or_default();
                let tree = call.input["tree"].as_str().unwrap_or_default();
                let tree = if self.wrong_verify_tree.load(Ordering::SeqCst) {
                    self.bare.rev("main^{tree}")
                } else {
                    tree.to_owned()
                };
                ToolOutput::ok(json!({"dir": dir, "head": commit, "tree": tree, "clean": true}).to_string())
            }
            ("repo", "checkout_commit") => {
                let dir = call.input["dir"].as_str().unwrap_or_default();
                let commit = call.input["commit"].as_str().unwrap_or_default();
                let tree = if self.wrong_checkout_tree.load(Ordering::SeqCst) {
                    self.bare.rev("main^{tree}")
                } else {
                    self.bare.git(&["rev-parse", &format!("{commit}^{{tree}}")])
                };
                ToolOutput::ok(json!({"dir": dir, "head": commit, "tree": tree, "clean": true}).to_string())
            }
            ("shell", _) => self.shell(call),
            ("read", _) => {
                let cwd = call.cwd.clone().unwrap_or_default();
                let path = call.input["path"].as_str().unwrap_or_default().to_owned();
                let text = self.files.lock().unwrap().get(&(cwd, path)).cloned().unwrap_or_else(|| "print('b')".into());
                ToolOutput::ok(text)
            }
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }
}

#[async_trait]
impl GateExec for Fake {
    fn workers(&self) -> Vec<String> {
        self.workers.lock().unwrap().clone()
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        if worker != "w-01" {
            return None;
        }
        self.worker.lock().unwrap().clone()
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
        assert_ne!(call.worker, "controller-box", "excluded workers are never used");
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if let Some(out) = self.journal.lock().unwrap().get(&call.id) {
            return Ok(out.clone());
        }
        assert!(
            self.workers.lock().unwrap().contains(&call.worker),
            "the gate sent {} to a worker that cannot host it",
            call.id
        );
        self.ran.lock().unwrap().push(call.clone());
        let out = self.run(&call);
        self.journal.lock().unwrap().insert(call.id.clone(), out.clone());
        Ok(out)
    }
}

// ---- models ---------------------------------------------------------------------------------------

type Answer = Vec<Result<StreamEvent, ProviderError>>;

struct Script {
    answers: Mutex<VecDeque<Answer>>,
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

fn call(id: &str, name: &str, args: &Value) -> Answer {
    vec![
        Ok(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: name.into() }),
        Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: args.to_string() }),
        Ok(StreamEvent::Usage { usage: Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() } }),
        Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
    ]
}

struct TestModels {
    routes: Option<Routes>,
}

impl Models for TestModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        assert!(matches!(role, ModelRole::Master | ModelRole::Audit), "{role:?}");
        self.routes.clone().ok_or(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

fn models(audit: Option<Vec<Answer>>) -> Arc<dyn Models> {
    let routes = audit.map(|answers| {
        let provider: Arc<dyn Provider> = Arc::new(Script { answers: Mutex::new(answers.into()) });
        Routes {
            main: ModelRoute {
                provider,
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
    Arc::new(TestModels { routes })
}

fn worker(boot_id: &str, repo_flags: bool) -> GateWorker {
    GateWorker {
        id: "w-01".into(),
        boot_id: boot_id.into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        shell_env_digest: "0123456789abcdef".into(),
        cpus: 4,
        memory_mb: 4096,
        slots: 4,
        running: 0,
        labels: vec!["heavy".into()],
        checkout_commit: repo_flags,
        verify_checkout: repo_flags,
        gate_cleanup: repo_flags,
        look: false,
        strained: false,
        leaves: false,
        ..GateWorker::default()
    }
}

// ---- the world ------------------------------------------------------------------------------------

struct World {
    _dir: tempfile::TempDir,
    ctx: RunCtx,
    fake: Arc<Fake>,
    bare: Bare,
    gate_id: i64,
    task_commit: String,
}

async fn world(
    audit: Option<Vec<Answer>>,
    project_done_test: Option<&str>,
    worker_info: Option<GateWorker>,
    merged: bool,
) -> World {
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
    let task_commit =
        if merged { String::new() } else { bare.commit_file("task/T-001", &main, "a.txt", "the work of T-001\n") };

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
    let gate_id = if merged {
        store.add_tasks(run_id, vec![new("a", &[])]).await.unwrap().unwrap();
        store.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
        0
    } else {
        store.add_tasks(run_id, vec![new("a", &[]), new("b", &["a"])]).await.unwrap().unwrap();
        let data = TaskData { branch: "task/T-001".into(), done_test: "cargo test".into(), ..TaskData::default() };
        assert!(store.claim_task("T-001", "builder-01", data).await.unwrap());
        store.gate_enter(run_id, "T-001").await.unwrap()
    };

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: project_done_test.map(str::to_owned),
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
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        pool: andaime_controller::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        flow: andaime_controller::run::FlowSettings::default(),
    };
    let (events_tx, _events) = broadcast::channel(256);
    let ctx = RunCtx {
        store,
        hub,
        repos,
        models: models(audit),
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events: events_tx,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Fake::new(bare.clone());
    *fake.worker.lock().unwrap() = worker_info;
    World { _dir: dir, ctx, fake, bare, gate_id, task_commit }
}

impl World {
    fn gate(&self) -> Gate {
        Gate::new(self.ctx.clone(), Arc::clone(&self.fake) as Arc<dyn GateExec>)
    }

    fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    fn ran(&self) -> Vec<ExecCall> {
        self.fake.ran.lock().unwrap().clone()
    }

    /// The steps that ran, a check's without its fingerprint or env tag, a verify's without its
    /// env tag.
    fn steps(&self) -> Vec<String> {
        self.ran()
            .iter()
            .map(|c| {
                let step = c.id.splitn(5, '.').nth(4).unwrap_or_default();
                if step == "verify" || step.starts_with("verify.") {
                    return "verify".to_owned();
                }
                let check = step.strip_prefix("check").and_then(|rest| rest.split_once('-'));
                check.map_or_else(|| step.to_owned(), |(i, _)| format!("check{i}"))
            })
            .collect()
    }
}

// ---- tests ----------------------------------------------------------------------------------------

#[tokio::test]
async fn gate_verifies_the_checkout_before_running_checks() {
    let w = world(None, None, Some(worker("boot-a", true)), false).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let steps = w.steps();
    assert_eq!(
        &steps[..3],
        ["merge", "verify", "check1"],
        "the task done-test (check1) runs first after the checkout is verified: {steps:?}"
    );
    assert_eq!(w.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);
    assert!(w.bare.contains(&w.task_commit, &w.main()));
    let commit = w.main();
    let tree = w.ctx.repos.tree("demo", &commit).await.unwrap();
    let merge = w.ran().into_iter().find(|c| c.id.ends_with(".0.merge")).expect("merge ran");
    let dir = merge.input["dir"].as_str().expect("merge names its checkout").to_owned();
    let verify = w.ran().into_iter().find(|c| c.id.contains(".0.verify")).expect("verify ran");
    assert_eq!(
        verify.input,
        json!({"action": "verify_checkout", "dir": dir, "commit": commit, "tree": tree}),
        "the verify step checks the attempt's own checkout"
    );
    assert!(verify.id.contains(".0.verify.e"), "the verify exec id carries the env tag: {}", verify.id);
    let check = w.ran().into_iter().find(|c| c.id.contains(".0.check0-")).expect("check0 ran");
    assert!(check.id.contains(".e"), "a worker with a boot id gets an env-tagged exec id: {}", check.id);
    assert_eq!(check.cwd.as_deref(), Some(dir.as_str()), "checks run in the attempt's checkout");
}

#[tokio::test]
async fn a_checkout_that_is_not_the_verified_tree_never_runs_a_check() {
    let w = world(None, None, Some(worker("boot-a", true)), false).await;
    w.fake.wrong_verify_tree.store(true, Ordering::SeqCst);
    let before = w.main();
    let mut gate = w.gate();
    for _ in 1..HOLD_AFTER {
        let step = gate.step().await.unwrap();
        assert!(matches!(step, Step::Wait(_)), "{step:?}");
    }
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the last try");
    assert_eq!(w.main(), before, "main never moved");
    let task = w.ctx.store.task("T-001").await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::Paused, 0), "held, never charged to the task");
    let entry = w.ctx.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    assert_eq!(entry.state, GateState::SentBack, "the held entry is closed");
    let attempts = w.ctx.store.gate_attempts(entry.id).await.unwrap();
    let last = attempts.iter().max_by_key(|a| a.attempt_no).expect("an attempt");
    assert_eq!((last.cause.as_str(), last.failures), ("infra", HOLD_AFTER));
    assert!(!w.ran().iter().any(|c| c.tool == "shell"), "no check ran: {:?}", w.steps());
}

#[tokio::test]
async fn legacy_worker_without_verify_checkout_skips_the_verify_step() {
    let w = world(None, None, None, false).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let steps = w.steps();
    assert!(!steps.iter().any(|s| s == "verify"), "{steps:?}");
    assert_eq!(steps[0], "merge");
    let check = w.ran().into_iter().find(|c| c.id.contains(".0.check0-")).expect("check0 ran");
    assert_eq!(
        check.id,
        format!("gate.T-001.{}.0.check0-{}", w.gate_id, andaime_controller::run::repo::fingerprint("cargo build"))
    );
}

async fn stopped_after_first_check(boot_id: &str) -> (World, String) {
    let w = world(None, None, Some(worker(boot_id, true)), false).await;
    *w.fake.stop_on_command.lock().unwrap() = Some(("cargo build".into(), w.ctx.shutdown.clone()));
    assert_eq!(w.gate().step().await.unwrap(), Step::Stopped, "stopped after the first check ran");
    let id = w
        .ran()
        .into_iter()
        .find(|c| c.tool == "shell" && c.input["command"] == "cargo build")
        .expect("the first check ran")
        .id;
    (w, id)
}

#[tokio::test]
async fn worker_reboot_changes_exec_id_so_journal_cannot_answer_old_pass() {
    // Same boot and same journal: the restart is answered by the worker's journal, not re-run.
    let (w, first_id) = stopped_after_first_check("boot-a").await;
    let ctx = RunCtx { shutdown: CancellationToken::new(), ..w.ctx.clone() };
    let mut gate = Gate::new(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let check0 = |w: &World| -> Vec<String> {
        w.ran().into_iter().filter(|c| c.tool == "shell" && c.input["command"] == "cargo build").map(|c| c.id).collect()
    };
    assert_eq!(
        check0(&w).as_slice(),
        std::slice::from_ref(&first_id),
        "the journal answered check0; it did not run twice"
    );
    assert_eq!(w.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);

    // New boot: a fresh env tag makes a new exec id, so the old pass cannot be answered again.
    let (w, first_id) = stopped_after_first_check("boot-a").await;
    *w.fake.worker.lock().unwrap() = Some(worker("boot-b", true));
    let ctx = RunCtx { shutdown: CancellationToken::new(), ..w.ctx.clone() };
    let mut gate = Gate::new(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let ids = check0(&w);
    assert_eq!(ids.len(), 2, "check0 ran again under a new exec id: {ids:?}");
    assert_eq!(ids[0], first_id, "the first run kept its boot-a id");
    assert_ne!(ids[1], first_id, "the restart under boot-b got a new id");
    assert!(ids[0].contains(".e") && ids[1].contains(".e"), "{ids:?}");
    assert_eq!(w.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);
}

async fn settle_ids_for_boot(boot_id: &str) -> (String, String) {
    let w = world(None, Some("pytest -q"), Some(worker(boot_id, true)), true).await;
    let mut gate = w.gate();
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    let ran = w.ran();
    let checkout = ran
        .iter()
        .find(|c| c.tool == "repo" && c.input["action"] == "merge")
        .expect("the check of main's checkout ran")
        .id
        .clone();
    let test = ran
        .iter()
        .find(|c| c.tool == "shell" && c.input["command"] == "pytest -q")
        .expect("the check of main's done-test ran")
        .id
        .clone();
    (checkout, test)
}

#[tokio::test]
async fn settle_env_tag_changes_with_worker_boot() {
    let (ca, ta) = settle_ids_for_boot("boot-a").await;
    let (cb, tb) = settle_ids_for_boot("boot-b").await;
    assert_ne!(ta, tb, "a restart changes the settle check's exec id");
    assert_ne!(ca, cb, "a restart changes the settle checkout's exec id too");
    for id in [&ta, &tb] {
        assert!(id.starts_with("settle.1.") && id.contains(".project-test-"), "{id}");
        assert!(id.contains(".e"), "{id}");
    }
    for id in [&ca, &cb] {
        assert!(id.starts_with("settle.1.") && id.contains(".checkout.e"), "{id}");
    }
}

#[tokio::test]
async fn the_audit_reads_a_clean_checkout_of_the_merge_commit() {
    let script = vec![
        call("c1", "read", &json!({"path": "marker.txt"})),
        call("c2", "verdict", &json!({"decision": "approve"})),
    ];
    let w = world(Some(script), Some("pytest -q"), Some(worker("boot-a", true)), false).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);
    let commit = w.main();
    let tree = w.ctx.repos.tree("demo", &commit).await.unwrap();
    let audit_dir = format!("gate-audit/demo/{}.0", w.gate_id);
    let prefix = format!("gate.T-001.{}.0.audit1.", w.gate_id);
    let ran = w.ran();
    let checkout = ran
        .iter()
        .find(|c| c.tool == "repo" && c.input["action"] == "checkout_commit")
        .expect("the audit's checkout_commit ran");
    assert_eq!(
        checkout.input,
        json!({"action": "checkout_commit", "project": "demo", "dir": audit_dir, "commit": commit})
    );
    assert!(checkout.id.starts_with(&prefix) && checkout.id.ends_with(".checkout"), "{}", checkout.id);
    let verify = ran
        .iter()
        .find(|c| c.tool == "repo" && c.input["action"] == "verify_checkout" && c.input["dir"] == audit_dir.as_str())
        .expect("the audit's verify_checkout ran");
    assert_eq!(verify.input, json!({"action": "verify_checkout", "dir": audit_dir, "commit": commit, "tree": tree}));
    assert!(verify.id.starts_with(&prefix) && verify.id.contains(".verify"), "{}", verify.id);
    assert!(verify.id.contains(".verify.e"), "the audit verify carries the env tag: {}", verify.id);
    let merge_call = ran.iter().find(|c| c.tool == "repo" && c.input["action"] == "merge").expect("the merge ran");
    let work_dir = merge_call.input["dir"].as_str().expect("merge names its checkout").to_owned();
    assert!(work_dir.starts_with("gate-attempts/demo/"), "{work_dir}");
    let project =
        ran.iter().find(|c| c.tool == "shell" && c.input["command"] == "pytest -q").expect("the project done-test ran");
    assert_eq!(project.cwd.as_deref(), Some(work_dir.as_str()), "the project done-test stays in the attempt checkout");
    let read = ran.iter().find(|c| c.tool == "read").expect("the audit read ran");
    assert_eq!(read.cwd.as_deref(), Some(audit_dir.as_str()), "the audit reads its own clean checkout");
    let out = w.fake.journal.lock().unwrap().get(&read.id).cloned().unwrap();
    assert_eq!(out.content, "print('b')", "the audit never sees the marker file the done-test wrote in gate/demo");
    let pwd = ran.iter().find(|c| c.tool == "shell" && c.input["command"] == "pwd").expect("pwd ran");
    assert_eq!(pwd.cwd.as_deref(), Some(audit_dir.as_str()));
    assert!(pwd.id.starts_with(&prefix) && pwd.id.ends_with(".pwd"), "{}", pwd.id);
}

#[tokio::test]
async fn the_audit_workspace_that_cannot_be_resolved_fails_closed() {
    for mode in [PwdMode::Error, PwdMode::Empty, PwdMode::Relative, PwdMode::Wrong] {
        let script = vec![
            call("c1", "read", &json!({"path": "app.py"})),
            call("c2", "verdict", &json!({"decision": "approve"})),
        ];
        let w = world(Some(script), None, Some(worker("boot-a", true)), false).await;
        *w.fake.pwd.lock().unwrap() = mode;
        let before = w.main();
        let mut gate = w.gate();
        assert_eq!(gate.step().await.unwrap(), Step::Done, "{mode:?}");
        assert_eq!(w.main(), before, "{mode:?}: nothing merged");
        assert_eq!(w.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Paused, "{mode:?}");
        let ran = w.ran();
        assert!(!ran.iter().any(|c| c.tool == "read"), "{mode:?}: no read reached the worker");
        for n in 1..=AUDIT_TRIES {
            let id = format!("gate.T-001.{}.0.audit{n}.pwd", w.gate_id);
            assert!(ran.iter().any(|c| c.id == id), "{mode:?}: missing {id}");
        }
    }
}

#[tokio::test]
async fn legacy_worker_keeps_auditing_in_the_gate_checkout() {
    let script =
        vec![call("c1", "read", &json!({"path": "app.py"})), call("c2", "verdict", &json!({"decision": "approve"}))];
    let legacy = GateWorker { checkout_commit: false, verify_checkout: false, ..worker("boot-a", true) };
    let w = world(Some(script), None, Some(legacy), false).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let ran = w.ran();
    assert!(
        !ran.iter()
            .any(|c| c.tool == "repo"
                && matches!(c.input["action"].as_str(), Some("checkout_commit" | "verify_checkout"))),
        "no guarded checkout on a legacy worker"
    );
    let work_dir = ran
        .iter()
        .find(|c| c.tool == "repo" && c.input["action"] == "merge")
        .and_then(|c| c.input["dir"].as_str())
        .expect("the merge ran")
        .to_owned();
    assert!(work_dir.starts_with("gate-attempts/demo/"), "{work_dir}");
    let read = ran.iter().find(|c| c.tool == "read").expect("the audit read ran");
    assert_eq!(read.cwd.as_deref(), Some(work_dir.as_str()), "a legacy worker audits inside the attempt checkout");
    let pwd = ran.iter().find(|c| c.tool == "shell" && c.input["command"] == "pwd").expect("pwd ran");
    assert_eq!(pwd.cwd.as_deref(), Some(work_dir.as_str()));
}

/// P1-3: a worker reboot between a persisted attempt and its resume changes the env tag, so the
/// verify proof (and everything else of the attempt) cannot be journal-replayed: a new attempt
/// re-merges and re-verifies under new exec ids.
#[tokio::test]
async fn worker_reboot_within_a_persisted_attempt_re_runs_verify() {
    let (w, _first_check) = stopped_after_first_check("boot-a").await;
    let main_verify = |c: &&ExecCall| {
        c.tool == "repo"
            && c.input["action"] == "verify_checkout"
            && c.input["dir"].as_str().is_some_and(|d| d.starts_with("gate-attempts/"))
    };
    let first = w.ran().iter().find(main_verify).cloned().expect("verify ran before the reboot");
    assert!(first.id.contains(".verify.e"), "{}", first.id);
    *w.fake.worker.lock().unwrap() = Some(worker("boot-b", true));
    let ctx = RunCtx { shutdown: CancellationToken::new(), ..w.ctx.clone() };
    let mut gate = Gate::new(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let verifies: Vec<String> = w.ran().iter().filter(main_verify).map(|c| c.id.clone()).collect();
    assert_eq!(verifies.len(), 2, "verify ran again under the new attempt and boot: {verifies:?}");
    assert_ne!(verifies[0], verifies[1]);
    assert!(verifies.iter().all(|id| id.contains(".verify.e")), "{verifies:?}");
    assert_eq!(w.ctx.store.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);
}

#[tokio::test]
async fn a_wrong_audit_checkout_never_reaches_the_audit_model() {
    let script = vec![call("c1", "verdict", &json!({"decision": "approve"}))];
    let w = world(Some(script), None, Some(worker("boot-a", true)), false).await;
    w.fake.wrong_checkout_tree.store(true, Ordering::SeqCst);
    let before = w.main();
    let mut gate = w.gate();
    for _ in 1..HOLD_AFTER {
        let step = gate.step().await.unwrap();
        assert!(matches!(step, Step::Wait(_)), "{step:?}");
    }
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the last try");
    assert_eq!(w.main(), before);
    assert!(!w.ran().iter().any(|c| c.tool == "read"), "no audit read ran");
    let task = w.ctx.store.task("T-001").await.unwrap().unwrap();
    assert_eq!(
        (task.state, task.data.send_backs),
        (TaskState::Paused, 0),
        "an audit checkout fault is infrastructure: held, never charged to the task"
    );
    let entry = w.ctx.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    assert_eq!(entry.state, GateState::SentBack);
}
