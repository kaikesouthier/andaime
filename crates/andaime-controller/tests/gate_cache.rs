//! W3 Phase 1: verified gate check cache, toolchain probe, MainTest environment provenance and
//! settle reuse against a real controller repository and a journal-answering fake worker.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::large_futures)]

use andaime_agent::{LadderConfig, Routes};
use andaime_controller::git::{MAIN, Repos};
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::settle::Settle;
use andaime_controller::run::gate::{ExecCall, Gate, GateError, GateExec, GateWorker, Step};
use andaime_controller::run::host::{LinkError, WorkerLink};
use andaime_controller::run::repo;
use andaime_controller::run::tools::FinishTool;
use andaime_controller::run::{
    CacheMode, Caller, Check, ControllerTool, GateSettings, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable,
};
use andaime_core::{ToolOutput, Usage, UsageRole};
use andaime_proto::Capabilities;

use andaime_store::{
    AgentState, AttemptState, CheckCacheEntry, CheckKey, EnvIdentity, GATE_CACHE_SCHEMA, GATE_CACHE_TTL_MS, GateState,
    MainTest, NewAgent, NewExec, NewTask, PreflightState, Store, TaskData, TaskState, TestCounts, now_ms,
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
}

/// A fake worker that answers from a journal by exec id and serves both the gate and preflight.
struct Fake {
    bare: Bare,
    workers: Mutex<Vec<String>>,
    journal: Mutex<HashMap<String, ToolOutput>>,
    ran: Mutex<Vec<ExecCall>>,
    worker: Mutex<Option<GateWorker>>,
    probe_output: Mutex<ToolOutput>,
    commands: Mutex<HashMap<String, ToolOutput>>,
    attempt_commands: Mutex<HashMap<String, ToolOutput>>,
    /// The second run of a check answers as the first one did.
    fails_twice: AtomicBool,
    /// What the second run of a check answers instead, whichever check it is.
    second_answer: Mutex<Option<ToolOutput>>,
    /// And a third run, if it is not the same.
    third_answer: Mutex<Option<ToolOutput>>,
    commit_sha: Mutex<String>,
    stop_on_command: Mutex<Option<(String, CancellationToken)>>,
    cancel_calls: Mutex<Vec<String>>,
}

fn gate_worker(boot_id: &str) -> GateWorker {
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
        labels: vec![],
        checkout_commit: true,
        verify_checkout: true,
        gate_cleanup: true,
        look: false,
        strained: false,
        leaves: false,
        ..GateWorker::default()
    }
}

fn shell_ok(content: &str, exit_code: i64) -> ToolOutput {
    ToolOutput::ok(content).with_metadata(json!({"exit_code": exit_code}))
}

impl Fake {
    fn new(bare: Bare, commit_sha: &str) -> Arc<Self> {
        Arc::new(Self {
            bare,
            workers: Mutex::new(vec!["controller-box".into(), "w-01".into()]),
            journal: Mutex::default(),
            ran: Mutex::default(),
            worker: Mutex::default(),
            probe_output: Mutex::new(shell_ok("toolchain A", 0)),
            commands: Mutex::default(),
            attempt_commands: Mutex::default(),
            fails_twice: AtomicBool::new(false),
            second_answer: Mutex::new(None),
            third_answer: Mutex::new(None),
            commit_sha: Mutex::new(commit_sha.to_owned()),
            stop_on_command: Mutex::default(),
            cancel_calls: Mutex::default(),
        })
    }

    fn set_command(&self, command: &str, out: ToolOutput) {
        self.commands.lock().unwrap().insert(command.to_owned(), out);
    }

    /// Makes `command` fail only in the merged attempt checkout, so a baseline check on main
    /// passes and the failure stays task-attributed.
    fn set_attempt_command(&self, command: &str, out: ToolOutput) {
        self.attempt_commands.lock().unwrap().insert(command.to_owned(), out);
    }

    fn set_probe(&self, out: ToolOutput) {
        *self.probe_output.lock().unwrap() = out;
    }

    fn procs(&self) -> Vec<ExecCall> {
        self.ran.lock().unwrap().clone()
    }

    fn shell_ids(&self, command: &str) -> Vec<String> {
        self.ran
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.tool == "shell" && c.input.get("command").and_then(Value::as_str) == Some(command))
            .map(|c| c.id.clone())
            .collect()
    }

    fn run_call(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap();
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                let (base, commit) = self.bare.merge(branch, gate_branch);
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["app.py"], "stat": " src/a.py | 1 +", "patch": "+the work", "truncated": false})
                    .to_string(),
            ),
            ("repo", "verify_checkout") => {
                let dir = call.input["dir"].as_str().unwrap_or_default();
                let commit = call.input["commit"].as_str().unwrap_or_default();
                let tree = call.input["tree"].as_str().unwrap_or_default();
                ToolOutput::ok(json!({"dir": dir, "head": commit, "tree": tree, "clean": true}).to_string())
            }
            ("repo", "checkout_commit") => {
                let dir = call.input["dir"].as_str().unwrap_or_default();
                let commit = call.input["commit"].as_str().unwrap_or_default();
                let tree = self.bare.rev(&format!("{commit}^{{tree}}"));
                ToolOutput::ok(json!({"dir": dir, "head": commit, "tree": tree, "clean": true}).to_string())
            }
            ("repo", "commit") => ToolOutput::ok(
                json!({"commit": *self.commit_sha.lock().unwrap(), "committed": true, "files": ["app.py"]}).to_string(),
            ),
            ("shell", _) => {
                let command = call.input["command"].as_str().unwrap_or_default().to_owned();
                if command == "pwd" {
                    return ToolOutput::ok(format!("/work/{}\n", call.cwd.as_deref().unwrap_or_default()));
                }
                if command == PROBE {
                    return self.probe_output.lock().unwrap().clone();
                }
                if call.cwd.as_deref().is_some_and(|c| c.ends_with(".againb"))
                    && let Some(out) = self.third_answer.lock().unwrap().clone()
                {
                    return out;
                }
                let is_again = |c: &str| c.ends_with(".again") || c.ends_with(".againb");
                if call.cwd.as_deref().is_some_and(is_again)
                    && let Some(out) = self.second_answer.lock().unwrap().clone()
                {
                    return out;
                }
                let again = self.fails_twice.load(Ordering::SeqCst);
                let has_the_change = |c: &str| c.starts_with("gate-attempts/") || (again && is_again(c));
                if call.cwd.as_deref().is_some_and(has_the_change)
                    && let Some(out) = self.attempt_commands.lock().unwrap().get(&command)
                {
                    return out.clone();
                }
                if let Some(out) = self.commands.lock().unwrap().get(&command) {
                    return out.clone();
                }
                if command == "pytest -q" || command == "cargo test" {
                    return ToolOutput::ok("5 passed in 0.01s\n[exit code: 0]").with_metadata(json!({"exit_code": 0}));
                }
                ToolOutput::ok(
                    "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\
                     [exit code: 0]",
                )
                .with_metadata(json!({"exit_code": 0}))
            }
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }

    fn journaled(&self, call: &ExecCall) -> ToolOutput {
        if let Some(out) = self.journal.lock().unwrap().get(&call.id) {
            return out.clone();
        }
        let call = &plain(call);
        self.ran.lock().unwrap().push(call.clone());
        let out = self.run_call(call);
        self.journal.lock().unwrap().insert(call.id.clone(), out.clone());
        // The worker stops the controller right after this command, as a shutdown does.
        let stop = {
            let mut stop = self.stop_on_command.lock().unwrap();
            if stop.as_ref().is_some_and(|(c, _)| c.as_str() == probe_command(call)) { stop.take() } else { None }
        };
        if let Some((_, token)) = stop {
            token.cancel();
        }
        out
    }
}

/// `call` without what is put around a check at `finish`.
fn plain(call: &ExecCall) -> ExecCall {
    let mut call = call.clone();
    let told = probe_command(&call).split_once('\n').filter(|(first, _)| first.starts_with("export CHECK_BASE="));
    let check = |around: &str| Some(around.split_once("\n(\n")?.1.rsplit_once("\n)\nCODE=")?.0.to_owned());
    if let Some(command) = told.and_then(|(_, around)| check(around)) {
        call.input["command"] = command.into();
    }
    call
}

fn probe_command(call: &ExecCall) -> &str {
    call.input.get("command").and_then(Value::as_str).unwrap_or_default()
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
        assert!(
            self.workers.lock().unwrap().contains(&call.worker),
            "the gate sent {} to a worker that cannot host it",
            call.id
        );
        Ok(self.journaled(&call))
    }

    async fn cancel_exec(&self, exec_id: &str) {
        self.cancel_calls.lock().unwrap().push(exec_id.to_owned());
    }
}

#[async_trait]
impl WorkerLink for Fake {
    fn online(&self) -> Vec<String> {
        self.workers.lock().unwrap().clone()
    }

    fn worker_caps(&self, worker: &str) -> Option<Capabilities> {
        let info = self.worker_info(worker)?;
        Some(Capabilities {
            os: info.os,
            arch: info.arch,
            tools: vec!["shell".into(), "repo".into()],
            boot_id: info.boot_id,
            shell_env_digest: info.shell_env_digest,
            checkout_commit: info.checkout_commit,
            verify_checkout: info.verify_checkout,
            ..Capabilities::default()
        })
    }

