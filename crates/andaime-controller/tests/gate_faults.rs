//! The merge gate under faults: workers that misbehave or keep failing, main moving under the
//! gate, audits that end without a verdict, restarts in the middle of a round. A review
//! wrote these first as failing tests; each now names the behaviour
//! it keeps. The harness is the one of `tests/gate.rs` (a real bare repository on the
//! controller, fake workers that answer from a journal by exec id, a scripted audit model),
//! with knobs to make the fake workers misbehave.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Routes, Scheduler};
use andaime_controller::git::{MAIN, Repos};
use andaime_controller::hub::Hub;
use andaime_controller::run::dispatch::assign;
use andaime_controller::run::gate::{AUDIT_TRIES, ExecCall, Gate, GateError, GateExec, HOLD_AFTER, Step};
use andaime_controller::run::{Check, ModelRole, Models, RunCtx, RunEvent, RunSettings, Spend, Unavailable};
use andaime_core::{ChatMessage, ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{AgentRow, AgentState, AttemptState, GateState, NewTask, Store, TaskData, TaskState};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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

    /// A new commit on top of `parent` (same tree), put on `branch`.
    fn commit_on(&self, branch: &str, parent: &str, message: &str) -> String {
        let tree = self.rev(&format!("{parent}^{{tree}}"));
        let c = self.git(&["commit-tree", &tree, "-p", parent, "-m", message]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

    /// Git with `input` on its standard input; its output.
    fn git_with_input(&self, args: &[&str], input: &str) -> String {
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
        // The parent's tree with one file replaced.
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
    /// `gate_branch`.
    fn merge(&self, branch: &str, gate_branch: &str) -> (String, String) {
        let main = self.rev("refs/heads/main");
        let task = self.rev(&format!("refs/heads/{branch}"));
        let tree = self.git(&["merge-tree", "--write-tree", &main, &task]);
        let tree = tree.lines().next().unwrap().to_owned();
        let c = self.git(&["commit-tree", &tree, "-p", &main, "-p", &task, "-m", "merge"]);
        self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &c]);
        (main, c)
    }

    fn contains(&self, ancestor: &str, commit: &str) -> bool {
        self.succeeds(&["merge-base", "--is-ancestor", ancestor, commit])
    }

    fn exists(&self, r: &str) -> bool {
        self.succeeds(&["rev-parse", "--quiet", "--verify", r])
    }

    fn succeeds(&self, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }
}

// ---- fake workers, with ways to misbehave -----------------------------------------------------------

/// Workers that answer from a journal by exec id, like real ones: a repeated id is not run again.
struct Fake {
    bare: Bare,
    journal: Mutex<HashMap<String, ToolOutput>>,
    ran: Mutex<Vec<ExecCall>>,
    /// Merges of these branches fail the way `git merge` fails without conflicts (unrelated
    /// histories, an invalid path on this OS, a stale lock, ...).
    merge_fails: Mutex<Vec<String>>,
    /// The merge answers this ref's commit as its `commit` instead of the merge it pushed.
    answer_commit_of: Mutex<Option<String>>,
    /// The merge answers the task's head as its `base` (its second parent, not its first).
    base_is_task_head: AtomicBool,
    /// Someone else moves main during every round's checks.
    main_keeps_moving: AtomicBool,
    /// The merge count when main was last moved by someone else.
    moved_at: AtomicU32,
    /// Shell answers by command: (output, exit code). Others pass with 5 tests.
    shell: Mutex<HashMap<String, (String, i64)>>,
    /// `read` answers by path.
    files: Mutex<HashMap<String, String>>,
    /// Cancelled when a `read` runs: the controller stops right after the call.
    stop_on_read: Mutex<Option<CancellationToken>>,
    /// Cancelled when this shell command runs: the controller stops right after it.
    stop_on_command: Mutex<Option<(String, CancellationToken)>>,
    /// The worker is gone when the next `read` comes, and back after it.
    gone_on_read: AtomicBool,
    merges: AtomicU32,
}

impl Fake {
    fn new(bare: Bare) -> Arc<Self> {
        Arc::new(Self {
            bare,
            journal: Mutex::default(),
            ran: Mutex::default(),
            merge_fails: Mutex::default(),
            answer_commit_of: Mutex::default(),
            base_is_task_head: AtomicBool::new(false),
            main_keeps_moving: AtomicBool::new(false),
            moved_at: AtomicU32::new(0),
            shell: Mutex::default(),
            files: Mutex::default(),
            stop_on_read: Mutex::default(),
            stop_on_command: Mutex::default(),
            gone_on_read: AtomicBool::new(false),
            merges: AtomicU32::new(0),
        })
    }

    fn run(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                self.merges.fetch_add(1, Ordering::SeqCst);
                let branch = call.input["branch"].as_str().unwrap();
                if self.merge_fails.lock().unwrap().iter().any(|b| b == branch) {
                    return ToolOutput::error("Error: git merge failed: fatal: refusing to merge unrelated histories");
                }
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                if self.bare.exists(&format!("refs/heads/{gate_branch}")) {
                    // As a push to it would be: the repository refuses to rewrite a branch.
                    return ToolOutput::error("Error: git push failed: ! [rejected] (non-fast-forward)");
                }
                let (mut base, mut commit) = self.bare.merge(branch, gate_branch);
                if let Some(r) = self.answer_commit_of.lock().unwrap().as_deref() {
                    commit = self.bare.rev(r);
                }
                if self.base_is_task_head.load(Ordering::SeqCst) {
                    base = self.bare.rev(&format!("refs/heads/{branch}"));
                }
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["app.py"], "stat": " app.py | 2 +-", "patch": "-a\n+b", "truncated": false})
                    .to_string(),
            ),
            ("shell", _) => {
                let merges = self.merges.load(Ordering::SeqCst);
                if self.main_keeps_moving.load(Ordering::SeqCst)
                    && self.moved_at.swap(merges, Ordering::SeqCst) != merges
                {
                    let main = self.bare.rev("refs/heads/main");
                    self.bare.commit_on(MAIN, &main, "someone else's merge");
                }
                let command = call.input["command"].as_str().unwrap();
                let mut stop = self.stop_on_command.lock().unwrap();
                if stop.as_ref().is_some_and(|(c, _)| c == command) {
                    stop.take().unwrap().1.cancel();
                }
                drop(stop);
                if let Some((log, code)) = self.shell.lock().unwrap().get(command) {
                    return ToolOutput::ok(log.clone()).with_metadata(json!({"exit_code": code}));
                }
                if command == "pwd" {
                    let cwd = call.cwd.as_deref().unwrap_or_default();
                    return ToolOutput::ok(format!("/work/{cwd}\n"));
                }
                let log = "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in \
                           0.01s\n[exit code: 0]";
                ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
            }
            ("read", _) => {
                let path = call.input["path"].as_str().unwrap_or_default();
                let text = self.files.lock().unwrap().get(path).cloned().unwrap_or_else(|| "print('b')".into());
                if let Some(t) = self.stop_on_read.lock().unwrap().take() {
                    t.cancel();
                }
                ToolOutput::ok(text)
            }
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }
}

