//! W3 Phase 1: finish-time preflight on a clean verified checkout of the pushed head.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_agent::LadderConfig;
use andaime_controller::git::Repos;
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{CleanOutcome, ExecCall, Gate, GateError, GateExec, GateScheduler};
use andaime_controller::run::host::{LinkError, MayHaveRun, WorkerLink};
use andaime_controller::run::repo;
use andaime_controller::run::tools::FinishTool;
use andaime_controller::run::{
    CacheMode, Caller, Check, ControllerTool, GateSettings, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable,
};
use andaime_core::{ToolOutput, Usage, UsageRole};
use andaime_proto::Capabilities;
use andaime_store::{
    AgentState, CheckCacheEntry, CheckKey, EnvIdentity, GATE_CACHE_SCHEMA, NewAgent, NewExec, NewTask, Preflight,
    PreflightState, Store, TaskData, TaskState, TestCounts,
};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const PROBE: &str = "toolchain-probe";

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
}

/// A worker link that records every exec and answers repo/shell calls from scripted outputs.
struct FakeLink {
    bare: Bare,
    caps: Mutex<Option<Capabilities>>,
    /// What the agent's commit is, and the files it changes.
    commit: Mutex<(String, Vec<String>)>,
    execs: Mutex<Vec<NewExec>>,
    probe: Mutex<ToolOutput>,
    commands: Mutex<HashMap<String, ToolOutput>>,
    /// What commands print in a checkout of main, new or old; anything else passes there.
    on_main: Mutex<HashMap<String, ToolOutput>>,
    /// The commit each checkout holds.
    checkouts: Mutex<HashMap<String, String>>,
    checkout_clean: AtomicBool,
    sleep_on: Mutex<Option<(String, u64)>>,
    error_on_command: Mutex<Option<String>>,
    /// The files in conflict after main is merged into the agent's branch.
    conflicts: Mutex<Vec<String>>,
    cancelled: Mutex<Vec<String>>,
}

fn caps() -> Capabilities {
    Capabilities {
        os: "linux".into(),
        arch: "x86_64".into(),
        hostname: "worker-01".into(),
        cpus: 4,
        memory_mb: 4096,
        tools: vec!["shell".into(), "repo".into()],
        boot_id: "boot-a".into(),
        shell_env_digest: "0123456789abcdef".into(),
        checkout_commit: true,
        verify_checkout: true,
        ..Capabilities::default()
    }
}

impl FakeLink {
    fn new(bare: Bare, commit_sha: &str) -> Arc<Self> {
        Arc::new(Self {
            bare,
            caps: Mutex::new(Some(caps())),
            commit: Mutex::new((commit_sha.to_owned(), vec!["app.py".to_owned()])),
            execs: Mutex::default(),
            probe: Mutex::new(shell_ok("toolchain A", 0)),
            commands: Mutex::default(),
            on_main: Mutex::default(),
            checkouts: Mutex::default(),
            checkout_clean: AtomicBool::new(true),
            sleep_on: Mutex::default(),
            error_on_command: Mutex::default(),
            conflicts: Mutex::default(),
            cancelled: Mutex::default(),
        })
    }

    fn set_command(&self, command: &str, out: ToolOutput) {
        self.commands.lock().unwrap().insert(command.to_owned(), out);
    }

    fn set_on_main(&self, command: &str, out: ToolOutput) {
        self.on_main.lock().unwrap().insert(command.to_owned(), out);
    }

    /// The commands that ran in a checkout of `commit`.
    fn commands_at(&self, commit: &str) -> Vec<String> {
        let checkouts = self.checkouts.lock().unwrap();
        let at = |e: &&NewExec| e.cwd.as_ref().and_then(|d| checkouts.get(d)).is_some_and(|c| c == commit);
        let execs = self.execs.lock().unwrap();
        let shells = execs.iter().filter(|e| e.tool == "shell").filter(at);
        shells.filter_map(|e| e.input.get("command").and_then(Value::as_str).map(plain)).collect()
    }

    fn set_probe(&self, out: ToolOutput) {
        *self.probe.lock().unwrap() = out;
    }

    fn ids(&self) -> Vec<String> {
        self.execs.lock().unwrap().iter().map(|e| e.id.clone().unwrap_or_default()).collect()
    }

    fn commands_run(&self) -> Vec<String> {
        self.execs
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.tool == "shell")
            .filter_map(|e| e.input.get("command").and_then(Value::as_str).map(plain))
            .collect()
    }

    fn last_dir(&self, action: &str) -> Option<String> {
        self.execs
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|e| e.tool == "repo" && e.input.get("action").and_then(Value::as_str) == Some(action))
            .and_then(|e| e.input.get("dir").and_then(Value::as_str).map(str::to_owned))
    }
}

fn shell_ok(content: &str, exit_code: i64) -> ToolOutput {
    ToolOutput::ok(content).with_metadata(json!({"exit_code": exit_code}))
}

#[async_trait]
impl WorkerLink for FakeLink {
    fn online(&self) -> Vec<String> {
        vec!["w-01".into()]
    }

    fn worker_caps(&self, worker: &str) -> Option<Capabilities> {
        if worker == "w-01" { self.caps.lock().unwrap().clone() } else { None }
    }