    async fn run(
        &self,
        exec: NewExec,
        sandbox: Option<andaime_proto::Sandbox>,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, LinkError> {
        assert!(sandbox.is_none(), "preflight and gate calls run as the worker");
        let call = ExecCall {
            worker: exec.worker_id,
            id: exec.id.unwrap_or_default(),
            tool: exec.tool,
            input: exec.input,
            cwd: exec.cwd,
            timeout: Duration::from_secs(u64::from(exec.timeout_secs)),
        };
        assert!(andaime_store::valid_exec_id(&call.id), "{}", call.id);
        if cancel.is_cancelled() {
            return Err(LinkError::Cancelled);
        }
        Ok(self.journaled(&call))
    }

    async fn cancel_exec(&self, exec_id: &str) {
        self.cancel_calls.lock().unwrap().push(exec_id.to_owned());
    }

    fn changes(&self) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
}

// ---- models (no audit model: the gate merges on its checks alone) ---------------------------------

struct NoAudit;

impl Models for NoAudit {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

// ---- the world -------------------------------------------------------------------------------------

struct World {
    _dir: tempfile::TempDir,
    ctx: RunCtx,
    store: Store,
    fake: Arc<Fake>,
    bare: Bare,
    gate_id: i64,
    task: String,
    task_commit: String,
    main: String,
}

struct WorldOpts {
    gate: GateSettings,
    checks: Vec<Check>,
    project_done_test: Option<String>,
    task_done_test: String,
    worker: Option<GateWorker>,
    /// Running and waiting in the gate (false: left running for a FinishTool preflight call).
    in_gate: bool,
    /// Task already merged, nothing in the gate (for settle).
    merged: bool,
}

impl WorldOpts {
    fn gate(checks: Vec<Check>, project_done_test: Option<&str>, task_done_test: &str) -> Self {
        Self {
            gate: GateSettings {
                cache: CacheMode::Run,
                toolchain_probe: Some(PROBE.into()),
                ..GateSettings::default()
            },
            checks,
            project_done_test: project_done_test.map(str::to_owned),
            task_done_test: task_done_test.to_owned(),
            worker: Some(gate_worker("boot-a")),
            in_gate: true,
            merged: false,
        }
    }
}

async fn world(opts: WorldOpts) -> World {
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
    let task_commit = bare.commit_file("task/T-001", &main, "app.py", "print('b')\n");

    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    let task = store
        .add_tasks(
            run_id,
            vec![NewTask {
                key: "a".into(),
                cluster: "core".into(),
                title: "task a".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData { done_test: opts.task_done_test.clone(), files: Vec::new(), ..TaskData::default() },
            }],
        )
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    let gate_id = if opts.merged {
        store.set_task_state(&task, TaskState::Merged, None).await.unwrap();
        0
    } else {
        store
            .upsert_agent(NewAgent { id: "builder-01".into(), run_id, cluster: "core".into(), role: "builder".into() })
            .await
            .unwrap();
        store.set_agent_work("builder-01", None, None).await.unwrap();
        store.set_agent_activity("builder-01", AgentState::Idle, "").await.unwrap();
        let data = TaskData {
            branch: "task/T-001".into(),
            worker: Some("w-01".into()),
            files: Vec::new(),
            done_test: opts.task_done_test.clone(),
            ..TaskData::default()
        };
        assert!(store.dispatch_task(&task, "builder-01", "w-01", data).await.unwrap());
        if opts.in_gate { store.gate_enter(run_id, &task).await.unwrap() } else { 0 }
    };

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: opts.project_done_test,
        checks: opts.checks,
        clusters: Vec::new(),
        exclude_workers: vec!["controller-box".into()],
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate: opts.gate,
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
        models: Arc::new(NoAudit),
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Fake::new(bare.clone(), &task_commit);
    *fake.worker.lock().unwrap() = opts.worker;
    World { _dir: dir, ctx, store, fake, bare, gate_id, task, task_commit, main }
}

impl World {
    fn gate(&self) -> Gate {
        Gate::new(self.ctx.clone(), Arc::clone(&self.fake) as Arc<dyn GateExec>)
    }

    fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    fn task_tree(&self) -> String {
        self.bare.rev(&format!("{}^{{tree}}", self.task_commit))
    }

    fn key(&self, slot: &str, command: &str, timeout_secs: u32, tree: &str, base: &str, env: &EnvIdentity) -> CheckKey {
        CheckKey {
            schema: GATE_CACHE_SCHEMA,
            run_id: self.ctx.run_id,
            project: "demo".into(),
            slot: slot.into(),
            tree_oid: tree.into(),
            base_oid: base.into(),
            command: command.into(),
            timeout_secs,
            env: env.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed(
        &self,
        slot: &str,
        command: &str,
        timeout_secs: u32,
        tree: &str,
        base: &str,
        env: &EnvIdentity,
        tests: Option<TestCounts>,
        detail: &str,
    ) -> CheckKey {
        let key = self.key(slot, command, timeout_secs, tree, base, env);
        let now = now_ms();
        let entry = CheckCacheEntry {
            key: key.key(),
            project: "demo".into(),
            run_id: self.ctx.run_id,
            slot: slot.into(),
            tree_oid: tree.into(),
            base_oid: base.into(),
            command: command.into(),
            timeout_secs,
            worker_id: env.worker_id.clone(),
            boot_id: env.boot_id.clone(),
            os: env.os.clone(),
            arch: env.arch.clone(),
            shell_env_digest: env.shell_env_digest.clone(),
            toolchain_digest: env.toolchain_digest.clone(),
            tests,
            detail: detail.into(),
            created_at: now,
            expires_at: now + GATE_CACHE_TTL_MS,
        };
        self.store.gate_cache_put(&entry).await.unwrap();
        key
    }
}

fn expected_env(boot_id: &str, probe_out: &ToolOutput) -> EnvIdentity {
    EnvIdentity {
        project: "demo".into(),
        worker_id: "w-01".into(),
        boot_id: boot_id.into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        shell_env_digest: "0123456789abcdef".into(),
        toolchain_digest: toolchain_digest(PROBE, probe_out),
    }
}

fn toolchain_digest(probe: &str, out: &ToolOutput) -> String {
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

fn check(name: &str, command: &str, timeout_secs: u32) -> Check {
    Check { name: name.into(), command: command.into(), timeout_secs, ..Check::default() }
}

fn finish_args() -> Value {
    json!({"summary": "done", "done": "it", "confidence": "high", "tests": "1 passed, 0 failed"})
}

// ---- tests ----------------------------------------------------------------------------------------

#[tokio::test]
async fn cache_hit_runs_no_shell_check_and_marks_the_check_cached() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], Some("pytest -q"), "cargo test")).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    let env = expected_env("boot-a", &probe_out);
    let tree = w.task_tree();
    let base = w.main.clone();
    w.seed(
        "check:build",
        "cargo build",
        600,
        &tree,
        &base,
        &env,
        Some(TestCounts { passed: 5, failed: 0 }),
        "5 passed, 0 failed",
    )
    .await;
    w.seed(
        "done-test",
        "cargo test",
        1800,
        &tree,
        &base,
        &env,
        Some(TestCounts { passed: 7, failed: 0 }),
        "7 passed, 0 failed",
    )
    .await;
    w.seed("project-test", "pytest -q", 1800, &tree, &base, &env, Some(TestCounts { passed: 9, failed: 0 }), "").await;

    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let ran = w.fake.procs();
    for command in ["cargo build", "cargo test", "pytest -q"] {
        assert!(w.fake.shell_ids(command).is_empty(), "cached `{command}` ran no shell: {ran:?}");
    }
    let probe_call =
        ran.iter().find(|c| c.tool == "shell" && c.input["command"] == PROBE).expect("the cache probe ran");
    assert!(probe_call.id.contains(".probe-"), "{}", probe_call.id);
    let pos = |needle: &str| ran.iter().position(|c| c.id.contains(needle)).unwrap_or(usize::MAX);
    assert!(
        pos(".merge") < pos(".verify.e") && pos(".verify.e") < pos(".probe-") && pos(".probe-") < pos(".diff"),
        "{:?}",
        ran.iter().map(|c| &c.id).collect::<Vec<_>>()
    );

    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let by_name = |name: &str| row.checks.iter().find(|c| c.name == name).cloned().unwrap_or_default();
    let build = by_name("build");
    assert_eq!((build.state.as_str(), build.cached, build.detail.as_str()), ("pass", true, "5 passed, 0 failed"));
    let done = by_name("done-test");
    assert_eq!((done.state.as_str(), done.cached, done.detail.as_str()), ("pass", true, "7 passed, 0 failed"));
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged);
    assert_eq!(
        task.data.tests,
        Some(TestCounts { passed: 7, failed: 0 }),
        "the cached done-test counts reach TaskData"
    );
    let verdict = w.store.main_test(w.ctx.run_id).await.unwrap().expect("main verdict");
    assert_eq!((verdict.passed, verdict.tests), (true, Some(TestCounts { passed: 9, failed: 0 })));
    assert_eq!(verdict.env, env.digest(), "the project done-test hit records the full environment digest");
    assert_eq!(w.store.test_samples(w.ctx.run_id).await.unwrap().last().map(|s| s.passing), Some(9));
}

#[tokio::test]
async fn preflight_passes_then_finish_enqueues_gate_and_cache_hits_when_merge_tree_and_base_match() {
    let mut opts = WorldOpts::gate(
        vec![Check {
            name: "build".into(),
            command: "cargo build".into(),
            timeout_secs: 600,
            pre_gate: true,
            ..Check::default()
        }],
        None,
        "",
    );
    opts.gate.pre_gate = true;
    opts.in_gate = false;
    let w = world(opts).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    w.fake.set_command("cargo build", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    let env = expected_env("boot-a", &probe_out);

    let caller = Caller {
        agent: "builder-01".into(),
        session: 1,
        role: andaime_agent::Role::Builder,
        task: Some(w.task.clone()),
    };
    let tool = FinishTool::new(Arc::clone(&w.fake) as Arc<dyn WorkerLink>);
    let r = tool.call(&w.ctx, &caller, "builder-01.1.1.60", &finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1);
    assert_eq!(task.data.preflight.unwrap().state, PreflightState::Passed);
    let key = w.key("check:build", "cargo build", 600, &w.task_tree(), &w.main, &env);
    assert!(w.store.gate_cache_get(&key.key()).await.unwrap().is_some(), "preflight wrote the verified cache entry");
    assert_eq!(w.fake.shell_ids("cargo build").len(), 1);

    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(
        w.fake.shell_ids("cargo build").len(),
        1,
        "the gate hit the preflight entry and ran no check shell: {:?}",
        w.fake.procs().iter().map(|c| &c.id).collect::<Vec<_>>()
    );
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let build = row.checks.iter().find(|c| c.name == "build").cloned().unwrap();
    assert_eq!((build.state.as_str(), build.cached), ("pass", true));
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged);
}

