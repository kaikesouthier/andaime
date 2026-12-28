//! W4 Phase 2 benchmark fixture: serial vs parallel vs batched landing on K disjoint tasks.
//!
//! Run with:
//! `cargo test -p andaime-controller --test gate_parallel_bench -- --ignored --nocapture`
//!
//! Environment knobs:
//! - `GATE_BENCH_K` (default 8): number of disjoint tasks;
//! - `GATE_BENCH_DELAY_MS` (default 150): simulated latency per check/merge/done-test call;
//! - `GATE_BENCH_ASSERT` (default unset): when `1`, assert the batch speedup and parallel margin.
//!
//! Deterministic selection/atomicity coverage lives in `run::gate::select` unit tests and the
//! store `gate_batches` tests, so CI never depends on wall-clock assertions.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Routes, Scheduler};
use andaime_controller::git::{MAIN, Repos};
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{
    CleanOutcome, ExecCall, Gate, GateControl, GateError, GateExec, GateMetrics, GateScheduler, GateWorker,
};
use andaime_controller::run::{Check, GateSettings, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{AttemptState, BatchState, GateAttemptRow, GateBatchRow, NewTask, Store, TaskData, TaskState};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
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

    fn commit_src_file(&self, branch: &str, parent: &str, name: &str, text: &str) -> String {
        let blob = self.git_with_input(&["hash-object", "-w", "--stdin"], text);
        let out = std::process::Command::new("git")
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["ls-tree", &format!("{parent}:src")])
            .output()
            .unwrap();
        let mut src_entries: Vec<String> = if out.status.success() {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| !l.ends_with(&format!("\t{name}")))
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };
        src_entries.push(format!("100644 blob {blob}\t{name}"));
        let src_tree = self.git_with_input(&["mktree"], &format!("{}\n", src_entries.join("\n")));
        let listing = self.git(&["ls-tree", parent]);
        let mut root: Vec<String> = listing.lines().filter(|l| !l.ends_with("\tsrc")).map(str::to_owned).collect();
        root.push(format!("040000 tree {src_tree}\tsrc"));
        let tree = self.git_with_input(&["mktree"], &format!("{}\n", root.join("\n")));
        let c = self.git(&["commit-tree", &tree, "-p", parent, "-m", &format!("{branch}: {name}")]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

    /// Merges `branch` into `into` (main or a previous batch step branch) and pushes
    /// `gate_branch`, exactly like the worker's repo merge for disjoint files.
    fn merge_into(&self, branch: &str, into: &str, gate_branch: &str) -> (String, String) {
        let base = if into == MAIN { self.rev("refs/heads/main") } else { self.rev(&format!("refs/heads/{into}")) };
        if branch == MAIN {
            self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &base]);
            return (base.clone(), base);
        }
        let task = self.rev(&format!("refs/heads/{branch}"));
        let tree = self.git(&["merge-tree", "--write-tree", &base, &task]);
        let tree = tree.lines().next().unwrap().to_owned();
        let c = self.git(&["commit-tree", &tree, "-p", &base, "-p", &task, "-m", "merge"]);
        self.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &c]);
        (base, c)
    }
}

// ---- the benchmark worker fake --------------------------------------------------------------------

struct BenchFake {
    bare: Bare,
    workers: Vec<String>,
    slots: u32,
    delay_ms: u64,
    journal: Mutex<HashMap<(String, String), ToolOutput>>,
    cleaned: Mutex<Vec<(String, String)>>,
    abandoned: Mutex<Vec<(String, String)>>,
}

impl BenchFake {
    fn new(bare: Bare, delay_ms: u64) -> Arc<Self> {
        Arc::new(Self {
            bare,
            workers: vec!["w-01".into(), "w-02".into(), "w-03".into(), "w-04".into()],
            slots: 3,
            delay_ms,
            journal: Mutex::default(),
            cleaned: Mutex::default(),
            abandoned: Mutex::default(),
        })
    }