#[async_trait]
impl GateExec for Fake {
    fn workers(&self) -> Vec<String> {
        vec!["controller-box".into(), "w-01".into()]
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
        // Like `HubExec`: a stopping controller asks for nothing more.
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if let Some(out) = self.journal.lock().unwrap().get(&call.id) {
            return Ok(out.clone());
        }
        if call.tool == "read" && self.gone_on_read.swap(false, Ordering::SeqCst) {
            return Err(GateError::WorkerGone(format!("the gate worker {} cannot host the gate now", call.worker)));
        }
        self.ran.lock().unwrap().push(call.clone());
        let out = self.run(&call);
        self.journal.lock().unwrap().insert(call.id, out.clone());
        Ok(out)
    }
}

// ---- a scripted audit model that keeps what it was asked ---------------------------------------------

type Answer = Vec<Result<StreamEvent, ProviderError>>;

struct Script {
    answers: Mutex<VecDeque<Answer>>,
    /// The last message of every request, as text.
    asked: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "bulk"
    }

    async fn stream(&self, req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        let last = match req.messages.last() {
            Some(ChatMessage::Tool { content, .. }) => content.clone(),
            other => format!("{other:?}"),
        };
        self.asked.lock().unwrap().push(last);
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
    /// How often the audit model is still given before its budget for the day is spent.
    left: AtomicU32,
}