#[tokio::test]
async fn main_advancing_after_preflight_forces_gate_rerun() {
    let mut opts = WorldOpts::gate(
        vec![Check {
            name: "build".into(),
            command: "cargo build".into(),
            timeout_secs: 600,
            pre_gate: true,
            ..Check::default()
        }],
        None,
        "",
    );
    opts.gate.pre_gate = true;
    opts.in_gate = false;
    let w = world(opts).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    w.fake.set_command("cargo build", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    let caller = Caller {
        agent: "builder-01".into(),
        session: 1,
        role: andaime_agent::Role::Builder,
        task: Some(w.task.clone()),
    };
    let r = FinishTool::new(Arc::clone(&w.fake) as Arc<dyn WorkerLink>)
        .call(&w.ctx, &caller, "builder-01.1.1.61", &finish_args())
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(w.fake.shell_ids("cargo build").len(), 1, "preflight ran the check once");

    // Another commit moves main (same and then different tree): the merge base changes, so the
    // preflight entry's base OID can never match the gate's key.
    let new_main = w.bare.commit_file(MAIN, &w.main, "other.py", "print('main moved')\n");
    assert_ne!(new_main, w.main);
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.fake.shell_ids("cargo build").len(), 2, "the gate re-ran the check on the new base");
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let build = row.checks.iter().find(|c| c.name == "build").cloned().unwrap();
    assert_eq!((build.state.as_str(), build.cached), ("pass", false), "a moved main is a cache miss");
}

#[tokio::test]
async fn failed_timeout_and_skipped_results_are_not_cached() {
    let cases: [(&str, ToolOutput, Step); 3] = [
        ("failed", shell_ok("error: failed\n[exit code: 1]", 1), Step::Done),
        ("timed_out", ToolOutput::ok("timed out").with_metadata(json!({"timed_out": true})), Step::Done),
        ("broken", ToolOutput::ok("no exit code"), Step::Wait(String::new())),
    ];
    for (label, out, want) in cases {
        let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
        let probe_out = shell_ok("toolchain A", 0);
        w.fake.set_probe(probe_out.clone());
        // Fail only the merged attempt checkout so the baseline on main passes and the failure
        // stays attributed to the task (the non-pass must still never be cached).
        w.fake.set_attempt_command("cargo build", out);
        // What ran out of its time runs once more, and here that is no better.
        w.fake.fails_twice.store(true, Ordering::SeqCst);
        let mut gate = w.gate();
        let step = gate.step().await.unwrap();
        if let Step::Wait(_) = want {
            assert!(matches!(step, Step::Wait(_)), "{label}: {step:?}");
        } else {
            assert_eq!(step, want, "{label}");
        }
        let env = expected_env("boot-a", &probe_out);
        let key = w.key("check:build", "cargo build", 600, &w.task_tree(), &w.main, &env);
        assert!(
            w.store.gate_cache_get(&key.key()).await.unwrap().is_none(),
            "{label}: a non-pass check is never cached"
        );
        if label != "broken" {
            let runs = if label == "timed_out" { 3 } else { 2 };
            assert_eq!(w.fake.shell_ids("cargo build").len(), runs, "{label}: the merged check and its baseline ran");
        }
    }

    // A check that opted out of the cache runs but is never stored.
    let mut opts = WorldOpts::gate(
        vec![Check {
            name: "build".into(),
            command: "cargo build".into(),
            timeout_secs: 600,
            cache: Some(CacheMode::Off),
            ..Check::default()
        }],
        None,
        "",
    );
    opts.gate.cache = CacheMode::Run;
    let w = world(opts).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.fake.shell_ids("cargo build").len(), 1);
    assert_eq!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap(), 0, "an opted-out check is never cached");
}

#[tokio::test]
async fn toolchain_probe_change_or_failure_invalidates_cache() {
    // Same worker boot, same attempt: a changed probe output changes the env tag and cache key,
    // so the check re-runs and a second entry is stored under the new environment.
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "cargo test")).await;
    let probe_a = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_a.clone());
    w.fake.set_command("cargo build", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    *w.fake.stop_on_command.lock().unwrap() = Some(("cargo build".into(), w.ctx.shutdown.clone()));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Stopped, "stopped after the first check ran and cached");
    let probe_ids_a = w.fake.shell_ids(PROBE);
    let check_ids_a = w.fake.shell_ids("cargo build");
    assert_eq!((probe_ids_a.len(), check_ids_a.len()), (1, 1), "{probe_ids_a:?} {check_ids_a:?}");
    let env_a = expected_env("boot-a", &probe_a);
    let key_a = w.key("check:build", "cargo build", 600, &w.task_tree(), &w.main, &env_a);
    assert!(w.store.gate_cache_get(&key_a.key()).await.unwrap().is_some(), "probe A entry exists");

    let probe_b = shell_ok("toolchain B", 0);
    w.fake.set_probe(probe_b.clone());
    let ctx = RunCtx { shutdown: CancellationToken::new(), ..w.ctx.clone() };
    let mut gate = Gate::new(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let probe_ids = w.fake.shell_ids(PROBE);
    let check_ids = w.fake.shell_ids("cargo build");
    assert_eq!(probe_ids.len(), 2, "the probe ran again after the restart: {probe_ids:?}");
    assert_ne!(probe_ids[0], probe_ids[1], "each probe run has a fresh id");
    assert_eq!(check_ids.len(), 2, "a toolchain change re-ran the check: {check_ids:?}");
    assert_ne!(check_ids[0], check_ids[1], "the check exec id carries the new toolchain tag");
    let env_b = expected_env("boot-a", &probe_b);
    let key_b = w.key("check:build", "cargo build", 600, &w.task_tree(), &w.main, &env_b);
    assert!(w.store.gate_cache_get(&key_b.key()).await.unwrap().is_some(), "probe B entry exists");
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged);

    // A failed probe disables the cache: checks run with the base (non-probe) env tag and nothing
    // is cached.
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("probe failed", 1));
    w.fake.set_command("cargo build", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.fake.shell_ids(PROBE).len(), 1, "the probe ran once");
    let base_env = EnvIdentity {
        project: "demo".into(),
        worker_id: "w-01".into(),
        boot_id: "boot-a".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        shell_env_digest: "0123456789abcdef".into(),
        toolchain_digest: String::new(),
    };
    let expected =
        format!("gate.T-001.{}.0.check0-{}.e{}", w.gate_id, repo::fingerprint("cargo build"), base_env.tag());
    assert_eq!(w.fake.shell_ids("cargo build"), [expected], "a failed probe leaves the base env tag");
    assert_eq!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap(), 0, "nothing cached with a failed probe");
}

#[test]
fn cache_hit_requires_every_key_component() {
    let env = EnvIdentity {
        project: "demo".into(),
        worker_id: "w-01".into(),
        boot_id: "boot-a".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        shell_env_digest: "0123456789abcdef".into(),
        toolchain_digest: "fedcba9876543210".into(),
    };
    let base = CheckKey {
        schema: GATE_CACHE_SCHEMA,
        run_id: 1,
        project: "demo".into(),
        slot: "check:build".into(),
        tree_oid: "t".repeat(40),
        base_oid: "b".repeat(40),
        command: "cargo build".into(),
        timeout_secs: 600,
        env,
    };
    let key = base.key();
    for mutate in [
        (|c: &mut CheckKey| c.schema += 1) as fn(&mut CheckKey),
        |c: &mut CheckKey| c.run_id += 1,
        |c: &mut CheckKey| c.project.push('x'),
        |c: &mut CheckKey| c.slot.push('x'),
        |c: &mut CheckKey| c.tree_oid.push('x'),
        |c: &mut CheckKey| c.base_oid.push('x'),
        |c: &mut CheckKey| c.command.push('x'),
        |c: &mut CheckKey| c.timeout_secs += 1,
        |c: &mut CheckKey| c.env.project.push('x'),
        |c: &mut CheckKey| c.env.worker_id.push('x'),
        |c: &mut CheckKey| c.env.boot_id.push('x'),
        |c: &mut CheckKey| c.env.os.push('x'),
        |c: &mut CheckKey| c.env.arch.push('x'),
        |c: &mut CheckKey| c.env.shell_env_digest.push('x'),
        |c: &mut CheckKey| c.env.toolchain_digest.push('x'),
    ] {
        let mut changed = base.clone();
        mutate(&mut changed);
        assert_ne!(changed.key(), key, "a changed component must miss");
    }
}