    async fn run(
        &self,
        exec: NewExec,
        sandbox: Option<andaime_proto::Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        assert!(sandbox.is_none(), "preflight runs as the worker, never in the agent's sandbox");
        assert!(andaime_store::valid_exec_id(exec.id.as_deref().unwrap_or_default()), "{:?}", exec.id);
        self.execs.lock().unwrap().push(exec.clone());
        if cancel.is_cancelled() {
            return Err(LinkError::Cancelled);
        }
        let action = exec.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let out = match (exec.tool.as_str(), action) {
            ("repo", "commit") => {
                let (commit, files) = self.commit.lock().unwrap().clone();
                ToolOutput::ok(json!({"commit": commit, "committed": true, "files": files}).to_string())
            }
            ("repo", "checkout_commit") => {
                let commit = exec.input["commit"].as_str().unwrap_or_default();
                let dir = exec.input["dir"].as_str().unwrap_or_default();
                let tree = self.bare.rev(&format!("{commit}^{{tree}}"));
                self.checkouts.lock().unwrap().insert(dir.to_owned(), commit.to_owned());
                ToolOutput::ok(
                    json!({"dir": dir, "head": commit, "tree": tree, "clean": self.checkout_clean.load(Ordering::SeqCst)})
                        .to_string(),
                )
            }
            ("repo", "verify_checkout") => {
                let dir = exec.input["dir"].as_str().unwrap_or_default();
                let commit = exec.input["commit"].as_str().unwrap_or_default();
                let tree = exec.input["tree"].as_str().unwrap_or_default();
                ToolOutput::ok(json!({"dir": dir, "head": commit, "tree": tree, "clean": true}).to_string())
            }
            ("repo", "sync") => {
                let conflicts = self.conflicts.lock().unwrap().clone();
                ToolOutput::ok(json!({"merged": conflicts.is_empty(), "conflicts": conflicts}).to_string())
            }
            ("repo", "diff") => {
                let patch = "diff --git a/docs/a.md b/docs/a.md\nnew file mode 100644\n--- /dev/null\n+++ b/docs/a.md\n\
                             @@ -0,0 +1 @@\n+# Found\n";
                ToolOutput::ok(json!({"patch": patch, "truncated": false}).to_string())
            }
            ("repo", "clean_gate") => ToolOutput::ok(json!({"cleaned": true, "existed": true}).to_string()),
            ("shell", _) => {
                let command = plain(exec.input["command"].as_str().unwrap_or_default());
                if command == PROBE {
                    self.probe.lock().unwrap().clone()
                } else {
                    if self.error_on_command.lock().unwrap().as_deref() == Some(command.as_str()) {
                        return Err(LinkError::NoResult { secs: 1, ran: MayHaveRun::No });
                    }
                    let sleep = self.sleep_on.lock().unwrap().clone();
                    if let Some((c, ms)) = sleep
                        && c == command
                    {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                    }
                    let held = exec.cwd.as_ref().and_then(|d| self.checkouts.lock().unwrap().get(d).cloned());
                    let on_main = held.is_some_and(|commit| commit != self.commit.lock().unwrap().0);
                    let scripted = if on_main { &self.on_main } else { &self.commands };
                    scripted.lock().unwrap().get(&command).cloned().unwrap_or_else(|| shell_ok("ok", 0))
                }
            }
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        };
        Ok(out)
    }