/// Takes one of what is `left`; false when there is none.
#[allow(deprecated, reason = "its new name, `try_update`, needs a newer Rust than this project's")]
fn take_one(left: &AtomicU32) -> bool {
    left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok()
}

impl Models for TestModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        assert!(matches!(role, ModelRole::Master | ModelRole::Audit), "{role:?}");
        if !take_one(&self.left) {
            return Err(Unavailable::OverBudget { provider: "control".into() });
        }
        self.routes.clone().ok_or(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

fn models(script: Option<Vec<Answer>>, asked: Arc<Mutex<Vec<String>>>) -> Arc<TestModels> {
    let routes = script.map(|answers| {
        let p: Arc<dyn Provider> = Arc::new(Script { answers: Mutex::new(answers.into()), asked });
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
    Arc::new(TestModels { routes, left: AtomicU32::new(u32::MAX) })
}

// ---- the world ------------------------------------------------------------------------------------

struct World {
    _dir: tempfile::TempDir,
    ctx: RunCtx,
    fake: Arc<Fake>,
    bare: Bare,
    events: broadcast::Receiver<RunEvent>,
    models: Arc<TestModels>,
    asked: Arc<Mutex<Vec<String>>>,
    task_commit: String,
    gate_id: i64,
}

/// Project `demo` with one commit on main; T-001 finished on `task/T-001` (it adds `a.txt`)
/// and in the gate; T-002 waits for it.
async fn world(audit: Option<Vec<Answer>>, max_send_backs: u32, max_turns: u32) -> World {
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
    let task_commit = bare.commit_file("task/T-001", &main, "a.txt", "the work of T-001\n");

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
    store.add_tasks(run_id, vec![new("a", &[]), new("b", &["a"]), new("c", &[])]).await.unwrap().unwrap();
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
        checks: vec![Check {
            name: "build".into(),
            command: "cargo build".into(),
            timeout_secs: 600,
            ..Check::default()
        }],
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
        max_turns,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    };
    let (events_tx, events) = broadcast::channel(4096);
    let asked = Arc::new(Mutex::new(Vec::new()));
    let models = models(audit, Arc::clone(&asked));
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
    World { _dir: dir, ctx, fake, bare, events, models, asked, task_commit, gate_id }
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

    fn merges(&self) -> u32 {
        self.fake.merges.load(Ordering::SeqCst)
    }

    /// The escalations since the last look: (agent, reason).
    fn escalations(&mut self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            if let RunEvent::Escalation { agent, reason } = e {
                out.push((agent, reason));
            }
        }
        out
    }

    /// T-003 (independent of T-001) finished on `task/T-003` and queued behind T-001.
    async fn second_entry(&self) {
        let main = self.main();
        self.bare.commit_file("task/T-003", &main, "c.txt", "the work of T-003\n");
        let data = TaskData { branch: "task/T-003".into(), done_test: "cargo test".into(), ..TaskData::default() };
        assert!(self.ctx.store.claim_task("T-003", "builder-02", data).await.unwrap());
        self.ctx.store.gate_enter(self.ctx.run_id, "T-003").await.unwrap();
    }
}

// ---- the tests ------------------------------------------------------------------------------------

/// Control: with workers that behave, the harness merges T-001 and the second entry, so what
/// the tests below see comes from the misbehaviour each one sets up, not from the harness.
#[tokio::test]
async fn well_behaved_workers_merge_both_entries() {
    let w = world(None, 3, 50).await;
    w.second_entry().await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(gate.step().await.unwrap(), Step::Idle);
    assert_eq!((w.task("T-001").await.state, w.task("T-003").await.state), (TaskState::Merged, TaskState::Merged));
    assert!(w.bare.contains(&w.task_commit, &w.main()));
}

/// A failure that is not the task's (here a merge that fails without conflicts: unrelated
/// histories, a path the gate worker's OS cannot check out, a stale lock) is tried again in a
/// new round. After `HOLD_AFTER` in a row the gate holds the entry with the reason and
/// escalates once, so it stops taking the slot of the work behind it. The task's send-back
/// budget is never charged.
#[tokio::test]
async fn an_entry_that_keeps_breaking_is_held_without_charging_the_task() {
    let mut w = world(None, 3, 50).await;
    w.second_entry().await;
    w.fake.merge_fails.lock().unwrap().push("task/T-001".into());
    let mut gate = w.gate();
    for _ in 1..HOLD_AFTER {
        // The loop pauses 30 s between these; the outcome per step is the same.
        assert!(matches!(gate.step().await.unwrap(), Step::Wait(_)));
    }
    assert_eq!(w.task("T-001").await.state, TaskState::Gate, "not paused before the last try");
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the last try");
    assert_eq!(w.merges(), HOLD_AFTER);
    let t1 = w.task("T-001").await;
    assert_eq!((t1.state, t1.data.send_backs), (TaskState::Paused, 0), "held, not sent back");
    let entry = w.entry().await;
    assert_eq!(entry.state, GateState::SentBack, "the held entry is closed");
    assert!(entry.reason.contains("unrelated"), "the reason names the fault: {}", entry.reason);
    let attempts = w.ctx.store.gate_attempts(entry.id).await.unwrap();
    let last = attempts.iter().max_by_key(|a| a.attempt_no).expect("an attempt");
    assert_eq!((last.cause.as_str(), last.failures), ("infra", HOLD_AFTER));
    assert!(last.reason.contains("unrelated"), "{}", last.reason);
    let escalations = w.escalations();
    assert_eq!(escalations.len(), 1, "{escalations:?}");
    assert!(escalations[0].1.contains("unrelated"), "{escalations:?}");
    let events = w.ctx.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("held by the gate")), "{events:?}");
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-003").await.state, TaskState::Merged, "the entry behind the held one lands");
    assert_eq!(w.bare.git(&["branch", "--list", "gate/*"]), "", "no gate branch is left behind");
}