#[tokio::test]
async fn main_test_reused_only_with_matching_environment() {
    // Same environment: the stored verdict is reused after checkout+probe with no done-test shell
    // and no second sample.
    let mut opts = WorldOpts::gate(Vec::new(), Some("pytest -q"), "cargo test");
    opts.merged = true;
    let w = world(opts).await;
    let probe_a = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_a.clone());
    let env_a = expected_env("boot-a", &probe_a);
    let seeded = MainTest {
        commit: w.main.clone(),
        passed: true,
        tests: Some(TestCounts { passed: 5, failed: 0 }),
        detail: String::new(),
        at: 1,
        env: env_a.digest(),
    };
    w.store.record_main_test(w.ctx.run_id, &seeded).await.unwrap();
    assert_eq!(w.store.test_samples(w.ctx.run_id).await.unwrap().len(), 1);
    let mut gate = w.gate();
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    assert!(w.fake.shell_ids("pytest -q").is_empty(), "no project-test shell ran: {:?}", w.fake.procs());
    assert_eq!(w.fake.shell_ids(PROBE).len(), 1, "the environment probe still ran");
    assert_eq!(w.store.test_samples(w.ctx.run_id).await.unwrap().len(), 1, "reuse records no second sample");
    assert_eq!(w.store.main_test(w.ctx.run_id).await.unwrap(), Some(seeded));

    // Changed worker boot: the stored env digest does not match, so settle re-runs the done-test
    // and records a new verdict with the new environment.
    let mut opts = WorldOpts::gate(Vec::new(), Some("pytest -q"), "cargo test");
    opts.merged = true;
    opts.worker = Some(gate_worker("boot-b"));
    let w = world(opts).await;
    let probe_b = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_b.clone());
    let stale = MainTest {
        commit: w.main.clone(),
        passed: true,
        tests: Some(TestCounts { passed: 5, failed: 0 }),
        detail: String::new(),
        at: 1,
        env: env_a.digest(),
    };
    w.store.record_main_test(w.ctx.run_id, &stale).await.unwrap();
    let mut gate = w.gate();
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    assert_eq!(w.fake.shell_ids("pytest -q").len(), 1, "a rebooted worker re-runs the done-test");
    let fresh = w.store.main_test(w.ctx.run_id).await.unwrap().unwrap();
    assert_eq!(fresh.env, expected_env("boot-b", &probe_b).digest());
    assert_eq!(w.store.test_samples(w.ctx.run_id).await.unwrap().len(), 2);

    // Changed probe output on the same boot also misses.
    let mut opts = WorldOpts::gate(Vec::new(), Some("pytest -q"), "cargo test");
    opts.merged = true;
    let w = world(opts).await;
    let probe_new = shell_ok("toolchain B", 0);
    w.fake.set_probe(probe_new.clone());
    let stale = MainTest {
        commit: w.main.clone(),
        passed: true,
        tests: Some(TestCounts { passed: 5, failed: 0 }),
        detail: String::new(),
        at: 1,
        env: env_a.digest(),
    };
    w.store.record_main_test(w.ctx.run_id, &stale).await.unwrap();
    let mut gate = w.gate();
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    assert_eq!(w.fake.shell_ids("pytest -q").len(), 1, "a changed toolchain re-runs the done-test");
    let fresh = w.store.main_test(w.ctx.run_id).await.unwrap().unwrap();
    assert_eq!(fresh.env, expected_env("boot-a", &probe_new).digest());

    // Cache off: the commit-only fast path reuses the verdict without any worker call.
    let mut opts = WorldOpts::gate(Vec::new(), Some("pytest -q"), "cargo test");
    opts.merged = true;
    opts.gate.cache = CacheMode::Off;
    opts.gate.toolchain_probe = None;
    let w = world(opts).await;
    let verdict = MainTest {
        commit: w.main.clone(),
        passed: true,
        tests: Some(TestCounts { passed: 4, failed: 0 }),
        detail: String::new(),
        at: 1,
        env: String::new(),
    };
    w.store.record_main_test(w.ctx.run_id, &verdict).await.unwrap();
    let mut gate = w.gate();
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    assert!(w.fake.procs().is_empty(), "cache off keeps the commit-only reuse: {:?}", w.fake.procs());
    assert_eq!(w.store.main_test(w.ctx.run_id).await.unwrap(), Some(verdict));
}

#[tokio::test]
async fn main_test_env_is_recorded_with_the_merges_project_done_test() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], Some("pytest -q"), "cargo test")).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    let env = expected_env("boot-a", &probe_out);
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let main = w.main();
    let verdict = w.store.main_test(w.ctx.run_id).await.unwrap().expect("main verdict");
    assert_eq!(verdict.commit, main);
    assert!(verdict.passed);
    assert_eq!(verdict.tests, Some(TestCounts { passed: 5, failed: 0 }));
    assert_eq!(verdict.env, env.digest(), "the project's done-test records the full environment digest");

    // `same_test`: the task's done-test is the project's; the verdict still records the digest.
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], Some("pytest -q"), "pytest -q")).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    let env = expected_env("boot-a", &probe_out);
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let verdict = w.store.main_test(w.ctx.run_id).await.unwrap().expect("main verdict");
    assert!(verdict.passed);
    assert_eq!(verdict.tests, Some(TestCounts { passed: 5, failed: 0 }));
    assert_eq!(verdict.env, env.digest(), "the same_test branch records the environment digest");
}

#[tokio::test]
async fn legacy_worker_without_boot_id_never_caches() {
    let mut opts = WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "");
    opts.worker = None;
    let w = world(opts).await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert!(w.fake.shell_ids(PROBE).is_empty(), "no probe on a legacy worker");
    let expected = format!("gate.T-001.{}.0.check0-{}", w.gate_id, repo::fingerprint("cargo build"));
    assert_eq!(w.fake.shell_ids("cargo build"), [expected], "legacy exec ids stay unchanged");
    assert_eq!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap(), 0, "a legacy worker never caches");

    // Cache off on a new worker: no probe, no cache writes, env-tagged ids stay.
    let mut opts = WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "");
    opts.gate.cache = CacheMode::Off;
    opts.gate.toolchain_probe = None;
    let w = world(opts).await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert!(w.fake.shell_ids(PROBE).is_empty(), "cache off runs no probe");
    let id = w.fake.shell_ids("cargo build").remove(0);
    assert!(id.starts_with(&format!("gate.T-001.{}.0.check0-", w.gate_id)) && id.contains(".e"), "{id}");
    assert_eq!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap(), 0);
}

// ---- fast feedback, typed failures, baseline attribution and preflight reuse ----------------------

#[tokio::test]
async fn done_test_first_fails_fast_and_environment_faults_are_not_charged() {
    let done = "python3 -m pytest tests/test_a.py";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_command(done, shell_ok("/usr/bin/python3: No module named pytest\n[exit code: 1]", 1));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert!(w.fake.shell_ids("cargo build").is_empty(), "the cheap done-test failed before the full project check ran");
    assert_eq!(w.fake.shell_ids(done).len(), 1, "the task done-test ran once");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(
        (task.state, task.data.send_backs),
        (TaskState::SentBack, 0),
        "an environment fault is handed back without charging the task"
    );
    let reason = w.store.gate_reason(&w.task).await.unwrap().unwrap();
    assert!(
        reason.contains("could not run in the gate environment") && reason.contains("env_missing_module"),
        "{reason}"
    );
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let build = row.checks.iter().find(|c| c.name == "build").unwrap();
    assert_eq!(build.state, "queued", "no configured check ran after the done-test failed");
    let done_check = row.checks.iter().find(|c| c.name == "done-test").unwrap();
    assert_eq!(done_check.state, "fail");
    let attempts = w.store.gate_attempts(row.id).await.unwrap();
    let last = attempts.last().unwrap();
    assert_eq!((last.state, last.cause.as_str()), (AttemptState::SentBack, "env_missing_module"));
    assert_eq!(
        w.store.gate_failure_of_task(&w.task).await.unwrap(),
        Some(("environment".into(), "env_missing_module".into())),
        "the typed class and cause are persisted in task data for lifecycle recovery"
    );
    let events = w.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("sent back by the gate (environment fault)")), "{events:?}");
}

#[tokio::test]
async fn unittest_done_test_counts_are_parsed_into_task_data() {
    let done = "python3 -m unittest tests.test_a";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_command(done, shell_ok("....\nRan 3 tests in 0.002s\n\nOK\n[exit code: 0]", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged);
    assert_eq!(task.data.tests, Some(TestCounts { passed: 3, failed: 0 }));
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let done_check = row.checks.iter().find(|c| c.name == "done-test").unwrap();
    assert_eq!((done_check.state.as_str(), done_check.detail.as_str()), ("pass", "3 passed, 0 failed"));
}

#[tokio::test]
async fn placeholder_done_test_is_rejected_before_any_check_and_not_charged() {
    let done = "python3 -c \"import sys; sys.exit(0 if 'T-2698 reissue placeholder' else 1)\"";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert!(w.fake.shell_ids("cargo build").is_empty(), "no configured check ran");
    assert!(w.fake.shell_ids(done).is_empty(), "the placeholder never ran as a test");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(
        (task.state, task.data.send_backs),
        (TaskState::SentBack, 0),
        "a packet fault is not charged to the task"
    );
    let reason = w.store.gate_reason(&w.task).await.unwrap().unwrap();
    assert!(reason.contains("not a real test"), "{reason}");
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let attempts = w.store.gate_attempts(row.id).await.unwrap();
    let last = attempts.last().unwrap();
    assert_eq!((last.state, last.cause.as_str()), (AttemptState::SentBack, "packet_invalid_noop_done_test"));
    assert_eq!(
        w.store.gate_failure_of_task(&w.task).await.unwrap(),
        Some(("packet_invalid".into(), "packet_invalid_noop_done_test".into()))
    );
}

#[tokio::test]
async fn task_done_test_equal_to_a_configured_check_runs_once() {
    let mut opts = WorldOpts::gate(vec![check("ci", "sh ./ci.sh", 600)], None, "sh ./ci.sh");
    opts.gate.cache = CacheMode::Off;
    opts.gate.toolchain_probe = None;
    let w = world(opts).await;
    w.fake.set_command(
        "sh ./ci.sh",
        shell_ok("test result: ok. 4 passed; 0 failed; finished in 0.01s\n[exit code: 0]", 0),
    );
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.fake.shell_ids("sh ./ci.sh").len(), 1, "the duplicated done-test/check command runs once");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged);
    assert_eq!(task.data.tests, Some(TestCounts { passed: 4, failed: 0 }));
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let by_name = |name: &str| row.checks.iter().find(|c| c.name == name).cloned().unwrap();
    assert_eq!((by_name("ci").state.as_str(), by_name("done-test").state.as_str()), ("pass", "pass"));
    assert_eq!(by_name("done-test").detail, "4 passed, 0 failed");
}

/// What a check prints when one test of many fails and the script goes on: the failing test is
/// buried under the lines of those that passed after it.
fn buried_failure() -> ToolOutput {
    let mut log = String::from("FAIL: tests/test_tokens.sh: expected 3 tokens, got 2\n");
    for i in 0..2000 {
        log.push_str(&format!("PASS: tests/test_case_{i}.sh\n"));
    }
    log.push_str("1 of 2001 tests failed\n[exit code: 101]");
    shell_ok(&log, 101)
}

/// The builder is told which check failed, how it ended and which test did it, not only the
/// last lines of the output.
#[tokio::test]
async fn a_sent_back_check_names_the_failing_test_and_the_exit_code() {
    let w = world(WorldOpts::gate(vec![check("ci", "sh ./ci.sh", 600)], None, "")).await;
    w.fake.set_attempt_command("sh ./ci.sh", buried_failure());
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::SentBack);
    let reason = w.store.gate_reason(&w.task).await.unwrap().unwrap();
    assert!(reason.contains("The check `ci` failed") && reason.contains("exit code 101"), "{reason}");
    assert!(reason.contains("tests/test_tokens.sh: expected 3 tokens, got 2"), "{reason}");
    assert!(reason.len() < 8000, "the report is bounded: {} bytes", reason.len());
}