    fn run_call(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap_or_default();
                let into = call.input["into"].as_str().unwrap_or(MAIN);
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                let (base, commit) = self.bare.merge_into(branch, into, gate_branch);
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["src/t.txt"], "stat": " src/t.txt | 1 +", "patch": "+work", "truncated": false})
                    .to_string(),
            ),
            ("shell", _) => {
                let command = call.input["command"].as_str().unwrap_or_default();
                if command == "pwd" {
                    let cwd = call.cwd.as_deref().unwrap_or_default();
                    return ToolOutput::ok(format!("/work/{cwd}\n"));
                }
                if command == "pytest -q" {
                    ToolOutput::ok("5 passed in 0.01s\n[exit code: 0]").with_metadata(json!({"exit_code": 0}))
                } else {
                    ToolOutput::ok("test result: ok. 5 passed; 0 failed; finished in 0.01s\n[exit code: 0]")
                        .with_metadata(json!({"exit_code": 0}))
                }
            }
            ("read", _) => ToolOutput::ok("print('a')"),
            other => ToolOutput::error(format!("unexpected call {other:?}")),
        }
    }
}

#[async_trait]
impl GateExec for BenchFake {
    fn workers(&self) -> Vec<String> {
        let mut ids = self.workers.clone();
        ids.sort();
        ids
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        if !self.workers.iter().any(|w| w == worker) {
            return None;
        }
        Some(GateWorker {
            id: worker.to_owned(),
            boot_id: format!("boot-{worker}"),
            os: "linux".into(),
            arch: "x86_64".into(),
            shell_env_digest: "0123456789abcdef".into(),
            cpus: 4,
            memory_mb: 4096,
            slots: self.slots,
            running: 0,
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
        worker: &str,
        dir: &str,
        _min_age_secs: u32,
        _cancel: &CancellationToken,
    ) -> Result<CleanOutcome, GateError> {
        self.cleaned.lock().unwrap().push((worker.to_owned(), dir.to_owned()));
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
        if !self.workers.iter().any(|w| w == &call.worker) {
            return Err(GateError::WorkerGone(format!("the gate worker {} cannot host the gate now", call.worker)));
        }
        let key = (call.worker.clone(), call.id.clone());
        if let Some(out) = self.journal.lock().unwrap().get(&key) {
            return Ok(out.clone());
        }
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let is_delayed = match (call.tool.as_str(), action) {
            ("repo", "merge" | "diff") => true,
            ("shell", _) => call.input["command"].as_str() != Some("pwd"),
            _ => false,
        };
        if is_delayed && self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        let out = self.run_call(&call);
        self.journal.lock().unwrap().insert(key, out.clone());
        Ok(out)
    }
}

// ---- the benchmark audit model --------------------------------------------------------------------

struct BenchProvider {
    requests: AtomicU64,
    tokens: AtomicU64,
}

#[async_trait]
impl Provider for BenchProvider {
    fn id(&self) -> &str {
        "bench"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.tokens.fetch_add(11, Ordering::SeqCst);
        let events = vec![
            Ok(StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "verdict".into() }),
            Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: json!({"decision": "approve"}).to_string() }),
            Ok(StreamEvent::Usage { usage: Usage { input_tokens: 10, output_tokens: 1, ..Usage::default() } }),
            Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

struct BenchModels {
    routes: Routes,
}

impl Models for BenchModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        assert!(matches!(role, ModelRole::Master | ModelRole::Audit), "{role:?}");
        Ok(self.routes.clone())
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

fn bench_models() -> (Arc<dyn Models>, Arc<BenchProvider>) {
    let provider = Arc::new(BenchProvider { requests: AtomicU64::new(0), tokens: AtomicU64::new(0) });
    let erased: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let routes = Routes {
        main: ModelRoute {
            provider: erased,
            model: "bench".into(),
            scheduler: Scheduler::new("bench", 8, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("bench", BreakerConfig::default())),
            accepts_images: true,
            context_window: 100_000,
            max_tokens: 1000,
        },
        fallback: None,
        rescue: None,
        pool: Vec::new(),
    };
    (Arc::new(BenchModels { routes }), provider)
}

// ---- the benchmark world --------------------------------------------------------------------------

struct BenchWorld {
    _dir: tempfile::TempDir,
    ctx: RunCtx,
    fake: Arc<BenchFake>,
    bare: Bare,
    run_id: i64,
    provider: Arc<BenchProvider>,
}

async fn bench_world(k: usize, parallelism: u32, batch_size: u32, delay_ms: u64) -> BenchWorld {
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
        goal: "a benchmark".into(),
        standards: None,
        pages: andaime_controller::run::pages::Pages::default(),
        done_test: Some("pytest -q".into()),
        checks: vec![
            Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 600, ..Check::default() },
            Check { name: "clippy".into(), command: "cargo clippy".into(), timeout_secs: 600, ..Check::default() },
        ],
        clusters: Vec::new(),
        exclude_workers: Vec::new(),
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: parallelism,
        gate_batch_size: batch_size,
        gate_per_worker: 1,
        gate: GateSettings::default(),
        pool: andaime_controller::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: andaime_controller::run::FlowSettings::default(),
    };
    let (events, _) = broadcast::channel(4096);
    let (models, provider) = bench_models();
    let ctx = RunCtx {
        store,
        hub,
        repos,
        models,
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = BenchFake::new(bare.clone(), delay_ms);
    let main = bare.rev("refs/heads/main");
    for i in 0..k {
        let file = format!("src/t{i}.txt");
        let new = NewTask {
            key: format!("t{i}"),
            cluster: "build".into(),
            title: format!("task {i}"),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData { files: vec![file.clone()], done_test: "cargo test".into(), ..TaskData::default() },
        };
        let id = ctx.store.add_tasks(run_id, vec![new]).await.unwrap().unwrap()[0].clone();
        let branch = format!("task/{id}");
        bare.commit_src_file(&branch, &main, &format!("t{i}.txt"), &format!("t{i}\n"));
        let data = TaskData { branch, files: vec![file], done_test: "cargo test".into(), ..TaskData::default() };
        assert!(ctx.store.claim_task(&id, "builder-01", data).await.unwrap());
        ctx.store.gate_enter(run_id, &id).await.unwrap();
    }
    BenchWorld { _dir: dir, ctx, fake, bare, run_id, provider }
}

// ---- the benchmark run ----------------------------------------------------------------------------

struct BenchRun {
    label: &'static str,
    wall_ms: u128,
    merged: usize,
    cas_wins: u64,
    cas_losses_sibling: u64,
    cas_losses_external: u64,
    stale_rounds: u64,
    superseded: u64,
    send_backs: Vec<(String, u64)>,
    audit_requests: u64,
    audit_tokens: u64,
    batches_total: usize,
    batches_landed: usize,
    batches_failed: usize,
    batches_superseded: usize,
    queue_p50: u64,
    queue_p95: u64,
}

async fn run_config(
    label: &'static str,
    k: usize,
    delay_ms: u64,
    parallelism: u32,
    batch_size: u32,
    verbose: bool,
) -> BenchRun {
    let w = bench_world(k, parallelism, batch_size, delay_ms).await;
    let control = Arc::new(GateControl::new());
    let metrics = Arc::new(GateMetrics::new());
    let gate =
        Gate::with_control(w.ctx.clone(), Arc::clone(&w.fake) as Arc<dyn GateExec>, control.clone(), metrics.clone());
    let scheduler = GateScheduler::new(gate);
    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(900), Box::pin(scheduler.run())).await.expect("bench run finished");
    let wall_ms = started.elapsed().as_millis();
    let tasks = w.ctx.store.tasks(w.run_id).await.unwrap();
    let merged = tasks.iter().filter(|t| t.state == TaskState::Merged).count();
    let snapshot = metrics.snapshot(&andaime_controller::run::gate::SlotTable::default());
    let stats = andaime_controller::run::gate::attempt_stats(&w.ctx.store, w.run_id).await.unwrap();
    let attempts: Vec<GateAttemptRow> = w.ctx.store.gate_attempts_for_run(w.run_id).await.unwrap();
    let superseded = attempts.iter().filter(|a| a.state == AttemptState::Superseded).count();
    let batches: Vec<GateBatchRow> = w.ctx.store.gate_batches_for_run(w.run_id).await.unwrap();
    let batches_landed = batches.iter().filter(|b| b.state == BatchState::Merged).count();
    let batches_failed = batches.iter().filter(|b| b.state == BatchState::Failed).count();
    let batches_superseded = batches.iter().filter(|b| b.state == BatchState::Superseded).count();
    let audit_requests = w.provider.requests.load(Ordering::SeqCst);
    let audit_tokens = w.provider.tokens.load(Ordering::SeqCst);
    let run = BenchRun {
        label,
        wall_ms,
        merged,
        cas_wins: snapshot.cas_wins,
        cas_losses_sibling: snapshot.cas_losses_sibling,
        cas_losses_external: snapshot.cas_losses_external,
        stale_rounds: stats.stale_rounds,
        superseded: u64::try_from(superseded).unwrap_or(u64::MAX),
        send_backs: stats.send_backs_by_cause.clone(),
        audit_requests,
        audit_tokens,
        batches_total: batches.len(),
        batches_landed,
        batches_failed,
        batches_superseded,
        queue_p50: stats.queue_wait_ms.p50,
        queue_p95: stats.queue_wait_ms.p95,
    };
    if verbose {
        let cleaned = w.fake.cleaned.lock().unwrap().len();
        let abandoned = w.fake.abandoned.lock().unwrap().len();
        let _ = (cleaned, abandoned, &w.bare);
    }
    run
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(default)
}