/// The controller moves main only to the merge its own repository bears out: the head of the
/// pushed gate branch, whose parents are main and the task's head. A merge answer that names
/// another commit (here work that never went through the gate) is the worker's failure.
#[tokio::test]
async fn main_moves_only_to_the_pushed_merge_of_main_and_the_task() {
    let w = world(None, 3, 50).await;
    let main = w.main();
    w.bare.commit_file("task/unreviewed", &main, "evil.txt", "never checked\n");
    *w.fake.answer_commit_of.lock().unwrap() = Some("refs/heads/task/unreviewed".into());
    let step = w.gate().step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("is at")), "{step:?}");
    assert_eq!(w.main(), main, "main did not move");
    assert_eq!((w.task("T-001").await.state, w.task("T-002").await.state), (TaskState::Gate, TaskState::Waiting));
    assert!(w.fake.ran.lock().unwrap().iter().all(|c| c.tool == "repo"), "no check ran on a merge it cannot trust");
}

/// A merge answer whose `base` is not the merge's first parent (here the task's head) is
/// refused at once: no checks, no compare-and-swap that can only fail, no spinning.
#[tokio::test]
async fn a_merge_answer_with_the_wrong_base_is_refused() {
    let w = world(None, 3, 50).await;
    w.fake.base_is_task_head.store(true, Ordering::SeqCst);
    let before = w.main();
    let step = w.gate().step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("parents")), "{step:?}");
    assert_eq!((w.merges(), w.main()), (1, before));
}