/// A check with the project's done-test as its command answers for main as well: one run on the
/// merged tree sends the work on, records main's verdict and lets the run settle.
#[tokio::test]
async fn a_check_equal_to_the_projects_done_test_runs_once_and_answers_for_main() {
    let w = world(WorldOpts::gate(vec![check("ci", "sh ./ci.sh", 600)], Some(" sh ./ci.sh"), "")).await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let test = w.store.main_test(w.ctx.run_id).await.unwrap().expect("main's verdict is recorded with the merge");
    assert_eq!((test.commit, test.passed), (w.main(), true));
    assert_eq!(test.tests, Some(TestCounts { passed: 5, failed: 0 }));
    assert_eq!(gate.settle().await.unwrap(), Settle::Done, "the run ends on that verdict");
    let ran = w.fake.procs().into_iter().filter(|c| probe_command(c).contains("ci.sh")).count();
    assert_eq!(ran, 1, "the same command ran once on the same tree");
}

/// The check passes by its exit code; as the done-test of main it also has to have run a test.
#[tokio::test]
async fn a_check_that_ran_no_test_is_no_green_main() {
    let w = world(WorldOpts::gate(vec![check("ci", "sh ./ci.sh", 600)], Some("sh ./ci.sh"), "")).await;
    w.fake.set_command("sh ./ci.sh", shell_ok("0 passed in 0.01s\n[exit code: 0]", 0));
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged, "the check itself passed");
    let test = w.store.main_test(w.ctx.run_id).await.unwrap().unwrap();
    assert_eq!((test.passed, test.detail.as_str()), (false, "it ran no test"));
}

/// The same for a verdict that comes from the gate's cache.
#[tokio::test]
async fn a_remembered_check_answers_for_main_too() {
    let w = world(WorldOpts::gate(vec![check("ci", "sh ./ci.sh", 600)], Some("sh ./ci.sh"), "")).await;
    let env = expected_env("boot-a", &shell_ok("toolchain A", 0));
    let counts = TestCounts { passed: 7, failed: 0 };
    w.seed("check:ci", "sh ./ci.sh", 600, &w.task_tree(), &w.main, &env, Some(counts), "7 passed, 0 failed").await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert!(w.fake.shell_ids("sh ./ci.sh").is_empty(), "nothing ran");
    let test = w.store.main_test(w.ctx.run_id).await.unwrap().unwrap();
    assert_eq!((test.commit, test.passed, test.tests), (w.main(), true, Some(counts)));
    assert_eq!(test.env, env.digest(), "under the environment the verdict was found in");
}

/// Main was found green by the merge that made it. A task whose check then fails is at fault, and
/// main is not tested again to know it.
#[tokio::test]
async fn a_main_already_known_green_is_not_tested_again() {
    let w = world(WorldOpts::gate(vec![check("ci", "sh ./ci.sh", 600)], Some("sh ./ci.sh"), "")).await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let green = w.main();
    let new = NewTask {
        key: "b".into(),
        cluster: "core".into(),
        title: "task b".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData::default(),
    };
    let task = w.store.add_tasks(w.ctx.run_id, vec![new]).await.unwrap().unwrap().remove(0);
    let branch = format!("task/{task}");
    w.bare.commit_file(&branch, &green, "b.py", "print('c')\n");
    let data = TaskData { branch, ..TaskData::default() };
    assert!(w.store.claim_task(&task, "builder-02", data).await.unwrap());
    w.store.gate_enter(w.ctx.run_id, &task).await.unwrap();
    w.fake.set_attempt_command("sh ./ci.sh", buried_failure());
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let sent = w.store.task(&task).await.unwrap().unwrap();
    assert_eq!((sent.state, sent.data.send_backs), (TaskState::SentBack, 1));
    assert_eq!(w.fake.shell_ids("sh ./ci.sh").len(), 2, "one run for each task and none for main");
}

/// What is on main passed its checks before it landed, and the gate's own records say so: a task whose
/// check fails after that is at fault, and main is not tested to know it. On a machine that is not
/// the same any more the records say nothing, so main is.
#[tokio::test]
async fn a_main_that_passed_as_it_landed_is_not_tested_again_without_the_cache() {
    let mut opts = WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "");
    opts.gate = GateSettings::default();
    let w = world(opts).await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged);
    let mut fails = async |name: &str| {
        // Each in its own way: what fails alike with two tasks is run again.
        w.fake.set_attempt_command("cargo build", shell_ok(&format!("error: {name}.py is broken\n[exit code: 1]"), 1));
        let before = w.fake.shell_ids("cargo build").len();
        let task = another_task(&w, name).await;
        assert_eq!(gate.step().await.unwrap(), Step::Done);
        assert_eq!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::SentBack);
        w.fake.shell_ids("cargo build").len() - before
    };
    assert_eq!(fails("b").await, 1, "the task's own run");
    let changed = GateWorker { shell_env_digest: "another shell".into(), ..gate_worker("boot-b") };
    *w.fake.worker.lock().unwrap() = Some(changed);
    assert_eq!(fails("c").await, 2, "and one on main");
}

/// No attempt of a done-test with an open quote can pass: the packet goes back before a worker
/// or a slot is used, and the task is not charged.
#[tokio::test]
async fn a_done_test_that_is_no_shell_command_never_costs_an_attempt() {
    let done = "python3 -c 'import app";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::SentBack, 0));
    assert!(w.store.gate_attempts(w.gate_id).await.unwrap().is_empty(), "no attempt was made");
    assert!(w.fake.procs().is_empty(), "no worker was asked");
    let reason = w.store.gate_reason(&w.task).await.unwrap().unwrap();
    assert!(reason.contains("not a valid command") && reason.contains(done), "{reason}");
    assert_eq!(
        w.store.gate_failure_of_task(&w.task).await.unwrap(),
        Some(("packet_invalid".into(), "packet_invalid_done_test_syntax".into()))
    );
}

/// The same for code Python cannot read, and the builder is told how to hand it back.
#[tokio::test]
async fn a_done_test_python_cannot_read_never_costs_an_attempt() {
    let done = "python3 -c 'import app; try: app.run() finally: app.stop()'";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::SentBack, 0));
    assert!(w.fake.procs().is_empty(), "no worker was asked");
    let reason = w.store.gate_reason(&w.task).await.unwrap().unwrap();
    assert!(reason.contains("Python takes no `try`") && reason.contains("outcome `blocked`"), "{reason}");
}

/// What only Python can tell: it could not parse the code the command gives it.
#[tokio::test]
async fn a_done_test_python_calls_invalid_is_the_packets_fault() {
    let done = "python3 -c 'import app; assert app.run('";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    let log = "  File \"<string>\", line 1\n    import app; assert app.run(\n                              ^\nSyntaxError: '(' was never closed\n[exit code: 1]";
    w.fake.set_command(done, shell_ok(log, 1));
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::SentBack, 0));
    let reason = w.store.gate_reason(&w.task).await.unwrap().unwrap();
    assert!(reason.contains("'(' was never closed"), "{reason}");
}

/// What only the shell can tell: it could not parse the command, so the packet is at fault.
#[tokio::test]
async fn a_done_test_the_shell_cannot_parse_is_the_packets_fault() {
    let done = "if test -f app.py; then python3 -m unittest";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    let log = "/bin/bash: -c: line 2: syntax error: unexpected end of file\n[exit code: 2]";
    w.fake.set_command(done, shell_ok(log, 2));
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::SentBack, 0));
    assert!(w.fake.shell_ids("cargo build").is_empty(), "no check ran after it");
    assert_eq!(
        w.store.gate_failure_of_task(&w.task).await.unwrap(),
        Some(("packet_invalid".into(), "packet_invalid_done_test_syntax".into()))
    );
}

#[tokio::test]
async fn baseline_red_main_is_not_charged_cached_and_retried() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    w.fake.set_command("cargo build", shell_ok("error: baseline red\n[exit code: 1]", 1));
    let mut gate = w.gate();
    let step = gate.step().await.unwrap();
    assert!(
        matches!(&step, Step::Wait(why) if why.contains("fails on the base main tree")),
        "a check failing on main too is attributed to the baseline: {step:?}"
    );
    let entry = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    assert_eq!(entry.state, GateState::Checking, "the entry stays in the gate for a retry");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(
        (task.state, task.data.send_backs),
        (TaskState::Gate, 0),
        "baseline red main is never charged to the task"
    );
    assert_eq!(w.store.gate_failure_of_task(&w.task).await.unwrap(), None, "task data is untouched");
    let attempts = w.store.gate_attempts(entry.id).await.unwrap();
    let last = attempts.last().unwrap();
    assert_eq!((last.state, last.cause.as_str()), (AttemptState::Superseded, "baseline_red_main"));
    assert_eq!(w.fake.shell_ids("cargo build").len(), 2, "the merged check and one baseline run on main");
    let events = w.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title == "gate.baseline_red_main"), "{events:?}");

    // The baseline verdict is cached by exact main tree, check, command, timeout and environment:
    // the next attempt on the same main runs only the merged check.
    assert!(matches!(gate.step().await.unwrap(), Step::Wait(_)));
    assert_eq!(w.fake.shell_ids("cargo build").len(), 3, "the cached baseline verdict avoided a second baseline run");
    let env = expected_env("boot-a", &probe_out);
    let key = w.key("check:build", "cargo build", 600, &w.task_tree(), &w.main, &env);
    assert!(w.store.gate_cache_get(&key.key()).await.unwrap().is_none(), "the failing check is never cached as a pass");
    assert!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap() >= 1, "the baseline verdict row is cached");
}

