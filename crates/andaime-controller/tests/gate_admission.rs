//! Gate admission and batch scheduler behavior under optimistic leases and worker clamp.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::git::{MAIN, Repos};
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{
    CleanOutcome, ExecCall, Gate, GateControl, GateError, GateExec, GateMetrics, GateScheduler, GateWorker, SlotTable,
};
use andaime_controller::run::repo;
use andaime_controller::run::{Check, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_core::{ToolOutput, UsageRole};
use andaime_store::{
    AttemptCarry, AttemptState, BatchState, EnvIdentity, GateAttemptRow, GateBatchRow, LeaseMode, LeasePolicy, NewTask,
    Store, TaskData, TaskRow, TaskState,
};
use async_trait::async_trait;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore, broadcast};
use tokio::task::JoinHandle;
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

    fn merge_into(&self, branch: &str, into: &str, gate_branch: &str) -> (String, String) {
        let main = if into == MAIN { self.rev("refs/heads/main") } else { self.rev(&format!("refs/heads/{into}")) };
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

// ---- fake workers ----------------------------------------------------------------------------------

#[derive(Clone)]
struct WorkerCfg {
    id: String,
    capacity: u32,
    busy: u32,
}

fn worker_cfg(id: &str, capacity: u32) -> WorkerCfg {
    WorkerCfg { id: id.into(), capacity, busy: 0 }
}

#[derive(Clone)]
struct Hold {
    worker: Option<String>,
    command: String,
    permits: Arc<Semaphore>,
    waiting: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl Hold {
    /// How many calls wait here now.
    fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    /// Lets every call through, now and later.
    fn release(&self) {
        self.permits.add_permits(1);
    }

    async fn wait(&self) {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
        let _guard = WaitGuard(&self.waiting);
        if let Ok(permit) = self.permits.acquire().await {
            drop(permit);
        }
    }
}

struct WaitGuard<'a>(&'a AtomicUsize);

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Fake {
    bare: Bare,
    workers: Mutex<Vec<WorkerCfg>>,
    journal: Mutex<HashMap<(String, String), ToolOutput>>,
    ran: Mutex<Vec<ExecCall>>,
    /// What a shell call waits for, in this order.
    holds: Mutex<Vec<Hold>>,
    abandoned: Mutex<Vec<(String, String)>>,
}

impl Fake {
    fn new(bare: Bare, workers: Vec<WorkerCfg>) -> Arc<Self> {
        Arc::new(Self {
            bare,
            workers: Mutex::new(workers),
            journal: Mutex::default(),
            ran: Mutex::default(),
            holds: Mutex::default(),
            abandoned: Mutex::default(),
        })
    }

    fn set_hold(&self, worker: Option<&str>, command: &str, permits: usize) -> Hold {
        let hold = Hold {
            worker: worker.map(str::to_owned),
            command: command.into(),
            permits: Arc::new(Semaphore::new(permits)),
            waiting: Arc::new(AtomicUsize::new(0)),
            notify: Arc::new(Notify::new()),
        };
        self.holds.lock().unwrap().push(hold.clone());
        hold
    }

    fn cfg(&self, worker: &str) -> Option<WorkerCfg> {
        self.workers.lock().unwrap().iter().find(|w| w.id == worker).cloned()
    }

    async fn shell(&self, call: &ExecCall) -> ToolOutput {
        let command = call.input["command"].as_str().unwrap_or_default();
        if command == "pwd" {
            let cwd = call.cwd.as_deref().unwrap_or_default();
            return ToolOutput::ok(format!("/work/{cwd}\n"));
        }
        let mut holds = self.holds.lock().unwrap().clone();
        holds.retain(|h| h.command == command && h.worker.as_deref().is_none_or(|worker| worker == call.worker));
        for hold in holds {
            hold.wait().await;
        }
        if command == "pytest -q" {
            ToolOutput::ok("5 passed in 0.01s\n[exit code: 0]").with_metadata(json!({"exit_code": 0}))
        } else {
            ToolOutput::ok("test result: ok. 5 passed; 0 failed; finished in 0.01s\n[exit code: 0]")
                .with_metadata(json!({"exit_code": 0}))
        }
    }

    async fn run_call(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(|v| v.as_str()).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap_or_default().to_owned();
                let into = call.input["into"].as_str().unwrap_or(MAIN).to_owned();
                let gate_branch = call.input["gate_branch"].as_str().unwrap().to_owned();
                let (base, commit) = self.bare.merge_into(&branch, &into, &gate_branch);
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["a.txt"], "stat": "", "patch": "+work", "truncated": false}).to_string(),
            ),
            ("shell", _) => self.shell(call).await,
            ("read", _) => ToolOutput::ok("print('a')"),
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }
}