/// When main moves under the gate, the gate merges again at once the first time, then pauses
/// between rounds (each `Wait` is a pause in the loop), and after `HOLD_AFTER` such rounds it
/// holds the entry and tells the overseer: something besides the gate writes main.
#[tokio::test]
async fn main_moving_under_the_gate_backs_off_then_holds_the_entry() {
    let mut w = world(None, 3, 50).await;
    w.fake.main_keeps_moving.store(true, Ordering::SeqCst);
    let mut gate = w.gate();
    let step = gate.step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("main moved 2 times")), "{step:?}");
    assert_eq!(w.merges(), 2, "merged again at once, then waited");
    let step = gate.step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("main moved 3 times")), "{step:?}");
    assert_eq!(w.merges(), 3, "one round per step from now on");
    let step = gate.step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("main moved 4 times")), "{step:?}");
    assert_eq!(w.merges(), 4);
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the fifth move");
    assert_eq!(w.merges(), 5);
    assert_eq!(w.task("T-001").await.state, TaskState::Paused);
    assert!(!w.bare.contains(&w.task_commit, &w.main()), "T-001's work is not on main");
    let escalations = w.escalations();
    assert!(
        escalations.iter().any(|(_, why)| why.contains("Main moved under the merge gate 5 times")),
        "{escalations:?}"
    );
}

/// An audit that ends without a verdict (out of turns, or parked by the ladder) never lets the
/// change merge on its checks alone: the builder writes the diff the audit reads, so it could
/// steer the audit there. The audit is done again; after `AUDIT_TRIES` the entry is held.
#[tokio::test]
async fn an_audit_without_a_verdict_is_done_again_then_the_entry_is_held() {
    let reads: Vec<Answer> = (0..6).map(|i| call(&format!("c{i}"), "read", &json!({"path": "app.py"}))).collect();
    let mut w = world(Some(reads), 3, 3).await;
    let before = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.main(), before, "the audit gave no verdict: main did not move");
    assert_eq!(w.asked.lock().unwrap().len(), 6, "{AUDIT_TRIES} audits of 3 turns each");
    let audits: HashSet<String> = w
        .fake
        .ran
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.tool == "read")
        .map(|c| c.id.split(".audit").nth(1).unwrap().split('.').next().unwrap().to_owned())
        .collect();
    assert_eq!(audits, HashSet::from(["1".to_owned(), "2".to_owned()]), "each audit has its own exec ids");
    let t = w.task("T-001").await;
    assert_eq!(t.state, TaskState::Paused);
    let audit = w.entry().await.checks.into_iter().last().unwrap();
    assert_eq!((audit.name.as_str(), audit.state.as_str()), ("audit", "fail"));
    let escalations = w.escalations();
    assert!(escalations.iter().any(|(_, why)| why.contains("without a verdict 2 times")), "{escalations:?}");
}

/// A worker that leaves (an update, a drain) answers nothing more: the audit ends there and then,
/// instead of asking it again and again until its turns run out, and is done anew on the next try.
#[tokio::test]
async fn an_audit_whose_worker_leaves_ends_at_once_and_is_done_again() {
    let read = |id| call(id, "read", &json!({"path": "app.py"}));
    let approve = call("c3", "verdict", &json!({"decision": "approve"}));
    let mut w = world(Some(vec![read("c1"), read("c2"), approve]), 3, 50).await;
    let before = w.main();
    w.fake.gone_on_read.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        if w.main() == before {
            w.gate().step().await.unwrap();
        }
    }
    assert_ne!(w.main(), before, "approved and merged");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert_eq!(w.asked.lock().unwrap().len(), 3, "the first audit asked its model nothing more");
    let checks = w.entry().await.checks;
    let audits: Vec<&str> = checks.iter().filter(|c| c.name == "audit").map(|c| c.state.as_str()).collect();
    assert_eq!(audits, ["pass"], "an audit that lost its worker is no verdict");
    assert!(w.escalations().is_empty());
}