/// A build that runs out of time on a busy worker says nothing about main when the same tree
/// passed before: nobody is told that main is broken, and nobody is asked to repair it.
#[tokio::test]
async fn a_check_main_passed_before_and_fails_here_is_the_workers_fault() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    let probe_out = shell_ok("toolchain A", 0);
    w.fake.set_probe(probe_out.clone());
    // Another worker passed main's tree, as the gate does before anything lands.
    let main_tree = w.ctx.repos.tree("demo", &w.main).await.unwrap();
    let elsewhere = expected_env("boot-b", &probe_out);
    let key = w.key("check:build", "cargo build", 600, &main_tree, &w.main, &elsewhere);
    let now = andaime_store::now_ms();
    w.store
        .gate_baseline_put(
            &key.key(),
            "demo",
            w.ctx.run_id,
            "check:build",
            &main_tree,
            "cargo build",
            600,
            &elsewhere,
            true,
            "",
            now,
            now + 60_000,
        )
        .await
        .unwrap();
    w.fake.set_command("cargo build", shell_ok("TimeoutExpired: npm run build\n[exit code: 1]", 1));
    let mut gate = w.gate();
    assert!(!matches!(gate.step().await.unwrap(), Step::Done), "it is tried again");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::Gate, 0), "the task is not charged");
    let attempts = w.store.gate_attempts(w.gate_id).await.unwrap();
    let last = attempts.last().unwrap();
    assert_eq!((last.state, last.cause.as_str()), (AttemptState::Superseded, "worker_fault"));
    let events = w.store.recent_events(50).await.unwrap();
    assert!(events.iter().all(|e| e.title != "gate.baseline_red_main"), "{events:?}");

    // The failure was not kept as main's, so main is asked again when it fails again.
    let runs = w.fake.shell_ids("cargo build").len();
    let _ = gate.step().await.unwrap();
    assert_eq!(w.fake.shell_ids("cargo build").len(), runs + 2);
}

#[tokio::test]
async fn task_caused_check_failure_still_sends_back_when_the_baseline_passes() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command("cargo build", shell_ok("error: task broke it\n[exit code: 1]", 1));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::SentBack, 1));
    let attempts = w.store.gate_attempts(w.gate_id).await.unwrap();
    let last = attempts.last().unwrap();
    assert_eq!((last.state, last.cause.as_str()), (AttemptState::SentBack, "check"));
    assert_eq!(w.store.gate_failure_of_task(&w.task).await.unwrap(), Some(("task_code".into(), "check".into())));
    assert_eq!(
        w.fake.shell_ids("cargo build").len(),
        2,
        "the baseline ran on main (and passed) before the task was charged"
    );
}

/// What a suite says when its panel test failed.
fn panel_test_failed() -> ToolOutput {
    let said = "PASS: tests/test_site.py\nFAIL: tests/test_panel.py (exit 1)\n  AssertionError: 1 != 0\n[exit code: 1]";
    shell_ok(said, 1)
}

/// Another task of the world in the gate, with a change of its own.
async fn another_task(w: &World, name: &str) -> String {
    another_task_that_changed(w, name, &[]).await
}

/// The same, whose agent said at its finish which files it `changed`.
async fn another_task_that_changed(w: &World, name: &str, changed: &[&str]) -> String {
    let file = format!("{name}.py");
    let new = NewTask {
        key: name.into(),
        cluster: "core".into(),
        title: format!("task {name}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData { files: vec![file.clone()], ..TaskData::default() },
    };
    let task = w.store.add_tasks(w.ctx.run_id, vec![new]).await.unwrap().unwrap().remove(0);
    let branch = format!("task/{task}");
    w.bare.commit_file(&branch, &w.main, &file, "print('c')\n");
    let agent = format!("builder-{name}");
    let row = NewAgent { id: agent.clone(), run_id: w.ctx.run_id, cluster: "core".into(), role: "builder".into() };
    w.store.upsert_agent(row).await.unwrap();
    w.store.set_agent_work(&agent, None, None).await.unwrap();
    w.store.set_agent_activity(&agent, AgentState::Idle, "").await.unwrap();
    // The first task of the world names no files, so while it is open it holds them all.
    w.store.set_task_state(&w.task, TaskState::Merged, None).await.unwrap();
    let data = TaskData { branch, worker: Some("w-01".into()), files: vec![file], ..TaskData::default() };
    assert!(w.store.dispatch_task(&task, &agent, "w-01", data).await.unwrap());
    let mut data = w.store.task(&task).await.unwrap().unwrap().data;
    data.actual_files = changed.iter().map(|file| (*file).to_owned()).collect();
    w.store.set_task_data(&task, &data).await.unwrap();
    w.store.gate_enter(w.ctx.run_id, &task).await.unwrap();
    task
}

/// The same test fails for two tasks that have nothing to do with each other. The first one is
/// blamed, for nothing speaks against it. The second one's check runs again on the same files and
/// passes: it lands. The machine has the test repaired by itself, and asks nobody.
#[tokio::test]
async fn a_check_that_fails_by_chance_runs_again_and_nobody_is_sent_back() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command("cargo build", panel_test_failed());
    let mut events = w.ctx.events.subscribe();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::SentBack);
    assert_eq!(w.fake.shell_ids("cargo build").len(), 2, "the check, and main alone");

    for name in ["b", "c"] {
        let before = w.fake.shell_ids("cargo build").len();
        let task = another_task(&w, name).await;
        assert_eq!(gate.step().await.unwrap(), Step::Done);
        let row = w.store.task(&task).await.unwrap().unwrap();
        assert_eq!((row.state, row.data.send_backs), (TaskState::Merged, 0), "{name}");
        let ran = w.fake.shell_ids("cargo build");
        assert_eq!(ran.len(), before + 2, "the check, and once more: {ran:?}");
        assert!(ran.last().unwrap().contains(".again0."), "{ran:?}");
        let checks = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0).checks;
        let build = checks.iter().find(|c| c.name == "build").unwrap();
        assert!(build.state == "pass" && build.detail.contains("tests/test_panel.py"), "{build:?}");
    }
    let titles = w.store.recent_events(50).await.unwrap();
    assert_eq!(titles.iter().filter(|e| e.title == "A check failed by chance").count(), 2);
    let mut asked = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let andaime_controller::run::RunEvent::Escalation { agent, reason } = event
            && agent == "gate"
        {
            asked.push(reason);
        }
    }
    assert!(asked.is_empty(), "{asked:?}");
}

/// Seen live: of 48 hours that a check of twenty minutes ran, 20 were second runs, to hear again of one file.
/// A check that can run a part of its tests is told which ones, on the same files as on main.
#[tokio::test]
async fn only_the_test_files_that_failed_run_again() {
    let all = "sh ./ci.sh";
    let part = "export CHECK_ONLY='test_panel.py'\nsh ./ci.sh";
    let w = world(WorldOpts::gate(vec![check("ci", all, 600)], None, "")).await;
    let script = "for t in ${CHECK_ONLY:-test_*.py}; do python3 $t || exit 1; done\n";
    let main = w.bare.commit_file(MAIN, &w.main, "ci.sh", script);
    w.bare.commit_file(MAIN, &main, "test_panel.py", "pass\n");
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let fails = |file: &str| {
        let said = format!("PASS: test_site.py\nFAIL: {file} (exit 1)\n  AssertionError: 1 != 0\n[exit code: 1]");
        w.fake.set_attempt_command(all, shell_ok(&said, 1));
    };
    let ran = || (w.fake.shell_ids(all).len(), w.fake.shell_ids(part).len());
    let state = async |task: &str| w.store.task(task).await.unwrap().unwrap().state;

    fails("test_panel.py");
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(state(&w.task).await, TaskState::SentBack);
    assert_eq!(ran(), (1, 1), "main is asked about that file alone");
    assert!(w.fake.shell_ids(part)[0].contains(".base0."));

    // Main cannot fail a test that it does not have.
    fails("test_own.py");
    let own = another_task(&w, "test_own").await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(state(&own).await, TaskState::SentBack);
    assert_eq!(ran(), (2, 1));

    // Where nobody can tell which file it is, all of the check says what main does. What it did with a part
    // of it is no answer.
    w.fake.set_attempt_command(all, shell_ok("error: the types do not fit\n[exit code: 1]", 1));
    let types = another_task(&w, "types").await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(state(&types).await, TaskState::SentBack);
    assert_eq!(ran(), (4, 1));

    fails("test_panel.py");
    let lucky = another_task(&w, "lucky").await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(state(&lucky).await, TaskState::Merged, "that failed with others too, and passed the second time");
    assert_eq!(ran(), (5, 2));
    assert!(w.fake.shell_ids(part)[1].contains(".again0."));
}

/// Seen live: a change broke the start of the server, and with it the tests of forty files. All of a check of
/// fifteen minutes ran on main, to hear whose fault that was. A few of the files say it, if main passes them.
#[tokio::test]
async fn main_is_asked_for_a_few_files_where_very_many_failed() {
    let all = "sh ./ci.sh";
    let w = world(WorldOpts::gate(vec![check("ci", all, 600)], None, "")).await;
    let script = "for t in ${CHECK_ONLY:-test_*.py}; do python3 $t || exit 1; done\n";
    let mut main = w.bare.commit_file(MAIN, &w.main, "ci.sh", script);
    let files: Vec<String> = ('a'..='z').map(|c| format!("test_page_{c}.py")).collect();
    for file in &files {
        main = w.bare.commit_file(MAIN, &main, file, "pass\n");
    }
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let failed: String = files.iter().map(|file| format!("FAIL: {file} (exit 1)\n  no server\n")).collect();
    w.fake.set_attempt_command(all, shell_ok(&format!("{failed}[exit code: 1]"), 1));
    let few = format!("export CHECK_ONLY='{}'\n{all}", files[..6].join(" "));
    let ran = || (w.fake.shell_ids(all).len(), w.fake.shell_ids(&few).len());
    let state = async |task: &str| w.store.task(task).await.unwrap().unwrap().state;

    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(state(&w.task).await, TaskState::SentBack);
    assert_eq!(ran(), (1, 1), "main passes the first six of them");
    assert!(w.fake.shell_ids(&few)[0].contains(".base0s."));

    // Main fails one of these too: that says nothing of the twenty others.
    w.fake.set_command(&few, shell_ok("FAIL: test_page_c.py (exit 1)\n[exit code: 1]", 1));
    let next = another_task(&w, "next").await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(state(&next).await, TaskState::SentBack);
    assert_eq!(ran(), (3, 2), "so all of it runs there");
}