#[tokio::test]
#[ignore = "wall-clock benchmark; run with --ignored --nocapture"]
async fn benchmark_serial_vs_parallel_vs_batch() {
    let k = usize::try_from(env_u64("GATE_BENCH_K", 8).max(2)).unwrap_or(8);
    let delay_ms = env_u64("GATE_BENCH_DELAY_MS", 150);
    let assert = std::env::var("GATE_BENCH_ASSERT").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    println!("gate batch benchmark: K={k}, delay_ms={delay_ms}, assert={assert}");
    let configs: [(&'static str, u32, u32); 5] = [
        ("serial p=1 b=1", 1, 1),
        ("parallel p=2 b=1", 2, 1),
        ("parallel p=4 b=1", 4, 1),
        ("batch p=2 b=2", 2, 2),
        ("batch p=4 b=4", 4, 4),
    ];
    let mut runs = Vec::new();
    for (label, parallelism, batch_size) in configs {
        let run = run_config(label, k, delay_ms, parallelism, batch_size, false).await;
        runs.push(run);
    }
    let serial_ms = runs[0].wall_ms.max(1) as f64;
    println!(
        "{:<18} {:>9} {:>8} {:>6} {:>18} {:>6} {:>10} {:>10} {:>11} {:>8} {:>24} {:>14}",
        "config",
        "wall_ms",
        "speedup",
        "merged",
        "cas_win/sib/ext",
        "stale",
        "superseded",
        "send_backs",
        "audit_req",
        "tokens",
        "batches(tot/mer/f/s)",
        "queue_p50/p95"
    );
    for run in &runs {
        let speedup = serial_ms / run.wall_ms.max(1) as f64;
        let send_backs: u64 = run.send_backs.iter().map(|(_, n)| *n).sum();
        let send_back_detail = if run.send_backs.is_empty() {
            "0".to_owned()
        } else {
            run.send_backs.iter().map(|(c, n)| format!("{c}:{n}")).collect::<Vec<_>>().join(",")
        };
        let batches =
            format!("{}/{}/{}/{}", run.batches_total, run.batches_landed, run.batches_failed, run.batches_superseded);
        println!(
            "{:<18} {:>9} {:>7.2}x {:>6} {:>7}/{:<4}/{:<4} {:>6} {:>10} {:>6}({:<3}) {:>8} {:>8} {:>13} {:>6}/{:<6}",
            run.label,
            run.wall_ms,
            speedup,
            run.merged,
            run.cas_wins,
            run.cas_losses_sibling,
            run.cas_losses_external,
            run.stale_rounds,
            run.superseded,
            send_backs,
            send_back_detail,
            run.audit_requests,
            run.audit_tokens,
            batches,
            run.queue_p50,
            run.queue_p95,
        );
    }
    if assert {
        for run in &runs {
            assert_eq!(run.merged, k, "{}: every task must merge", run.label);
        }
        for run in &runs {
            assert_eq!(
                run.batches_failed, 0,
                "{}: {} batch(es) failed in the benchmark fixture",
                run.label, run.batches_failed
            );
        }
        let serial = runs[0].wall_ms.max(1) as f64;
        for run in &runs[3..] {
            let speedup = serial / run.wall_ms.max(1) as f64;
            if k >= 8 {
                assert!(speedup >= 1.5, "{}: batch speedup {speedup:.2}x is below the 1.5x threshold", run.label);
            } else {
                assert!(speedup >= 1.1, "{}: batch speedup {speedup:.2}x is too small", run.label);
            }
        }
        for run in &runs[1..3] {
            let ratio = run.wall_ms as f64 / serial;
            assert!(ratio <= 1.5, "{}: parallel without batches exceeded serial by {:.2}x", run.label, ratio);
        }
    }
}