    async fn cancel_exec(&self, exec_id: &str) {
        self.cancelled.lock().unwrap().push(exec_id.to_owned());
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

struct NoModels;

impl Models for NoModels {
    fn routes(&self, role: ModelRole) -> Result<andaime_agent::Routes, Unavailable> {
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
    store: Store,
    bare: Bare,
    link: Arc<FakeLink>,
    task: String,
    sha: String,
    main: String,
}

async fn world(gate: GateSettings, checks: Vec<Check>, done_test: &str) -> World {
    world_of("build", Vec::new(), gate, checks, done_test).await
}

async fn world_of(kind: &str, files: Vec<String>, gate: GateSettings, checks: Vec<Check>, done_test: &str) -> World {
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
    let sha = bare.commit_file("task/T-001", &main, "app.py", "print('b')\n");

    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    let task = store
        .add_tasks(
            run_id,
            vec![NewTask {
                key: "a".into(),
                cluster: "core".into(),
                title: "Build it".into(),
                kind: kind.into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData { done_test: done_test.into(), files: files.clone(), ..TaskData::default() },
            }],
        )
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    store
        .upsert_agent(NewAgent { id: "builder-01".into(), run_id, cluster: "core".into(), role: "builder".into() })
        .await
        .unwrap();
    store.set_agent_work("builder-01", None, None).await.unwrap();
    store.set_agent_activity("builder-01", AgentState::Idle, "").await.unwrap();
    let data = TaskData {
        branch: "task/T-001".into(),
        worker: Some("w-01".into()),
        files,
        done_test: done_test.into(),
        ..TaskData::default()
    };
    assert!(store.dispatch_task(&task, "builder-01", "w-01", data).await.unwrap());

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: None,
        checks,
        clusters: Vec::new(),
        exclude_workers: Vec::new(),
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate,
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        pool: andaime_controller::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        flow: andaime_controller::run::FlowSettings::default(),
    };
    let (events, _) = broadcast::channel(256);
    let ctx = RunCtx {
        store: store.clone(),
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
    let link = FakeLink::new(bare.clone(), &sha);
    World { _dir: dir, ctx, store, bare, link, task, sha, main }
}

impl World {
    fn tool(&self) -> FinishTool {
        FinishTool::new(Arc::clone(&self.link) as Arc<dyn WorkerLink>)
    }

    fn caller(&self) -> Caller {
        Caller {
            agent: "builder-01".into(),
            session: 1,
            role: andaime_agent::Role::Builder,
            task: Some(self.task.clone()),
        }
    }

    fn finish_args() -> Value {
        json!({"summary": "done", "done": "it", "confidence": "high", "tests": "1 passed, 0 failed"})
    }

    fn tree(&self) -> String {
        self.bare.rev(&format!("{}^{{tree}}", self.sha))
    }
}

/// `command` without what is put around a check: where the change starts, and that the agent's own files are out
/// of its way.
fn plain(command: &str) -> String {
    let told = command.split_once('\n').filter(|(first, _)| first.starts_with("export CHECK_BASE="));
    let check = |around: &str| Some(around.split_once("\n(\n")?.1.rsplit_once("\n)\nCODE=")?.0.to_owned());
    told.and_then(|(_, around)| check(around)).unwrap_or_else(|| command.to_owned())
}

fn check(name: &str, command: &str, pre_gate: bool) -> Check {
    Check { name: name.into(), command: command.into(), timeout_secs: 60, pre_gate, ..Check::default() }
}

fn gate(pre_gate: bool, done_test: bool, timeout_secs: u32, cache: CacheMode, probe: Option<&str>) -> GateSettings {
    GateSettings {
        pre_gate,
        pre_gate_done_test: done_test,
        pre_gate_timeout_secs: timeout_secs,
        cache,
        toolchain_probe: probe.map(str::to_owned),
        ..GateSettings::default()
    }
}

fn test_toolchain_digest(probe: &str, out: &ToolOutput) -> String {
    let max = 64 * 1024;
    let content = if out.content.len() <= max {
        &out.content
    } else {
        let mut at = max;
        while !out.content.is_char_boundary(at) {
            at -= 1;
        }
        out.content.get(..at).unwrap_or_default()
    };
    let exit_code = 0;
    let canonical = format!("probe1\0{probe}\0{exit_code}\0{content}");
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

fn expected_env(_w: &World, boot_id: &str, probe_out: &ToolOutput) -> EnvIdentity {
    EnvIdentity {
        project: "demo".into(),
        worker_id: "w-01".into(),
        boot_id: boot_id.into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        shell_env_digest: "0123456789abcdef".into(),
        toolchain_digest: test_toolchain_digest(PROBE, probe_out),
    }
}

/// Research documents land without the gate, in a group with others: what the quick checks find
/// must be told at `finish`, or it comes back after the whole group was checked.
#[tokio::test]
async fn research_documents_pass_the_quick_checks_before_they_wait_for_their_landing() {
    let settings = gate(true, false, 300, CacheMode::Off, None);
    let checks = vec![check("notes", "check notes", true), check("ci", "sh ci.sh", false)];
    let w = world_of("research", vec!["docs/**".into()], settings, checks, "").await;
    let blob = w.bare.git_with_input(&["hash-object", "-w", "--stdin"], "# Found\n");
    let docs = w.bare.git_with_input(&["mktree"], &format!("100644 blob {blob}\ta.md\n"));
    let top = format!("{}\n040000 tree {docs}\tdocs\n", w.bare.git(&["ls-tree", &w.main]));
    let tree = w.bare.git_with_input(&["mktree"], &top);
    let note = w.bare.git(&["commit-tree", &tree, "-p", &w.main, "-m", "note"]);
    w.bare.git(&["update-ref", "refs/heads/task/T-001", &note]);
    *w.link.commit.lock().unwrap() = (note.clone(), vec!["docs/a.md".into()]);

    w.link.set_command("check notes", shell_ok("docs/a.md: no sources\n[exit code: 1]", 1));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.60", &World::finish_args()).await;
    assert!(r.is_error && !r.end, "{}", r.content);
    assert!(r.content.contains("`notes` failed") && r.content.contains("docs/a.md: no sources"), "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.owner.as_deref()), (TaskState::Running, Some("builder-01")));
    assert_eq!(task.data.send_backs, 0);

    w.link.set_command("check notes", shell_ok("ok", 0));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.61", &World::finish_args()).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Gate);
    let waiting = w.store.research_waiting(w.ctx.run_id).await.unwrap();
    assert_eq!(waiting.iter().map(|(id, _)| id).collect::<Vec<_>>(), [&w.task]);
    assert!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().is_empty(), "it lands without the gate");
    assert_eq!(w.link.commands_at(&note), ["check notes", "check notes"], "only the quick check, once each time");
    assert_eq!(w.link.commands_at(&w.main), ["check notes"], "and once on main, to see whose failure it is");
}

/// Whose failure it is needs one run on main: a writer who repairs one thing after another does
/// not wait for the same answer each time.
#[tokio::test]
async fn main_is_not_asked_again_what_it_just_passed() {
    let w = world(gate(true, false, 300, CacheMode::Off, None), vec![check("lint", "lint all", true)], "").await;
    w.link.set_on_main("lint all", shell_ok("ok", 0));
    for (call, said) in [("builder-01.1.1.72", "a.py: unused json"), ("builder-01.1.1.73", "a.py: unused sys")] {
        w.link.set_command("lint all", shell_ok(&format!("{said}\n[exit code: 1]"), 1));
        let r = w.tool().call(&w.ctx, &w.caller(), call, &World::finish_args()).await;
        assert!(r.is_error && !r.end && r.content.contains(said), "{}", r.content);
        assert!(!r.content.contains("fails on"), "main passes it: {}", r.content);
    }
    assert_eq!(w.link.commands_at(&w.main), ["lint all"]);
}

/// A check that can run a part of its tests has main run those that failed. What main says of them is no word
/// about the others, and one that fails there too is not the writer's fault, whatever paths it prints.
#[tokio::test]
async fn main_is_asked_about_the_tests_that_failed_alone() {
    let quick = "run ${CHECK_ONLY:-all}";
    let on = |file: &str| format!("export CHECK_ONLY='{file}'\n{quick}");
    let w = world(gate(true, false, 300, CacheMode::Off, None), vec![check("quick", quick, true)], "").await;
    let file = w.bare.git(&["ls-tree", "--name-only", &w.main]).lines().next().unwrap().to_owned();
    let says = |dir: &str| format!("FAIL: {file} (exit 1)\n  File \"/tmp/{dir}/{file}\", line 3\n[exit code: 1]");
    w.link.set_command(quick, shell_ok(&says("tmp.aBc"), 1));
    for (call, on_main, goes_on) in [
        ("builder-01.1.1.74", shell_ok("ok", 0), false),
        ("builder-01.1.1.75", shell_ok("ok", 0), false),
        ("builder-01.1.1.76", shell_ok(&says("tmp.xYz"), 1), true),
    ] {
        w.link.set_on_main(&on(&file), on_main);
        let r = w.tool().call(&w.ctx, &w.caller(), call, &World::finish_args()).await;
        assert_eq!((r.is_error, r.end), (!goes_on, goes_on), "{}", r.content);
        assert!(goes_on || !r.content.contains("fails on"), "main passes it: {}", r.content);
    }
    assert_eq!(w.link.commands_at(&w.main), vec![on(&file); 3], "never all of it");
}

/// A check that fails on main in the same way is not the writer's fault: it hears nothing of it
/// and its work goes on to the gate.
#[tokio::test]
async fn what_main_already_fails_does_not_hold_the_writer() {
    let checks = vec![check("lint", "lint all", true), check("unit", "unit all", true)];
    let w = world(gate(true, false, 300, CacheMode::Run, Some(PROBE)), checks, "cargo test").await;
    w.link.set_command("lint all", shell_ok("a.py:12: undefined name\nRan in 0.31s\n[exit code: 1]", 1));
    w.link.set_on_main("lint all", shell_ok("a.py:9: undefined name\nRan in 0.28s\n[exit code: 1]", 1));

    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.69", &World::finish_args()).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::Gate, 0));
    let passed_on = task.data.preflight.unwrap();
    assert_eq!(passed_on.state, PreflightState::Unknown, "nothing here is a pass");
    assert_eq!(passed_on.detail, "main fails `lint` as well");
    let states: Vec<_> = passed_on.checks.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect();
    assert_eq!(states, [("lint", "fail"), ("unit", "pass")], "the other checks still ran");
}

/// Where main fails a check in another way, part of the failure may be the writer's. The writer
/// hears it once, and the same commit goes on to the gate the next time.
#[tokio::test]
async fn a_failure_that_differs_from_mains_is_told_once() {
    let checks = vec![check("lint", "lint all", true), check("unit", "unit all", true)];
    let w = world(gate(true, false, 300, CacheMode::Run, Some(PROBE)), checks, "cargo test").await;
    w.link.set_command("lint all", shell_ok("a.py: undefined name\nb.py: unused import\n[exit code: 1]", 1));
    w.link.set_on_main("lint all", shell_ok("a.py: undefined name\n[exit code: 1]", 1));

    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.70", &World::finish_args()).await;
    assert!(r.is_error && !r.end, "{}", r.content);
    let short: String = w.main.chars().take(8).collect();
    for part in ["`lint` failed", "b.py: unused import", "part of this may be yours", &short, "call `finish` again"] {
        assert!(r.content.contains(part), "{part} is missing in: {}", r.content);
    }
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::Running, 0));
    let told = task.data.preflight.unwrap();
    assert_eq!((told.state, told.on_base.as_slice()), (PreflightState::Failed, &["lint".to_owned()][..]));

    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.71", &World::finish_args()).await;
    assert!(!r.is_error && r.end, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    let passed_on = task.data.preflight.unwrap();
    assert_eq!(passed_on.state, PreflightState::Unknown, "nothing here is a pass");
    assert_eq!(passed_on.detail, "main fails `lint` as well");
    let states: Vec<_> = passed_on.checks.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect();
    assert_eq!(states, [("lint", "fail"), ("unit", "pass")], "the other checks still ran");
    assert_eq!(w.link.commands_at(&w.main), ["lint all"], "main is asked once");
}

/// An agent cannot fetch: when main moved on from a commit that fails a check, the latest one is
/// merged into its branch for it, and it hears so.
#[tokio::test]
async fn the_writer_gets_the_main_that_may_have_the_repair() {
    let w = world(gate(true, false, 300, CacheMode::Off, None), vec![check("lint", "lint all", true)], "").await;
    w.link.set_command("lint all", shell_ok("b.py: unused import\n[exit code: 1]", 1));
    w.link.set_on_main("lint all", shell_ok("a.py: undefined name\n[exit code: 1]", 1));
    let synced = || w.link.ids().into_iter().filter(|id| id.ends_with(".newmain")).collect::<Vec<_>>();
    let checked = || w.link.commands_run().len();
    let call = async |id: &str| w.tool().call(&w.ctx, &w.caller(), id, &World::finish_args()).await;

    let r = call("builder-01.1.1.75").await;
    assert!(r.is_error && r.content.contains("`lint` failed"), "{}", r.content);
    assert_eq!(synced(), Vec::<String>::new(), "main is the commit the branch started from");

    w.store.record_preflight(&w.task, "builder-01", &Preflight::default()).await.unwrap();
    w.bare.commit_file("main", &w.main, "a.py", "print('repaired')\n");
    let r = call("builder-01.1.1.76").await;
    assert!(r.is_error && r.content.contains("`lint` failed"), "{}", r.content);
    let before = checked();
    w.link.conflicts.lock().unwrap().push("a.py".into());
    let r = call("builder-01.1.1.77").await;
    assert!(r.is_error && r.content.contains("both changed: a.py"), "{}", r.content);
    assert_eq!(checked(), before, "nothing is checked that does not fit main");
    assert_eq!(synced(), ["builder-01.1.1.76.newmain", "builder-01.1.1.77.newmain"]);
}

/// Being told that main fails a check opens no door for the checks main passes.
#[tokio::test]
async fn a_broken_main_does_not_excuse_what_the_writer_broke() {
    let checks = vec![check("lint", "lint all", true), check("unit", "unit all", true)];
    let w = world(gate(true, false, 300, CacheMode::Off, None), checks, "cargo test").await;
    w.link.set_command("lint all", shell_ok("a.py: undefined name\n[exit code: 1]", 1));
    w.link.set_on_main("lint all", shell_ok("a.py: undefined name\n[exit code: 1]", 1));
    w.link.set_command("unit all", shell_ok("1 failed\n[exit code: 1]", 1));
    let call = async |id: &str| w.tool().call(&w.ctx, &w.caller(), id, &World::finish_args()).await;

    for id in ["builder-01.1.1.81", "builder-01.1.1.82"] {
        let r = call(id).await;
        assert!(r.is_error && r.content.contains("`unit` failed"), "{}", r.content);
        assert!(r.content.contains("Fix the failure") && !r.content.contains("may be yours"), "{}", r.content);
        let task = w.store.task(&w.task).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Running);
        assert_eq!(task.data.preflight.unwrap().on_base, ["lint"], "what main fails is not forgotten");
    }
}

/// `git show <commit>:<file> > <file>` leaves nothing when the commit has no such file. An agent
/// lost the test it had written that way, and called the task done.
#[tokio::test]
async fn a_file_the_commit_leaves_empty_is_told_once() {
    let w = world(gate(false, false, 300, CacheMode::Off, None), Vec::new(), "").await;
    let finish = async |sha: &str, call: &str| {
        *w.link.commit.lock().unwrap() = (sha.to_owned(), vec!["app.py".to_owned()]);
        w.tool().call(&w.ctx, &w.caller(), call, &World::finish_args()).await
    };
    // A file made empty on purpose, as `__init__.py` is, never had content.
    let written = w.bare.commit_file("task/T-001", &w.sha, "it's a test.py", "assert True\n");
    let marked = w.bare.commit_file("task/T-001", &written, "__init__.py", "");
    let emptied = w.bare.commit_file("task/T-001", &marked, "it's a test.py", "");
    let r = finish(&emptied, "builder-01.1.1.60").await;
    assert!(r.is_error && r.content.contains("they had content before: it's a test.py."), "{}", r.content);
    assert!(!r.content.contains("__init__.py"), "{}", r.content);
    let asked = r.content.lines().find(|l| l.starts_with("git show ")).unwrap();
    assert_eq!(asked, format!(r"git show '{emptied}~1:it'\''s a test.py' > 'it'\''s a test.py'"));
    assert_eq!(w.bare.git(&["show", &format!("{emptied}~1:it's a test.py")]), "assert True", "where it says");
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Running);

    let r = finish(&emptied, "builder-01.1.1.61").await;
    assert!(!r.is_error, "it is meant to be empty: {}", r.content);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Gate);
}