/// Seen live: of 80 failed runs of a check of twenty minutes, 58 named only tests that the change had not
/// touched. To run those alone once more takes seconds, and the change stays in the gate if they pass. One that
/// fails a test it wrote itself, or fails both times, is to blame.
#[tokio::test]
async fn a_failure_in_a_file_that_the_change_did_not_touch_is_tried_again() {
    let all = "sh ./ci.sh";
    let w = world(WorldOpts::gate(vec![check("ci", all, 600)], None, "")).await;
    let mut main =
        w.bare.commit_file(MAIN, &w.main, "ci.sh", "for t in ${CHECK_ONLY:-test_*.py}; do python3 $t; done\n");
    for file in ["test_door.py", "test_lamp.py", "test_stair.py", "test_roof.py"] {
        main = w.bare.commit_file(MAIN, &main, file, "pass\n");
    }
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done, "the first task passes");
    for (name, file, changed, twice, merged, again) in [
        ("lucky", "test_door.py", &["lucky.py"][..], false, true, 1),
        ("own", "test_lamp.py", &["own.py", "test_lamp.py"][..], false, false, 0),
        ("unknown", "test_stair.py", &[][..], false, false, 0),
        ("broken", "test_roof.py", &["broken.py"][..], true, false, 1),
    ] {
        let part = format!("export CHECK_ONLY='{file}'\n{all}");
        let failed =
            shell_ok(&format!("PASS: test_site.py\nFAIL: {file} (exit 1)\n  said by {name}\n[exit code: 1]"), 1);
        w.fake.set_attempt_command(all, failed.clone());
        w.fake.set_attempt_command(&part, failed);
        w.fake.fails_twice.store(twice, Ordering::SeqCst);
        let before = w.fake.shell_ids(&part).iter().filter(|id| id.contains(".again0.")).count();
        let task = another_task_that_changed(&w, name, changed).await;
        assert_eq!(gate.step().await.unwrap(), Step::Done);
        let state = w.store.task(&task).await.unwrap().unwrap().state;
        assert_eq!(state, if merged { TaskState::Merged } else { TaskState::SentBack }, "{name}");
        let ran = w.fake.shell_ids(&part).iter().filter(|id| id.contains(".again0.")).count();
        assert_eq!(ran - before, again, "{name}");
        if twice {
            let reason = w.store.gate_reason(&task).await.unwrap().unwrap();
            assert!(reason.contains("failed both times"), "{reason}");
        }
    }
}

/// Seen live: a test failed in half of all runs of a long check, and passed by itself. Once it had failed three
/// second runs, nobody's work got another: main passed it, and each change in turn was to blame. Nothing landed
/// for three hours. Now each is asked what main is asked. What fails beside one that main fails is chance too.
#[tokio::test]
async fn what_main_passes_by_itself_a_change_may_pass_by_itself() {
    let all = "sh ./ci.sh";
    let w = world(WorldOpts::gate(vec![check("ci", all, 600)], None, "")).await;
    let mut main =
        w.bare.commit_file(MAIN, &w.main, "ci.sh", "for t in ${CHECK_ONLY:-test_*.py}; do python3 $t; done\n");
    for file in ["test_door.py", "test_lamp.py"] {
        main = w.bare.commit_file(MAIN, &main, file, "pass\n");
    }
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done, "the first task passes");
    let failing = |files: &[&str]| {
        let named: Vec<_> = files.iter().map(|f| format!("FAIL: {f} (exit 1)\n  RuntimeError: not ready")).collect();
        shell_ok(&format!("{}\n[exit code: 1]", named.join("\n")), 1)
    };
    let now = andaime_store::now_ms();
    let book = format!("chance.{}", w.ctx.settings.project);
    let seconds = || w.fake.ran.lock().unwrap().iter().filter(|c| c.id.contains(".again0.run")).count();

    let known = json!({"FAIL: test_door.py (exit #)": {"failed": 5, "at": now}});
    w.store.set_meta(&book, &known.to_string()).await.unwrap();
    w.fake.set_attempt_command(all, failing(&["test_door.py"]));
    let task = another_task_that_changed(&w, "lucky", &["lucky.py"]).await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!((w.store.task(&task).await.unwrap().unwrap().state, seconds()), (TaskState::Merged, 1));

    // Main fails the lamp. The door fails as well the first time, and only then.
    let red = json!({"since": now, "check": "ci", "passes": 0, "said": "FAIL: test_lamp.py (exit 1)\n  RuntimeError: not ready"});
    let known = json!({"FAIL: test_lamp.py (exit #)": {"failed": 3, "at": now, "red": red}});
    w.store.set_meta(&book, &known.to_string()).await.unwrap();
    w.fake.set_attempt_command(all, failing(&["test_door.py", "test_lamp.py"]));
    *w.fake.second_answer.lock().unwrap() = Some(failing(&["test_lamp.py"]));
    let task = another_task_that_changed(&w, "beside", &["beside.py"]).await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!((w.store.task(&task).await.unwrap().unwrap().state, seconds()), (TaskState::Merged, 2));
    let checks = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0).checks;
    let ci = checks.iter().find(|c| c.name == "ci").unwrap();
    assert!(ci.detail.contains("test_lamp.py") && !ci.detail.contains("test_door.py"), "{ci:?}");
}

/// Seen live: a test failed in the first run by itself, which was slow, main passed it in the next one on the same
/// worker, and the change was to blame. What failed for others too gets such a run before main is asked.
#[tokio::test]
async fn a_change_gets_the_quick_run_that_main_would_get() {
    let all = "sh ./ci.sh";
    let w = world(WorldOpts::gate(vec![check("ci", all, 600)], None, "")).await;
    let main = w.bare.commit_file(MAIN, &w.main, "ci.sh", "for t in ${CHECK_ONLY:-test_*.py}; do python3 $t; done\n");
    w.bare.commit_file(MAIN, &main, "test_door.py", "pass\n");
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done, "the first task passes");
    let failing = shell_ok("FAIL: test_door.py (exit 1)\n  AssertionError: nobody opens\n[exit code: 1]", 1);
    w.fake.set_attempt_command(all, failing.clone());
    *w.fake.second_answer.lock().unwrap() = Some(failing);
    *w.fake.third_answer.lock().unwrap() = Some(shell_ok("PASS: test_door.py\n[exit code: 0]", 0));
    let runs = || {
        let ran = w.fake.ran.lock().unwrap();
        ["0.run", "0b.run"].map(|end| ran.iter().filter(|c| c.id.contains(&format!(".again{end}"))).count())
    };
    let book = format!("chance.{}", w.ctx.settings.project);
    let known = |passed: u32| json!({"FAIL: test_door.py (exit #)": {"failed": 4, "passed": passed, "at": andaime_store::now_ms()}});

    // Nobody else ever had it: it is this change's.
    let task = another_task_that_changed(&w, "first", &["first.py"]).await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!((w.store.task(&task).await.unwrap().unwrap().state, runs()), (TaskState::SentBack, [1, 0]));

    w.store.set_meta(&book, &known(1).to_string()).await.unwrap();
    let task = another_task_that_changed(&w, "second", &["second.py"]).await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!((w.store.task(&task).await.unwrap().unwrap().state, runs()), (TaskState::Merged, [2, 1]));
    let now: serde_json::Value = serde_json::from_str(&w.store.meta(&book).await.unwrap().unwrap()).unwrap();
    let door = &now["FAIL: test_door.py (exit #)"];
    assert_eq!((&door["passed"], &door["failed"]), (&json!(2), &json!(4)), "it fails by chance: {door}");

    *w.fake.third_answer.lock().unwrap() = None;
    w.store.set_meta(&book, &known(1).to_string()).await.unwrap();
    let task = another_task_that_changed(&w, "third", &["third.py"]).await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!((w.store.task(&task).await.unwrap().unwrap().state, runs()), (TaskState::SentBack, [3, 2]));
    let reason = w.store.gate_reason(&task).await.unwrap().unwrap();
    assert!(reason.contains("three times on the same files"), "{reason}");
}

/// A test that is being repaired holds nobody up: no second run, no blame. Only the repair itself has
/// to pass it, and it still counts when it says something else, or when another one fails beside it.
#[tokio::test]
async fn a_test_in_repair_holds_up_nothing_but_its_repair() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let late = "FAIL: tests/test_panel.py (exit 1)\n  RuntimeError: the server did not become ready within 90s";
    w.fake.set_attempt_command("cargo build", shell_ok(&format!("{late}\n[exit code: 1]"), 1));
    w.fake.fails_twice.store(true, Ordering::SeqCst);
    let book = format!("chance.{}", w.ctx.settings.project);
    let in_repair = |task: &str, since: i64| {
        let known = json!({
            "passed": 2, "at": andaime_store::now_ms(), "ways": [late], "repair": {"task": task, "since": since},
        });
        json!({"FAIL: tests/test_panel.py (exit #)": known}).to_string()
    };
    let now = andaime_store::now_ms();
    w.store.set_meta(&book, &in_repair("T-99", now)).await.unwrap();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let row = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::Merged, 0));
    assert_eq!(w.fake.shell_ids("cargo build").len(), 1, "it ran once");
    let checks = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0).checks;
    let build = checks.iter().find(|c| c.name == "build").unwrap();
    assert!(build.state == "pass" && build.detail.contains("being repaired (T-99)"), "{build:?}");
    let known: serde_json::Value = serde_json::from_str(&w.store.meta(&book).await.unwrap().unwrap()).unwrap();
    assert_eq!(known["FAIL: tests/test_panel.py (exit #)"]["excused"], 1);

    let repair = another_task(&w, "b").await;
    w.store.set_meta(&book, &in_repair(&repair, now)).await.unwrap();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&repair).await.unwrap().unwrap().state, TaskState::SentBack, "the repair has to pass it");

    let task = another_task(&w, "c").await;
    w.store.set_meta(&book, &in_repair("T-99", now - 25 * 3_600_000)).await.unwrap();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::SentBack, "not for ever");

    let broken = "FAIL: tests/test_panel.py (exit 1)\n  the menu has no entry for invoices\n[exit code: 1]";
    w.fake.set_attempt_command("cargo build", shell_ok(broken, 1));
    let task = another_task(&w, "e").await;
    w.store.set_meta(&book, &in_repair("T-99", now)).await.unwrap();
    let before = w.fake.shell_ids("cargo build").len();
    let step = gate.step().await.unwrap();
    assert!(w.fake.shell_ids("cargo build").len() > before + 1, "it ran again: {step:?}");
    assert_ne!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::Merged, "it says something else");

    let two = format!("{late}\nFAIL: tests/test_own.py (exit 1)\n[exit code: 1]");
    w.fake.set_attempt_command("cargo build", shell_ok(&two, 1));
    let task = another_task(&w, "d").await;
    w.store.set_meta(&book, &in_repair("T-99", now)).await.unwrap();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::SentBack, "one of its own failed too");
    let reason = w.store.gate_reason(&task).await.unwrap().unwrap();
    let own = reason.split("begin with it:").nth(1).unwrap_or_default();
    assert!(own.contains("tests/test_own.py") && !own.contains("tests/test_panel.py"), "{reason}");
}