/// The audit model is over its budget for the day: the gate starts no attempt, which would hold a
/// worker and a slot until the next day, and nothing merges unaudited.
#[tokio::test]
async fn an_audit_model_over_its_budget_makes_the_gate_wait() {
    let w = world(Some(vec![call("c1", "verdict", &json!({"decision": "approve"}))]), 3, 50).await;
    w.models.left.store(0, Ordering::SeqCst);
    let before = w.main();
    let mut gate = w.gate();
    for _ in 0..2 {
        let step = gate.step().await.unwrap();
        assert!(matches!(&step, Step::Wait(why) if why.contains("budget")), "{step:?}");
    }
    assert_eq!(w.main(), before);
    assert_eq!(w.task("T-001").await.state, TaskState::Gate);
    assert!(w.ctx.store.gate_attempts(w.gate_id).await.unwrap().is_empty(), "no attempt waits with it");
    assert!(w.fake.ran.lock().unwrap().is_empty(), "no worker was used");
    let events = w.ctx.store.recent_events(50).await.unwrap();
    let told = events.iter().filter(|e| e.title.contains("waits for an audit model")).count();
    assert_eq!(told, 1, "said once: {events:?}");
    w.models.left.store(u32::MAX, Ordering::SeqCst);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
}

/// The budget runs out while an attempt is checked: the attempt ends and gives its worker back,
/// without a failure on its count, and the next one merges once there is a model again.
#[tokio::test]
async fn an_audit_model_that_goes_away_during_an_attempt_ends_it() {
    let w = world(Some(vec![call("c1", "verdict", &json!({"decision": "approve"}))]), 3, 50).await;
    // The look before the attempt finds the model; the audit does not.
    w.models.left.store(1, Ordering::SeqCst);
    let before = w.main();
    let mut gate = w.gate();
    let step = gate.step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("budget")), "{step:?}");
    assert_eq!(w.main(), before, "nothing merges unaudited");
    assert!(w.ctx.store.active_gate_attempt_for(w.gate_id).await.unwrap().is_none(), "the worker is free");
    let attempts = w.ctx.store.gate_attempts(w.gate_id).await.unwrap();
    let ended = attempts.last().unwrap();
    assert_eq!((ended.cause.as_str(), ended.failures), ("audit_unavailable", 0));
    w.models.left.store(u32::MAX, Ordering::SeqCst);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let task = w.task("T-001").await;
    assert_eq!((task.state, task.data.send_backs), (TaskState::Merged, 0));
}