#[tokio::test]
async fn a_file_of_mains_left_empty_is_told_and_one_brought_back_is_not() {
    let w = world(gate(false, false, 300, CacheMode::Off, None), Vec::new(), "").await;
    let emptied = w.bare.commit_file("task/T-001", &w.sha, "app.py", "");
    let found = w.ctx.repos.emptied("demo", &w.main, &emptied).await.unwrap();
    assert_eq!(found, [("app.py".to_owned(), format!("{emptied}~1"))]);
    let back = w.bare.commit_file("task/T-001", &emptied, "app.py", "print('b')\n");
    assert!(w.ctx.repos.emptied("demo", &w.main, &back).await.unwrap().is_empty());
    assert!(w.ctx.repos.emptied("demo", &w.main, "HEAD").await.is_err());
}

#[tokio::test]
async fn preflight_failure_keeps_task_running_and_does_not_enqueue_gate() {
    let w = world(
        gate(true, false, 300, CacheMode::Off, None),
        vec![check("fast", "cargo build", true), check("slow", "cargo test", false)],
        "cargo test",
    )
    .await;
    w.link.set_command("cargo build", shell_ok("error: bad build\n[exit code: 1]", 1));
    let tool = w.tool();
    let caller = w.caller();
    let r = tool.call(&w.ctx, &caller, "builder-01.1.1.4", &World::finish_args()).await;
    assert!(r.is_error, "{}", r.content);
    assert!(
        r.content.contains("pre-gate check `fast` failed")
            && r.content.contains("error: bad build")
            && r.content.contains("Fix the failure"),
        "{}",
        r.content
    );
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.owner.as_deref()), (TaskState::Running, Some("builder-01")));
    assert!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().is_empty(), "no gate entry on preflight failure");
    assert_eq!(task.data.send_backs, 0, "no send-back on preflight failure");
    let pf = task.data.preflight.expect("the failed preflight is stored");
    assert_eq!(pf.state, PreflightState::Failed);
    assert_eq!(pf.detail, "check `fast` failed");
    assert_eq!(pf.checks.len(), 1, "only opted-in checks appear in the preflight");
    assert_eq!((pf.checks[0].name.as_str(), pf.checks[0].state.as_str()), ("fast", "fail"));
    let commands = w.link.commands_run();
    assert!(commands.contains(&"cargo build".to_owned()), "{commands:?}");
    assert!(!commands.contains(&"cargo test".to_owned()), "only opted-in checks run: {commands:?}");
    let first_dir = w.link.last_dir("checkout_commit").expect("checkout ran");

    // A second finish with a fixed check passes and enters the gate with a fresh checkout dir.
    w.link.set_command("cargo build", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    let r = tool.call(&w.ctx, &caller, "builder-01.1.1.5", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1);
    assert_eq!(task.data.preflight.unwrap().state, PreflightState::Passed);
    let second_dir = w.link.last_dir("checkout_commit").expect("second checkout ran");
    assert_ne!(first_dir, second_dir, "each finish call gets its own preflight checkout");
    let queue: Value = serde_json::from_str(
        &w.store.meta(&format!("gate.dir_clean.{}", w.ctx.run_id)).await.unwrap().expect("cleanup queue"),
    )
    .unwrap();
    let queued: Vec<&str> = queue.as_array().unwrap().iter().filter_map(|i| i["dir"].as_str()).collect();
    assert!(queued.contains(&first_dir.as_str()), "a failed preflight checkout is queued: {queued:?}");
    assert!(queued.contains(&second_dir.as_str()), "a passed preflight checkout is queued: {queued:?}");
}