#[async_trait]
impl GateExec for Fake {
    fn workers(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.workers.lock().unwrap().iter().map(|w| w.id.clone()).collect();
        ids.sort();
        ids
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        let cfg = self.cfg(worker)?;
        Some(GateWorker {
            id: cfg.id.clone(),
            boot_id: format!("boot-{}", cfg.id),
            os: "linux".into(),
            arch: "x86_64".into(),
            shell_env_digest: "0123456789abcdef".into(),
            cpus: 4,
            memory_mb: 4096,
            slots: cfg.capacity,
            running: cfg.busy,
            labels: Vec::new(),
            checkout_commit: false,
            verify_checkout: false,
            gate_cleanup: true,
            look: false,
            strained: false,
            leaves: false,
            ..GateWorker::default()
        })
    }

    async fn clean_dir(
        &self,
        _worker: &str,
        _dir: &str,
        _min_age_secs: u32,
        _cancel: &CancellationToken,
    ) -> Result<CleanOutcome, GateError> {
        Ok(CleanOutcome::Cleaned)
    }

    async fn abandon_prefix(&self, worker: &str, prefix: &str, _reason: &str) -> Result<usize, GateError> {
        self.abandoned.lock().unwrap().push((worker.to_owned(), prefix.to_owned()));
        let mut journal = self.journal.lock().unwrap();
        let before = journal.len();
        journal.retain(|(w, id), _| !(w == worker && id.starts_with(prefix)));
        Ok(before - journal.len())
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if self.cfg(&call.worker).is_none() {
            return Err(GateError::WorkerGone(format!("the gate worker {} cannot host the gate now", call.worker)));
        }
        let key = (call.worker.clone(), call.id.clone());
        if let Some(out) = self.journal.lock().unwrap().get(&key) {
            return Ok(out.clone());
        }
        self.ran.lock().unwrap().push(call.clone());
        let out = self.run_call(&call).await;
        self.journal.lock().unwrap().insert(key, out.clone());
        Ok(out)
    }
}

// ---- the world -------------------------------------------------------------------------------------

struct World {
    _dir: tempfile::TempDir,
    ctx: RunCtx,
    fake: Arc<Fake>,
    bare: Bare,
    run_id: i64,
}

async fn world(
    parallelism: u32,
    batch_size: u32,
    lease_policy: LeasePolicy,
    workers: Vec<WorkerCfg>,
    exclude_workers: &[&str],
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
    let _main = repos.import("demo", &src).await.unwrap();
    let bare = Bare { path, home };
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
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
            timeout_secs: 300,
            ..Check::default()
        }],
        clusters: Vec::new(),
        exclude_workers: exclude_workers.iter().map(|w| (*w).to_owned()).collect(),
        max_send_backs: 3,
        lease_policy,
        max_conflict_send_backs: 0,
        gate_parallelism: parallelism,
        gate_batch_size: batch_size,
        gate_per_worker: 1,
        gate: andaime_controller::run::GateSettings::default(),
        pool: andaime_controller::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: andaime_agent::LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    };
    let (events, _) = broadcast::channel(4096);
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
    let fake = Fake::new(bare.clone(), workers);
    World { _dir: dir, ctx, fake, bare, run_id }
}

struct NoModels;

impl Models for NoModels {
    fn routes(&self, role: ModelRole) -> Result<andaime_agent::Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &andaime_core::Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

impl World {
    fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    fn env_tag(&self, worker: &str) -> String {
        let info = self.fake.worker_info(worker).expect("worker info");
        EnvIdentity {
            project: "demo".into(),
            worker_id: info.id,
            boot_id: info.boot_id,
            os: info.os,
            arch: info.arch,
            shell_env_digest: info.shell_env_digest,
            toolchain_digest: String::new(),
        }
        .tag()
    }