/// The audit keeps no journal and is done from its start after a restart, with exec ids of its
/// own: the worker's journal must not answer the new audit's `read` of `app.py` with what the
/// old audit's first call read (`secret.txt`).
#[tokio::test]
async fn an_audit_done_again_after_a_restart_gets_its_own_answers() {
    let first = vec![call("c1", "read", &json!({"path": "secret.txt"}))];
    let w = world(Some(first), 3, 50).await;
    w.fake.files.lock().unwrap().insert("secret.txt".into(), "THE OLD AUDIT'S FILE".into());
    *w.fake.stop_on_read.lock().unwrap() = Some(w.ctx.shutdown.clone());
    assert_eq!(w.gate().step().await.unwrap(), Step::Stopped, "the controller stopped during the audit");

    // The restart: same store, workers and repository; a new audit session.
    let asked = Arc::new(Mutex::new(Vec::new()));
    let second =
        vec![call("d1", "read", &json!({"path": "app.py"})), call("d2", "verdict", &json!({"decision": "approve"}))];
    let ctx = RunCtx {
        shutdown: CancellationToken::new(),
        models: models(Some(second), Arc::clone(&asked)) as Arc<dyn Models>,
        ..w.ctx.clone()
    };
    let mut gate = Gate::new(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let asked = asked.lock().unwrap().clone();
    let answer_to_read = asked.get(1).cloned().unwrap_or_default();
    assert_eq!(answer_to_read, "print('b')", "the new audit read app.py and was answered with {answer_to_read:?}");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
}

/// A check's exec id carries a fingerprint of its command. The owner makes a check stricter
/// and restarts the controller while an entry is mid-gate: the restarted round runs the new
/// command on the merged tree instead of taking the old command's result from the journal.
#[tokio::test]
async fn a_check_changed_across_a_restart_runs_its_new_command() {
    let w = world(None, 3, 50).await;
    *w.fake.stop_on_command.lock().unwrap() = Some(("cargo build".into(), w.ctx.shutdown.clone()));
    assert_eq!(w.gate().step().await.unwrap(), Step::Stopped, "stopped after `cargo build` ran");

    let strict = "cargo build --locked && cargo deny check";
    w.fake.shell.lock().unwrap().insert(strict.into(), ("error: banned crate\n[exit code: 1]".into(), 1));
    let mut settings = (*w.ctx.settings).clone();
    settings.checks =
        vec![Check { name: "build".into(), command: strict.into(), timeout_secs: 600, ..Check::default() }];
    let ctx = RunCtx { shutdown: CancellationToken::new(), settings: Arc::new(settings), ..w.ctx.clone() };
    let before = w.main();
    let mut gate = Gate::new(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert!(w.fake.ran.lock().unwrap().iter().any(|c| c.input["command"] == strict), "the new command ran");
    assert_eq!(w.main(), before);
    assert_eq!(w.task("T-001").await.state, TaskState::SentBack);
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("banned crate"), "{reason}");
}

/// Past `max_send_backs` the task is paused for the overseer, not left `sent_back` for the
/// dispatcher to hand straight back to its owner: builder and gate would loop without end.
#[tokio::test]
async fn past_max_send_backs_the_task_waits_for_the_overseer() {
    let mut w = world(None, 1, 50).await;
    w.fake.shell.lock().unwrap().insert("cargo build".into(), ("error[E0308]\n[exit code: 101]".into(), 101));
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs), (TaskState::Paused, 1));
    let attempts = w.ctx.store.gate_attempts(1).await.unwrap();
    assert_eq!(attempts.last().map(|a| (a.state, a.cause.as_str())), Some((AttemptState::Held, "check")));
    let held = t.data.held_for.first().expect("its record says why");
    assert_eq!((held.cause.as_str(), held.class), ("check", andaime_store::FailureClass::TaskCode));
    assert!(held.reason.contains("error[E0308]"), "{}", held.reason);
    let escalations = w.escalations();
    assert!(
        escalations.iter().any(|(agent, why)| agent == "builder-01" && why.contains("sent back 1 times")),
        "the overseer heard of it: {escalations:?}"
    );
    let tasks = w.ctx.store.tasks(w.ctx.run_id).await.unwrap();
    let agent = AgentRow {
        id: "builder-01".into(),
        run_id: w.ctx.run_id,
        cluster: "build".into(),
        role: "builder".into(),
        state: AgentState::Idle,
        updated_at: 0,
        worker_id: Some("w-01".into()),
        task_id: None,
        doing: String::new(),
        turns: 0,
        session: 0,
        paused_reason: String::new(),
        data: Value::Null,
        origin: andaime_store::AgentOrigin::Configured,
    };
    let online: HashSet<String> = ["w-01".to_owned()].into();
    let picks = assign(&tasks, &[agent], &online, &HashSet::new(), &HashSet::new(), andaime_store::LeasePolicy::Legacy);
    assert!(!picks.iter().any(|p| p.task == "T-001"), "the dispatcher does not hand T-001 back: {picks:?}");
}