/// A gate exec for the cleanup test: the guarded `clean_gate` goes through the worker link.
struct LinkExec {
    link: Arc<FakeLink>,
    cleaned: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl GateExec for LinkExec {
    fn workers(&self) -> Vec<String> {
        vec!["w-01".into()]
    }

    fn supports_cleanup(&self, _worker: &str) -> bool {
        true
    }

    async fn clean_dir(
        &self,
        worker: &str,
        dir: &str,
        min_age_secs: u32,
        cancel: &CancellationToken,
    ) -> Result<CleanOutcome, GateError> {
        self.cleaned.lock().unwrap().push((worker.to_owned(), dir.to_owned()));
        let n = self.cleaned.lock().unwrap().len();
        let exec = NewExec {
            id: Some(format!("gate.clean.test.{n}")),
            worker_id: worker.to_owned(),
            tool: "repo".into(),
            input: repo::clean_gate_input(dir, min_age_secs),
            cwd: None,
            timeout_secs: 60,
            requested_by: "gate".into(),
        };
        let out = self.link.run(exec, None, cancel).await.map_err(|e| GateError::Worker(e.to_string()))?;
        assert!(!out.is_error, "{}", out.content);
        Ok(CleanOutcome::Cleaned)
    }

    async fn exec(&self, _call: ExecCall, _cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        Ok(ToolOutput::error("not used in this test"))
    }
}

#[tokio::test]
async fn a_preflight_checkout_is_cleaned_by_the_gate_cleanup() {
    let w = world(gate(true, false, 300, CacheMode::Off, None), vec![check("fast", "cargo build", true)], "cargo test")
        .await;
    w.link.set_command("cargo build", shell_ok("error: bad build\n[exit code: 1]", 1));
    let tool = w.tool();
    let caller = w.caller();
    let r = tool.call(&w.ctx, &caller, "builder-01.1.1.4", &World::finish_args()).await;
    assert!(r.is_error, "{}", r.content);
    let dir = w.link.last_dir("checkout_commit").expect("the preflight checkout ran");
    assert!(dir.starts_with("preflight/demo/"), "{dir}");

    let gate_exec = Arc::new(LinkExec { link: Arc::clone(&w.link), cleaned: Mutex::new(Vec::new()) });
    let dyn_exec: Arc<dyn GateExec> = gate_exec.clone();
    let gate = Gate::new(w.ctx.clone(), dyn_exec);
    let scheduler = GateScheduler::new(gate).with_dir_grace(Duration::ZERO).with_cleanup_every(Duration::ZERO);
    let handle = tokio::spawn(scheduler.run());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let recorded = gate_exec.cleaned.lock().unwrap().iter().any(|(_, d)| d == &dir);
            if recorded {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the gate cleanup visits the queued preflight checkout");
    let called = w.link.execs.lock().unwrap().iter().any(|e| {
        e.tool == "repo"
            && e.input["action"].as_str() == Some("clean_gate")
            && e.input["dir"].as_str() == Some(dir.as_str())
    });
    assert!(called, "the worker received a guarded clean_gate for the preflight checkout");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn preflight_passes_then_finish_enqueues_gate_and_cache_writes_only_verified_passes() {
    let w = world(
        gate(true, false, 300, CacheMode::Run, Some(PROBE)),
        vec![check("build", "cargo build", true)],
        "cargo test",
    )
    .await;
    let probe_out = shell_ok("toolchain A", 0);
    w.link.set_probe(probe_out.clone());
    w.link.set_command("cargo build", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    let tool = w.tool();
    let caller = w.caller();
    let exec_id = "builder-01.1.1.6";
    let r = tool.call(&w.ctx, &caller, exec_id, &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1);
    let pf = task.data.preflight.expect("preflight stored");
    assert_eq!(pf.state, PreflightState::Passed);
    assert_eq!(
        (pf.head.as_str(), pf.base.as_str(), pf.tree.as_str()),
        (w.sha.as_str(), w.main.as_str(), w.tree().as_str())
    );
    assert_eq!((pf.checks[0].state.as_str(), pf.checks[0].cached), ("pass", false));
    assert!(pf.checks[0].duration_ms.is_some());
    let dir = w.link.last_dir("checkout_commit").expect("checkout ran");
    assert!(dir.starts_with("preflight/demo/T-001/"), "{dir}");
    let ids = w.link.ids();
    assert!(ids.iter().any(|id| id == &format!("{exec_id}.pf.checkout")), "{ids:?}");
    assert!(ids.iter().any(|id| id == &format!("{exec_id}.pf.verify")), "{ids:?}");
    assert!(ids.iter().any(|id| id.starts_with(&format!("{exec_id}.pf.probe-"))), "{ids:?}");
    assert!(
        ids.iter()
            .any(|id| id.starts_with(&format!("{exec_id}.pf.check1-"))
                || id.starts_with(&format!("{exec_id}.pf.check0-"))),
        "{ids:?}"
    );

    let expected = expected_env(&w, "boot-a", &probe_out);
    let key = CheckKey {
        schema: GATE_CACHE_SCHEMA,
        run_id: w.ctx.run_id,
        project: "demo".into(),
        slot: "check:build".into(),
        tree_oid: w.tree(),
        base_oid: w.main.clone(),
        command: "cargo build".into(),
        timeout_secs: 60,
        env: expected.clone(),
    };
    let entry: CheckCacheEntry = w.store.gate_cache_get(&key.key()).await.unwrap().expect("cache entry");
    assert_eq!((entry.tree_oid.as_str(), entry.base_oid.as_str()), (w.tree().as_str(), w.main.as_str()));
    assert_eq!(
        (entry.boot_id.as_str(), entry.toolchain_digest.as_str()),
        ("boot-a", expected.toolchain_digest.as_str())
    );
    assert_eq!(entry.detail, "5 passed, 0 failed");
    assert_eq!(entry.tests, Some(TestCounts { passed: 5, failed: 0 }));
    assert!(
        entry.expires_at > entry.created_at && entry.expires_at - entry.created_at == andaime_store::GATE_CACHE_TTL_MS
    );
}

#[tokio::test]
async fn preflight_does_not_cache_dirty_or_untracked_worktree_state() {
    // A checkout answer with clean: false fails open to the gate and writes no cache entry.
    let w = world(
        gate(true, false, 300, CacheMode::Run, Some(PROBE)),
        vec![check("build", "cargo build", true)],
        "cargo test",
    )
    .await;
    w.link.checkout_clean.store(false, Ordering::SeqCst);
    w.link.set_command("cargo build", shell_ok("5 passed\n[exit code: 0]", 0));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.7", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate, "a dirty checkout fails open to the gate");
    assert_eq!(task.data.preflight.unwrap().state, PreflightState::Unknown);
    assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1);
    assert!(!w.link.commands_run().contains(&"cargo build".to_owned()), "no check runs in an unverified checkout");
    assert_eq!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap(), 0, "no cache entry from an unverified checkout");

    // The clean checkout is the pushed tree, not the agent's worktree: a check needing an
    // untracked worktree file fails and keeps the task running, with nothing cached.
    let w = world(
        gate(true, false, 300, CacheMode::Run, Some(PROBE)),
        vec![check("needs-untracked", "test -f untracked.txt", true)],
        "",
    )
    .await;
    w.link.set_command("test -f untracked.txt", shell_ok("missing untracked.txt\n[exit code: 1]", 1));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.8", &World::finish_args()).await;
    assert!(r.is_error && r.content.contains("pre-gate check `needs-untracked` failed"), "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Running);
    assert_eq!(task.data.preflight.unwrap().state, PreflightState::Failed);
    assert!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().is_empty());
    let checkout = w.link.execs.lock().unwrap().iter().find(|e| e.input["action"] == "checkout_commit").cloned();
    let checkout = checkout.expect("checkout_commit ran");
    assert_eq!(checkout.input["commit"], w.sha.as_str(), "the checkout is the committed head");
    assert_eq!(w.link.commands_at(&w.main), ["test -f untracked.txt"], "main passes it: the failure is the writer's");
    assert_eq!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap(), 1, "main's result, and none of the failure");
}

#[tokio::test]
async fn preflight_timeout_or_signal_fails_open_to_the_gate() {
    let cases = [
        ToolOutput::ok("timed out").with_metadata(json!({"timed_out": true})),
        ToolOutput::ok("[the worker's memory ran out, with all that runs there]")
            .with_metadata(json!({"exit_code": 1})),
        ToolOutput::ok("FAIL: test_a\nsqlite3.OperationalError: database or disk is full")
            .with_metadata(json!({"exit_code": 1})),
        ToolOutput::ok("killed").with_metadata(json!({"signal": "SIGKILL"})),
        ToolOutput::ok("no exit code"),
    ];
    for (i, out) in cases.into_iter().enumerate() {
        let w =
            world(gate(true, false, 300, CacheMode::Run, Some(PROBE)), vec![check("build", "cargo build", true)], "")
                .await;
        w.link.set_command("cargo build", out);
        let exec_id = format!("builder-01.1.1.{}", 10 + i);
        let r = w.tool().call(&w.ctx, &w.caller(), &exec_id, &World::finish_args()).await;
        assert!(!r.is_error, "case {i}: {}", r.content);
        let task = w.store.task(&w.task).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Gate, "case {i}: fails open to the gate");
        assert_eq!(task.data.preflight.unwrap().state, PreflightState::Unknown, "case {i}");
        assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1, "case {i}");
        assert_eq!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap(), 0, "case {i}: nothing cached");
    }
}