    async fn add_task(
        &self,
        key: &str,
        files: &[&str],
        file: &str,
        text: &str,
        lease_mode: LeaseMode,
    ) -> (String, String, i64) {
        let main = self.bare.rev("refs/heads/main");
        let files: Vec<String> = files.iter().map(|f| (*f).to_owned()).collect();
        let data = TaskData { files, lease_mode, ..TaskData::default() };
        let new = NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: data.clone(),
        };
        let ids = self.ctx.store.add_tasks(self.run_id, vec![new]).await.unwrap().unwrap();
        let id = ids[0].clone();
        let branch = format!("task/{id}");
        let commit = self.bare.commit_file(&branch, &main, file, text);
        let mut data = data;
        data.branch = branch;
        assert!(self.ctx.store.claim_task(&id, "builder-01", data).await.unwrap());
        let gate_id = self.ctx.store.gate_enter(self.run_id, &id).await.unwrap();
        (id, commit, gate_id)
    }

    /// Adds a task already Running under `builder-01` (not in the gate) with the given lease.
    async fn add_running_task(&self, key: &str, files: &[&str], lease_mode: LeaseMode) -> String {
        let files: Vec<String> = files.iter().map(|f| (*f).to_owned()).collect();
        let data = TaskData { files, lease_mode, ..TaskData::default() };
        let new = NewTask {
            key: key.into(),
            cluster: "build".into(),
            title: key.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: data.clone(),
        };
        let ids = self.ctx.store.add_tasks(self.run_id, vec![new]).await.unwrap().unwrap();
        let id = ids[0].clone();
        assert!(self.ctx.store.claim_task(&id, "builder-01", data).await.unwrap());
        id
    }

    async fn task_state(&self, id: &str) -> TaskState {
        self.ctx.store.task(id).await.unwrap().unwrap().state
    }

    async fn task(&self, id: &str) -> TaskRow {
        self.ctx.store.task(id).await.unwrap().unwrap()
    }

    /// Adds a task for each of `keys` that changes a file of its own. Returns the tasks, their
    /// gate entries and the heads of their branches.
    async fn add_tasks(&self, keys: &[&str]) -> (Vec<String>, Vec<i64>, Vec<String>) {
        let mut added = (Vec::new(), Vec::new(), Vec::new());
        for key in keys {
            let file = format!("{key}.txt");
            let (task, commit, entry) = self.add_task(key, &[&file], &file, "x\n", LeaseMode::Serial).await;
            added.0.push(task);
            added.1.push(entry);
            added.2.push(commit);
        }
        added
    }

    /// Whether every one of `tasks` is merged.
    async fn merged(&self, tasks: &[String]) -> bool {
        for task in tasks {
            if self.task_state(task).await != TaskState::Merged {
                return false;
            }
        }
        true
    }

    /// The batches so far, the oldest first.
    async fn batches(&self) -> Vec<GateBatchRow> {
        let mut batches = self.ctx.store.gate_batches_for_run(self.run_id).await.unwrap();
        batches.sort_by_key(|b| b.id);
        batches
    }

    /// The tasks a batch lands, in order.
    async fn members(&self, batch: i64) -> Vec<String> {
        self.ctx.store.gate_batch_entries(batch).await.unwrap().into_iter().map(|e| e.task_id).collect()
    }

    async fn claim_running_attempt(&self, gate_id: i64, slot: u32, worker: &str, tag: &str) -> GateAttemptRow {
        let entry = self.ctx.store.gate_row(gate_id).await.unwrap().unwrap();
        let task = self.task(&entry.task_id).await;
        let fp = repo::plan_fingerprint(&self.ctx.settings, &task);
        let env_tag = self.env_tag(worker);
        let dir = format!("gate-attempts/demo/{tag}");
        let branch = format!("gate/{}.{gate_id}.0.{tag}", task.id);
        self.ctx
            .store
            .claim_gate_attempt(gate_id, 0, slot, worker, &dir, &branch, &fp, &env_tag, AttemptCarry::default())
            .await
            .unwrap()
            .expect("claimed running attempt")
    }
}

fn spawn_scheduler(w: &World) -> (JoinHandle<()>, Arc<GateMetrics>) {
    let control = Arc::new(GateControl::new());
    let metrics = Arc::new(GateMetrics::new());
    let fake = Arc::clone(&w.fake) as Arc<dyn GateExec>;
    let gate = Gate::with_control(w.ctx.clone(), fake, control, metrics.clone());
    let scheduler =
        GateScheduler::new(gate).with_cleanup_every(Duration::from_secs(3600)).with_gc_every(Duration::from_secs(3600));
    (tokio::spawn(scheduler.run()), metrics)
}