/// A done-test that ran no test at all (`cargo test the_new_test` after the builder renamed or
/// deleted that test: 0 passed, N filtered out, exit 0) does not pass.
#[tokio::test]
async fn a_done_test_that_ran_no_test_sends_the_task_back() {
    let w = world(None, 3, 50).await;
    let log = "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out; \
               finished in 0.00s\n[exit code: 0]";
    w.fake.shell.lock().unwrap().insert("cargo test".into(), (log.into(), 0));
    let before = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.main(), before);
    assert_eq!(w.task("T-001").await.state, TaskState::SentBack);
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("`done-test` failed") && reason.contains("ran no test"), "{reason}");
}

/// The controller's repositories fsync refs and objects (the store is `synchronous = FULL`), so
/// after a power loss `main` is never behind a task the store says is merged. Existing
/// repositories get the setting when the controller starts (`init` runs again).
#[tokio::test]
async fn the_repositories_fsync_refs_and_objects() {
    let w = world(None, 3, 50).await;
    let fsync = || {
        let out = std::process::Command::new("git")
            .current_dir(&w.bare.path)
            .env("HOME", &w.bare.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["config", "--get-all", "core.fsync"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    assert_eq!(fsync(), "all");
    w.bare.git(&["config", "--unset", "core.fsync"]);
    assert_eq!(fsync(), "", "an older repository");
    w.ctx.repos.init("demo").await.unwrap();
    assert_eq!(fsync(), "all");
    assert_eq!(w.bare.git(&["config", "core.fsyncMethod"]), "fsync");
    // Workers that all fetch at once do not take the controller's memory.
    assert_eq!(w.bare.git(&["config", "pack.threads"]), "1");
    assert_eq!(w.bare.git(&["config", "pack.windowMemory"]), "48m");
    assert_eq!(w.bare.git(&["config", "core.bigFileThreshold"]), "4m");
}

/// The audit's read tools are kept in the gate checkout: a path outside it is refused before
/// it reaches the worker.
#[tokio::test]
async fn the_audit_reads_only_inside_the_gate_checkout() {
    let audit = vec![
        call("c1", "read", &json!({"path": "/home/worker/.andaime/worker.key"})),
        call("c2", "read", &json!({"path": "../../agents/builder-02/secret.txt"})),
        call("c3", "verdict", &json!({"decision": "approve"})),
    ];
    let w = world(Some(audit), 3, 50).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert!(!w.fake.ran.lock().unwrap().iter().any(|c| c.tool == "read"), "no read reached the worker");
    let asked = w.asked.lock().unwrap().clone();
    assert!(asked[1].contains("outside your workspace") && asked[2].contains("outside your workspace"), "{asked:?}");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
}

/// A gate branch is named with a random part when its round begins: a branch pushed ahead of
/// the gate under the name a round would have had does not block it, and is cleaned up with
/// the entry's own.
#[tokio::test]
async fn a_gate_branch_pushed_ahead_of_the_gate_does_not_block_it() {
    let w = world(None, 3, 50).await;
    let main = w.main();
    let squatted = format!("gate/T-001.{}.0", w.gate_id);
    w.bare.commit_file(&squatted, &main, "evil.txt", "in the way\n");
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert_eq!(w.bare.git(&["branch", "--list", "gate/*"]), "", "the entry's gate branches are gone");
}

/// After a restart, an entry whose stored merge commit the repository does not have (lost in
/// a crash before main moved) is merged again rather than taken as merged.
#[tokio::test]
async fn a_merge_commit_the_repository_lost_is_merged_again() {
    let w = world(None, 3, 50).await;
    let lost = "0123456789abcdef0123456789abcdef01234567";
    w.ctx.store.gate_update(w.gate_id, GateState::Checking, &[], "", Some(lost)).await.unwrap();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.merges(), 1, "merged again");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert!(w.bare.contains(&w.task_commit, &w.main()));
}