/// A check that ran out of its time says nothing about the change when the worker was busy: it runs
/// once more on the same files, and only when it does not pass then is the task sent back.
#[tokio::test]
async fn a_check_that_ran_out_of_time_runs_once_more() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command("cargo build", ToolOutput::ok("compiling").with_metadata(json!({"timed_out": true})));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let row = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::Merged, 0));
    let ran = w.fake.shell_ids("cargo build");
    assert!(ran.len() == 2 && ran.last().unwrap().contains(".again0."), "{ran:?}");
    let titles = w.store.recent_events(50).await.unwrap();
    assert!(titles.iter().any(|e| e.title == "A check ran out of its time by chance"));

    w.fake.fails_twice.store(true, Ordering::SeqCst);
    let task = another_task(&w, "b").await;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::SentBack);
    let reason = w.store.gate_reason(&task).await.unwrap().unwrap();
    assert!(reason.contains("ran out of its time both times"), "{reason}");
}

/// Where main runs out of its time too, the worker is slow and the change is not to blame, however well
/// main did elsewhere or before. So it is when a program in the check says that it waited in vain.
#[tokio::test]
async fn a_check_that_runs_out_of_time_on_main_too_is_the_workers_fault() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged, "main is known to pass");

    let its_own = "TimeoutExpired: 'fetch.sh' timed out after 120 seconds\n[exit code: 1]";
    for (name, slow, runs) in [
        // Twice with the change, and once without it.
        ("b", ToolOutput::ok("downloading").with_metadata(json!({"timed_out": true})), 3),
        ("c", shell_ok(its_own, 1), 2),
    ] {
        w.fake.set_command("cargo build", slow);
        let task = another_task(&w, name).await;
        let before = w.fake.shell_ids("cargo build").len();
        assert!(!matches!(gate.step().await.unwrap(), Step::Done), "{name}: it is tried again");
        let row = w.store.task(&task).await.unwrap().unwrap();
        assert_eq!((row.state, row.data.send_backs), (TaskState::Gate, 0), "{name}: the task is not charged");
        let rows = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap();
        let entry = rows.into_iter().find(|r| r.task_id == task).unwrap();
        let attempts = w.store.gate_attempts(entry.id).await.unwrap();
        let last = attempts.last().unwrap();
        assert_eq!((last.state, last.cause.as_str()), (AttemptState::Superseded, "worker_fault"), "{name}");
        let ran = w.fake.shell_ids("cargo build");
        assert_eq!(ran.len(), before + runs, "{name}: {ran:?}");
        let events = w.store.recent_events(50).await.unwrap();
        assert!(events.iter().all(|e| e.title != "gate.baseline_red_main"), "{events:?}");

        // Once the worker is well again, it lands.
        w.fake.set_command("cargo build", shell_ok("built\n[exit code: 0]", 0));
        assert_eq!(gate.step().await.unwrap(), Step::Done);
        assert_eq!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::Merged, "{name}");
    }
}

/// A test that other tasks failed on too is run again, and when it fails again the change is to
/// blame, with the word that it was no accident. After three such runs it is not run again.
#[tokio::test]
async fn a_check_that_fails_twice_on_the_same_files_is_the_tasks() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command("cargo build", panel_test_failed());
    w.fake.fails_twice.store(true, Ordering::SeqCst);
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    for (name, runs) in [("b", 2), ("c", 2), ("d", 2), ("e", 1)] {
        let before = w.fake.shell_ids("cargo build").len();
        let task = another_task(&w, name).await;
        assert_eq!(gate.step().await.unwrap(), Step::Done);
        let row = w.store.task(&task).await.unwrap().unwrap();
        assert_eq!((row.state, row.data.send_backs), (TaskState::SentBack, 1), "{name}");
        let reason = w.store.gate_reason(&task).await.unwrap().unwrap();
        assert_eq!(reason.contains("failed both times"), runs == 2, "{name}: {reason}");
        // Main alone is known to pass by now.
        assert_eq!(w.fake.shell_ids("cargo build").len(), before + runs, "{name}");
    }
}

/// A test that failed with the work of three others is nobody's, even when it fails twice in a row:
/// the task stays in the gate, uncharged, and lands once the check passes. The overseer is asked to
/// have the test repaired. One it goes on failing for hears of it after the third time.
#[tokio::test]
async fn a_test_that_fails_with_everybodys_work_is_waited_for_and_not_blamed() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command("cargo build", panel_test_failed());
    w.fake.fails_twice.store(true, Ordering::SeqCst);
    // It passed many a second run before, and three tasks tried to repair it.
    let known = json!({"passed": 9, "failed": 0, "at": andaime_store::now_ms(), "told": 0, "repairs": 3});
    let known = json!({"FAIL: tests/test_panel.py (exit #)": known});
    let book = format!("chance.{}", w.ctx.settings.project);
    w.store.set_meta(&book, &known.to_string()).await.unwrap();
    let mut events = w.ctx.events.subscribe();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    for name in ["b", "c"] {
        let task = another_task(&w, name).await;
        assert_eq!(gate.step().await.unwrap(), Step::Done);
        assert_eq!(w.store.task(&task).await.unwrap().unwrap().state, TaskState::SentBack, "{name}");
    }

    let task = another_task(&w, "d").await;
    let Step::Wait(why) = gate.step().await.unwrap() else { panic!("it is waited for") };
    assert!(why.contains("tests/test_panel.py") && why.contains("Nobody is to blame"), "{why}");
    let row = w.store.task(&task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::Gate, 0));
    let last = w.store.gate_attempts_for_run(w.ctx.run_id).await.unwrap().pop().unwrap();
    assert_eq!((last.state, last.cause.as_str()), (AttemptState::Superseded, "everybodys_tests"));
    let mut asked = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let andaime_controller::run::RunEvent::Escalation { reason, .. } = event {
            asked.push(reason);
        }
    }
    let [asked] = asked.as_slice() else { panic!("asked once: {asked:?}") };
    assert!(asked.contains("everybody's work") && asked.contains("reliable"), "{asked}");
    w.fake.fails_twice.store(false, Ordering::SeqCst);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let row = w.store.task(&task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::Merged, 0));

    w.fake.fails_twice.store(true, Ordering::SeqCst);
    let task = another_task(&w, "e").await;
    for _ in 0..2 {
        assert!(matches!(gate.step().await.unwrap(), Step::Wait(_)));
    }
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let row = w.store.task(&task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::SentBack, 1));
    let reason = w.store.gate_reason(&task).await.unwrap().unwrap();
    assert!(reason.contains("6 times in a row"), "{reason}");
}

/// Two parts of a check race for one folder: the first run fails on one of them, the second on the
/// other. No test failed twice on the same files, so the task waits, uncharged, and lands later.
#[tokio::test]
async fn a_check_that_fails_on_another_test_each_time_is_waited_for() {
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, "")).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_attempt_command("cargo build", panel_test_failed());
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let other = "FAIL: ci/panel.sh (exit 1)\nPASS: tests/test_panel.py\n[exit code: 1]";
    *w.fake.second_answer.lock().unwrap() = Some(shell_ok(other, 1));

    let task = another_task(&w, "b").await;
    let Step::Wait(why) = gate.step().await.unwrap() else { panic!("it is waited for") };
    let named = why.contains("tests/test_panel.py") && why.contains("ci/panel.sh");
    assert!(named && why.contains("other tests each time") && why.contains("Nobody is to blame"), "{why}");
    let row = w.store.task(&task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::Gate, 0));

    *w.fake.second_answer.lock().unwrap() = None;
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let row = w.store.task(&task).await.unwrap().unwrap();
    assert_eq!((row.state, row.data.send_backs), (TaskState::Merged, 0));
}

#[tokio::test]
async fn preflight_result_is_reused_across_a_main_move_with_the_same_merged_tree() {
    let mut opts = WorldOpts::gate(
        vec![Check {
            name: "build".into(),
            command: "cargo build".into(),
            timeout_secs: 600,
            pre_gate: true,
            ..Check::default()
        }],
        None,
        "",
    );
    opts.gate.pre_gate = true;
    opts.in_gate = false;
    let w = world(opts).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_command("cargo build", shell_ok("5 passed in 0.01s\n[exit code: 0]", 0));
    let caller = Caller {
        agent: "builder-01".into(),
        session: 1,
        role: andaime_agent::Role::Builder,
        task: Some(w.task.clone()),
    };
    let r = FinishTool::new(Arc::clone(&w.fake) as Arc<dyn WorkerLink>)
        .call(&w.ctx, &caller, "builder-01.1.1.62", &finish_args())
        .await;
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(w.fake.shell_ids("cargo build").len(), 1, "preflight ran the check once");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.data.preflight.as_ref().map(|p| p.state), Some(PreflightState::Passed));

    // Main moves by an empty commit (same tree): the merged tree still equals the tree preflight
    // verified, so the preflight cache entry is reused even though the base commit changed.
    let old_main = w.main();
    let tree = w.bare.rev(&format!("{old_main}^{{tree}}"));
    let new_main = w.bare.git(&["commit-tree", &tree, "-p", &old_main, "-m", "empty main move"]);
    w.bare.git(&["update-ref", "refs/heads/main", &new_main]);
    assert_ne!(new_main, old_main);
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(
        w.fake.shell_ids("cargo build").len(),
        1,
        "the preflight entry was reused for the identical merged tree across the main move"
    );
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let build = row.checks.iter().find(|c| c.name == "build").unwrap();
    assert_eq!((build.state.as_str(), build.cached), ("pass", true));
    assert_eq!(w.store.task(&w.task).await.unwrap().unwrap().state, TaskState::Merged);
}