async fn wait_until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    // Only a hang takes this long: on a loaded machine git alone can take most of a minute.
    tokio::time::timeout(Duration::from_secs(150), async {
        loop {
            if check().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

// ---- tests -----------------------------------------------------------------------------------------

#[tokio::test]
async fn optimistic_running_writer_does_not_block_gate_entries() {
    let w = world(2, 1, LeasePolicy::Optimistic, vec![worker_cfg("w-01", 4), worker_cfg("w-02", 4)], &[]).await;
    let writer = w.add_running_task("writer", &["tests/test_core_lint.py"], LeaseMode::Optimistic).await;
    assert_eq!(w.task_state(&writer).await, TaskState::Running);
    let (a, ca, _) = w.add_task("a", &["tests/"], "a.txt", "a\n", LeaseMode::Optimistic).await;
    let (b, cb, _) = w.add_task("b", &["site/x"], "b.txt", "b\n", LeaseMode::Optimistic).await;
    let (c, cc, _) = w.add_task("c", &["tests/test_core_lint.py"], "c.txt", "c\n", LeaseMode::Optimistic).await;

    let (handle, metrics) = spawn_scheduler(&w);
    wait_until("all overlapping optimistic gate entries merge while the writer runs", || async {
        w.task_state(&a).await == TaskState::Merged
            && w.task_state(&b).await == TaskState::Merged
            && w.task_state(&c).await == TaskState::Merged
    })
    .await;
    assert_eq!(w.task_state(&writer).await, TaskState::Running, "the running writer was never paused or cancelled");
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main) && w.bare.contains(&cc, &main));
    let snapshot = metrics.snapshot(&SlotTable::default());
    assert_eq!(snapshot.skips.lease_overlap, 0, "no hard in-flight conflict: {snapshot:?}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Main moves while B, C and D are checked. None of them starts over: B is checked once more on
/// main as it is now, and what becomes ready meanwhile is checked beside it at once, for there is room.
#[tokio::test]
async fn what_passed_stays_passed_and_is_checked_beside_what_is_before_it() {
    let workers = ["w-01", "w-02", "w-03", "w-04"].map(|id| worker_cfg(id, 4)).to_vec();
    let w = world(4, 4, LeasePolicy::Legacy, workers, &[]).await;
    let start = w.fake.set_hold(None, "cargo build", 0);
    let [b_ends, c_ends, d_ends] =
        ["w-02", "w-03", "w-04"].map(|worker| w.fake.set_hold(Some(worker), "cargo build", 0));
    let (tasks, entries, commits) = w.add_tasks(&["a", "b", "c", "d"]).await;
    let (handle, metrics) = spawn_scheduler(&w);
    wait_until("all four are checked", || async { start.waiting() == 4 }).await;
    // Holds every check that starts from here on: the batches'.
    let batch_check = w.fake.set_hold(None, "cargo build", 0);
    start.release();
    wait_until("A lands on the main it was built on", || async { w.merged(&tasks[..1]).await }).await;
    assert!(w.batches().await.is_empty(), "without another check");
    b_ends.release();
    wait_until("B is checked on the new main", || async { batch_check.waiting() == 1 }).await;
    for (ends, others) in [(c_ends, 2), (d_ends, 3)] {
        ends.release();
        wait_until("C is checked beside B, then D", || async { batch_check.waiting() == others }).await;
    }
    let mut members = Vec::new();
    for batch in w.batches().await {
        assert_eq!((batch.state, &batch.base_sha), (BatchState::Checking, &w.main()));
        members.push(w.members(batch.id).await);
    }
    assert_eq!(members, [tasks[1..2].to_vec(), tasks[2..3].to_vec(), tasks[3..].to_vec()]);
    batch_check.release();
    wait_until("all four merge", || async { w.merged(&tasks).await }).await;
    for (entry, commit) in entries.iter().zip(&commits) {
        assert_eq!(w.ctx.store.gate_attempts(*entry).await.unwrap().len(), 1, "each was checked by itself once");
        assert!(w.bare.contains(commit, &w.main()));
    }
    let snapshot = metrics.snapshot(&SlotTable::default());
    assert_eq!((snapshot.cas_losses_external, snapshot.batch_tasks_landed), (0, 3));
    assert!(w.batches().await.iter().all(|b| b.state != BatchState::Failed));
    assert_eq!((snapshot.configured_batch_size, snapshot.effective_batch_size), (4, 4));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn resume_active_supersedes_duplicate_worker_attempts() {
    let w = world(2, 1, LeasePolicy::Legacy, vec![worker_cfg("w-01", 4), worker_cfg("w-02", 4)], &[]).await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", LeaseMode::Serial).await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", LeaseMode::Serial).await;
    // Two stored Running attempts both claim w-01: the first resumes, the duplicate is retired.
    let att_a = w.claim_running_attempt(ga, 0, "w-01", "dup-a").await;
    let att_b = w.claim_running_attempt(gb, 1, "w-01", "dup-b").await;
    let (handle, _metrics) = spawn_scheduler(&w);
    wait_until("both tasks merge after the duplicate worker attempt is superseded", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let attempts_a = w.ctx.store.gate_attempts(ga).await.unwrap();
    assert!(attempts_a.iter().any(|x| x.id == att_a.id && x.state == AttemptState::Merged));
    let attempts_b = w.ctx.store.gate_attempts(gb).await.unwrap();
    let dup = attempts_b.iter().find(|x| x.id == att_b.id).expect("duplicate row");
    assert_eq!(
        (dup.state, dup.cause.as_str()),
        (AttemptState::Superseded, "worker_conflict"),
        "the duplicate stored Running attempt on w-01 is superseded, never queued twice: {attempts_b:?}"
    );
    assert!(attempts_b.iter().any(|x| x.state == AttemptState::Merged), "{attempts_b:?}");
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    let abandoned = w.fake.abandoned.lock().unwrap().clone();
    assert!(
        abandoned.iter().any(|(worker, prefix)| worker == "w-01" && prefix.starts_with(&format!("gate.{b}.{gb}.0."))),
        "the duplicate's open exec prefix was abandoned: {abandoned:?}"
    );
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The queue never runs dry: C takes the slot A left, and D waits for the next one. When B ends,
/// its slot is for the batch that lands it. Were D to take it, what is ready would wait for ever.
#[tokio::test]
async fn a_batch_takes_the_next_free_slot_and_other_attempts_go_on_beside_it() {
    let w = world(2, 2, LeasePolicy::Legacy, vec![worker_cfg("w-01", 4), worker_cfg("w-02", 4)], &[]).await;
    let first = w.fake.set_hold(None, "cargo build", 0);
    let b_ends = w.fake.set_hold(Some("w-02"), "cargo build", 0);
    let (tasks, entries, _) = w.add_tasks(&["a", "b", "c", "d"]).await;
    let (handle, metrics) = spawn_scheduler(&w);
    wait_until("A and B are checked", || async { first.waiting() == 2 }).await;
    // Holds every check that starts from here on, the batch's too.
    let later = w.fake.set_hold(None, "cargo build", 0);
    first.release();
    wait_until("A lands and C takes its slot", || async { later.waiting() == 1 }).await;
    assert!(w.merged(&tasks[..1]).await);
    b_ends.release();
    wait_until("B is checked on the new main beside C", || async { later.waiting() == 2 }).await;
    let batches = w.batches().await;
    assert_eq!(batches.len(), 1);
    assert_eq!(w.members(batches[0].id).await, tasks[1..2]);
    assert!(w.ctx.store.gate_attempts(entries[3]).await.unwrap().is_empty(), "D waits for the next slot");
    later.release();
    wait_until("all four merge", || async { w.merged(&tasks).await }).await;
    for entry in entries {
        assert_eq!(w.ctx.store.gate_attempts(entry).await.unwrap().len(), 1, "each was checked by itself once");
    }
    assert!(metrics.snapshot(&SlotTable::default()).batches_landed >= 1);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The calls of agents fill the only worker. Nothing tells the gate when they end, and here no
/// maintenance pass comes to its help: it looks for room by itself.
#[tokio::test]
async fn the_gate_finds_room_on_a_worker_that_empties_silently() {
    let w = world(1, 1, LeasePolicy::Legacy, vec![WorkerCfg { busy: 4, ..worker_cfg("w-01", 4) }], &[]).await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", LeaseMode::Serial).await;
    let (handle, metrics) = spawn_scheduler(&w);
    wait_until("the entry finds no room", || async {
        let skips = metrics.snapshot(&SlotTable::default()).skips;
        skips.headroom + skips.capacity >= 1
    })
    .await;
    assert!(w.ctx.store.gate_attempts(ga).await.unwrap().is_empty());
    w.fake.workers.lock().unwrap()[0].busy = 0;
    wait_until("the task merges", || async { w.task_state(&a).await == TaskState::Merged }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