#[tokio::test]
async fn preflight_budget_exhausted_fails_open_without_running_the_rest() {
    let w = world(
        // Seconds: a loaded machine needs a few before the first check starts.
        gate(true, false, 10, CacheMode::Off, None),
        vec![check("first", "first-check", true), check("second", "second-check", true)],
        "",
    )
    .await;
    w.link.set_command("first-check", shell_ok("5 passed\n[exit code: 0]", 0));
    w.link.set_command("second-check", shell_ok("5 passed\n[exit code: 0]", 0));
    *w.link.sleep_on.lock().unwrap() = Some(("first-check".into(), 10_100));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.20", &World::finish_args()).await;
    assert!(!r.is_error, "the budget running out fails open: {}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1);
    let pf = task.data.preflight.unwrap();
    assert_eq!(pf.state, PreflightState::Unknown);
    assert_eq!(pf.detail, "the preflight budget ran out");
    assert_eq!((pf.checks[0].state.as_str(), pf.checks[1].state.as_str()), ("pass", "queued"));
    let commands = w.link.commands_run();
    assert!(commands.contains(&"first-check".to_owned()), "{commands:?}");
    assert!(!commands.contains(&"second-check".to_owned()), "the second check never ran: {commands:?}");
}

#[tokio::test]
async fn worker_gone_during_preflight_enqueues_gate_without_blocking() {
    // No capabilities at all: unknown before any checkout, gate enqueued.
    let w =
        world(gate(true, false, 300, CacheMode::Run, Some(PROBE)), vec![check("build", "cargo build", true)], "").await;
    *w.link.caps.lock().unwrap() = None;
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.30", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1);
    let pf = task.data.preflight.unwrap();
    assert_eq!(pf.state, PreflightState::Unknown);
    assert!(pf.detail.contains("capabilities"), "{}", pf.detail);
    let ids = w.link.ids();
    assert_eq!(ids.len(), 1, "only the commit ran, no checkout: {ids:?}");

    // A worker link error mid-preflight still enqueues the gate and keeps the task.
    let w = world(gate(true, false, 300, CacheMode::Off, None), vec![check("build", "cargo build", true)], "").await;
    *w.link.error_on_command.lock().unwrap() = Some("cargo build".into());
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.31", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1);
    let pf = task.data.preflight.unwrap();
    assert_eq!(pf.state, PreflightState::Unknown);
    assert!(pf.detail.contains("worker call failed"), "{}", pf.detail);
}

#[tokio::test]
async fn preflight_runs_only_opted_in_checks_and_optional_done_test() {
    let w = world(
        gate(true, true, 300, CacheMode::Off, None),
        vec![
            check("lint", "lint command", false),
            check("unit", "unit command", true),
            check("docs", "docs command", false),
        ],
        "cargo test",
    )
    .await;
    w.link.set_command("unit command", shell_ok("3 passed in 0.01s\n[exit code: 0]", 0));
    // Exit 0 but zero tests: the task done-test must fail with judge_done_test rules.
    w.link.set_command("cargo test", shell_ok("0 passed in 0.01s\n[exit code: 0]", 0));
    let tool = w.tool();
    let caller = w.caller();
    let r = tool.call(&w.ctx, &caller, "builder-01.1.1.40", &World::finish_args()).await;
    assert!(r.is_error, "{}", r.content);
    assert!(r.content.contains("pre-gate check `done-test` failed"), "{}", r.content);
    assert!(r.content.contains("ran no test") && r.content.contains("`blocked`"), "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Running);
    assert!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().is_empty());
    let pf = task.data.preflight.unwrap();
    assert_eq!(pf.state, PreflightState::Failed);
    let names: Vec<(&str, &str)> = pf.checks.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect();
    assert_eq!(names, [("unit", "pass"), ("done-test", "fail")]);
    let commands = w.link.commands_run();
    assert_eq!(commands, ["unit command", "cargo test"], "only the opted-in check and done-test ran");
    let told = format!("export CHECK_BASE={}\n", pf.base);
    let asked = w.link.execs.lock().unwrap().iter().any(|e| {
        let command = e.input["command"].as_str().unwrap_or_default();
        command.starts_with(&told) && plain(command) == "unit command"
    });
    assert!(asked && !pf.base.is_empty(), "it can see what the change is about");
    let ids = w.link.ids();
    let fp_unit = andaime_controller::run::repo::fingerprint("unit command");
    let fp_done = andaime_controller::run::repo::fingerprint("cargo test");
    assert!(ids.iter().any(|id| id.starts_with(&format!("builder-01.1.1.40.pf.check1-{fp_unit}"))), "{ids:?}");
    assert!(ids.iter().any(|id| id.starts_with(&format!("builder-01.1.1.40.pf.check3-{fp_done}"))), "{ids:?}");

    // With a real passing done-test the finish enters the gate and its counts feed the task.
    w.link.set_command("cargo test", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    let r = tool.call(&w.ctx, &caller, "builder-01.1.1.41", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(task.data.preflight.unwrap().state, PreflightState::Passed);
    assert_eq!(task.data.tests, Some(TestCounts { passed: 5, failed: 0 }));
}

/// A task whose test is the gate's own long check: nobody waits for it at `finish`.
#[tokio::test]
async fn a_done_test_that_is_a_long_check_of_the_gate_is_left_to_it() {
    let long = Check { timeout_secs: 900, ..check("ci", "sh ci.sh", false) };
    let w =
        world(gate(true, true, 300, CacheMode::Off, None), vec![long, check("unit", "unit", true)], "sh ci.sh").await;
    w.link.set_command("unit", shell_ok("3 passed in 0.01s\n[exit code: 0]", 0));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.40", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(w.link.commands_run(), ["unit"]);
}

/// A check that only `finish` runs stops a slip at once, and says nothing of a change that touches
/// only what it ignores. The gate does not know it.
#[tokio::test]
async fn a_check_for_finish_only_runs_there_and_not_for_files_it_ignores() {
    let quick = |ignore: &str| Check { ignore: vec![ignore.into()], ..check("quick", "quick tests", true) };
    let settings =
        |ignore: &str| GateSettings { at_finish: vec![quick(ignore)], ..gate(true, false, 300, CacheMode::Off, None) };
    // The commit changes `app.py`.
    let w = world(settings("docs/**"), vec![check("ci", "sh ci.sh", false)], "").await;
    w.link.set_command("quick tests", shell_ok("FAIL: tests/test_app.py\n[exit code: 1]", 1));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.42", &World::finish_args()).await;
    assert!(r.is_error && r.content.contains("pre-gate check `quick` failed"), "{}", r.content);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Running);
    w.link.set_command("quick tests", shell_ok("ok\n[exit code: 0]", 0));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.43", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.preflight.unwrap().state), (TaskState::Gate, PreflightState::Passed));
    let gate_checks: Vec<&str> = w.ctx.settings.checks.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(gate_checks, ["ci"]);

    let w = world(settings("*.py"), vec![check("ci", "sh ci.sh", false)], "").await;
    w.link.set_command("quick tests", shell_ok("FAIL: tests/test_app.py\n[exit code: 1]", 1));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.44", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    assert!(w.link.commands_run().is_empty(), "nothing it looks at changed: {:?}", w.link.commands_run());
}

/// Seen live: two of a builder's own tests failed, and all it was told was what git says of itself at
/// the end of the log. It ran the check eleven times and handed its finished work back as the
/// machine's fault.
#[tokio::test]
async fn a_failed_check_is_told_by_what_failed_and_not_by_the_end_of_its_log() {
    let hints = "hint: Using 'master' as the name for the initial branch.\nhint:\n".repeat(200);
    let log =
        format!("{hints}FAIL: tests/test_footer.py (exit 1)\nno column 'Rules' in the footer\n{hints}[exit code: 123]");
    let w = world(gate(true, false, 300, CacheMode::Off, None), vec![check("quick", "quick tests", true)], "").await;
    w.link.set_command("quick tests", shell_ok(&log, 123));
    w.link.set_on_main("quick tests", shell_ok("ok\n[exit code: 0]", 0));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.45", &World::finish_args()).await;
    assert!(r.is_error, "{}", r.content);
    for part in ["FAIL: tests/test_footer.py (exit 1)", "no column 'Rules' in the footer", "your own change breaks it"]
    {
        assert!(r.content.contains(part), "{part}\n---\n{}", r.content);
    }
    assert!(!r.content.contains("hint:"), "{}", r.content);
}

#[tokio::test]
async fn finish_preflight_disabled_is_byte_for_byte_today() {
    let w = world(GateSettings::default(), vec![check("build", "cargo build", true)], "cargo test").await;
    let exec_id = "builder-01.1.1.50";
    let r = w.tool().call(&w.ctx, &w.caller(), exec_id, &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1);
    assert!(task.data.preflight.is_none(), "disabled preflight stores nothing");
    assert_eq!(w.link.ids(), [format!("{exec_id}.commit")], "only the commit exec is sent");
}
