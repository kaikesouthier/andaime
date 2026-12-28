//! Merge-verification and no-op/empty-branch handling against a real repository on the
//! controller and fake workers that answer from a journal by exec id.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::large_futures)]

use andaime_agent::{LadderConfig, Routes};
use andaime_controller::git::{MAIN, Repos};
use andaime_controller::hub::Hub;
use andaime_controller::run::gate::{
    BatchOutcome, Before, ExecCall, Gate, GateError, GateExec, GateMetrics, Step, run_batch,
};
use andaime_controller::run::repo;
use andaime_controller::run::{Check, ModelRole, Models, RunCtx, RunSettings, Spend, Unavailable};
use andaime_core::{ToolOutput, Usage, UsageRole};
use andaime_store::{
    AttemptCarry, AttemptState, AttemptTimings, GateState, NewGateBatchEntry, NewTask, Store, TaskData, TaskState,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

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

    fn commit_on(&self, branch: &str, parent: &str, message: &str) -> String {
        let tree = self.rev(&format!("{parent}^{{tree}}"));
        let c = self.git(&["commit-tree", &tree, "-p", parent, "-m", message]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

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

    fn contains(&self, ancestor: &str, commit: &str) -> bool {
        std::process::Command::new("git")
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["merge-base", "--is-ancestor", ancestor, commit])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    fn exists(&self, r: &str) -> bool {
        std::process::Command::new("git")
            .current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["rev-parse", "--quiet", "--verify", r])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    fn merge_commit(&self, base: &str, head: &str, branch: &str) -> String {
        let tree = self.git(&["merge-tree", "--write-tree", base, head]);
        let tree = tree.lines().next().unwrap().to_owned();
        let c = self.git(&["commit-tree", &tree, "-p", base, "-p", head, "-m", "merge"]);
        self.git(&["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }
}

struct Fake {
    bare: Bare,
    journal: Mutex<HashMap<String, ToolOutput>>,
    ran: Mutex<Vec<ExecCall>>,
    /// Answer like the old worker on a no-op: `merged: true`, `commit == base`, no `head`/`no_op`.
    legacy_no_op: AtomicBool,
    /// Move the task branch right after the merge, before the controller verifies it.
    branch_race: AtomicBool,
    raced_head: Mutex<Option<String>>,
    /// Merge onto this commit instead of main.
    base_override: Mutex<Option<String>>,
    /// Answer `no_op: true` for a branch that is not contained in main.
    lie_no_op: AtomicBool,
}

impl Fake {
    fn new(bare: Bare) -> Arc<Self> {
        Arc::new(Self {
            bare,
            journal: Mutex::default(),
            ran: Mutex::default(),
            legacy_no_op: AtomicBool::new(false),
            branch_race: AtomicBool::new(false),
            raced_head: Mutex::default(),
            base_override: Mutex::default(),
            lie_no_op: AtomicBool::new(false),
        })
    }

    fn run(&self, call: &ExecCall) -> ToolOutput {
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap();
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                let main = self.bare.rev("refs/heads/main");
                let task_head = self.bare.rev(&format!("refs/heads/{branch}"));
                if self.legacy_no_op.load(Ordering::SeqCst) {
                    // The old worker pushed main to the gate branch and answered commit == base.
                    self.bare.git(&["update-ref", &format!("refs/heads/{gate_branch}"), &main]);
                    return ToolOutput::ok(
                        json!({"merged": true, "base": main, "commit": main, "conflicts": []}).to_string(),
                    );
                }
                if self.lie_no_op.load(Ordering::SeqCst) {
                    return ToolOutput::ok(
                        json!({
                            "merged": true, "no_op": true, "base": main, "head": task_head, "commit": main,
                            "tree": self.bare.rev("refs/heads/main^{tree}"), "clean": true, "conflicts": [],
                        })
                        .to_string(),
                    );
                }
                let base = self.base_override.lock().unwrap().clone().unwrap_or_else(|| main.clone());
                if task_head == base || self.bare.contains(&task_head, &base) {
                    return ToolOutput::ok(
                        json!({
                            "merged": true, "no_op": true, "base": base, "head": task_head, "commit": base,
                            "tree": self.bare.rev(&format!("{base}^{{tree}}")), "clean": true, "conflicts": [],
                        })
                        .to_string(),
                    );
                }
                let commit = self.bare.merge_commit(&base, &task_head, gate_branch);
                let tree = self.bare.rev(&format!("{commit}^{{tree}}"));
                if self.branch_race.swap(false, Ordering::SeqCst) {
                    let moved = self.bare.commit_on(branch, &task_head, "moved during the merge");
                    *self.raced_head.lock().unwrap() = Some(moved);
                }
                ToolOutput::ok(
                    json!({
                        "merged": true, "no_op": false, "base": base, "head": task_head, "commit": commit,
                        "tree": tree, "clean": true, "conflicts": [],
                    })
                    .to_string(),
                )
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["app.py"], "stat": " app.py | 2 +-", "patch": "-a\n+b", "truncated": false})
                    .to_string(),
            ),
            ("shell", _) => {
                let command = call.input["command"].as_str().unwrap();
                if command == "pwd" {
                    return ToolOutput::ok(format!(
                        "/work/{}\n",
                        call.input.get("cwd").and_then(Value::as_str).unwrap_or_default()
                    ));
                }
                let log = "test result: ok. 5 passed; 0 failed; finished in 0.01s\n[exit code: 0]";
                ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
            }
            ("read", _) => ToolOutput::ok("print('b')"),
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
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        if let Some(out) = self.journal.lock().unwrap().get(&call.id) {
            return Ok(out.clone());
        }
        self.ran.lock().unwrap().push(call.clone());
        let out = self.run(&call);
        self.journal.lock().unwrap().insert(call.id, out.clone());
        Ok(out)
    }
}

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
    task_commit: String,
    gate_id: i64,
}

async fn world() -> World {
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
    store
        .add_tasks(
            run_id,
            vec![NewTask {
                key: "a".into(),
                cluster: "build".into(),
                title: "task a".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData { done_test: "cargo test".into(), ..TaskData::default() },
            }],
        )
        .await
        .unwrap()
        .unwrap();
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
    let (events_tx, _events) = broadcast::channel(4096);
    let ctx = RunCtx {
        store,
        hub,
        repos,
        models: Arc::new(NoModels) as Arc<dyn Models>,
        settings: Arc::new(settings),
        run_id,
        names: andaime_controller::run::names::Names::default(),
        events: events_tx,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Fake::new(bare.clone());
    World { _dir: dir, ctx, fake, bare, task_commit, gate_id }
}

impl World {
    fn gate(&self) -> Gate {
        Gate::new(self.ctx.clone(), Arc::clone(&self.fake) as Arc<dyn GateExec>)
    }

    async fn task(&self) -> andaime_store::TaskRow {
        self.ctx.store.task("T-001").await.unwrap().unwrap()
    }

    async fn entry(&self) -> andaime_store::GateRow {
        self.ctx.store.gate_row(self.gate_id).await.unwrap().unwrap()
    }

    fn main(&self) -> String {
        self.bare.rev("refs/heads/main")
    }

    fn ran(&self) -> Vec<ExecCall> {
        self.fake.ran.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn an_empty_branch_is_sent_back_without_an_attempt_or_hold() {
    let w = world().await;
    let main = w.main();
    w.bare.git(&["update-ref", "refs/heads/task/T-001", &main]);
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let task = w.task().await;
    assert_eq!((task.state, task.data.send_backs), (TaskState::SentBack, 1));
    let entry = w.entry().await;
    assert_eq!(entry.state, GateState::SentBack);
    assert!(entry.reason.contains("no commits beyond main"), "{}", entry.reason);
    assert!(w.ran().is_empty(), "no merge was attempted for an empty branch: {:?}", w.ran());
    assert!(w.ctx.store.gate_attempts(w.gate_id).await.unwrap().is_empty(), "no attempt row");
    assert_eq!(w.main(), main);
}

#[tokio::test]
async fn an_already_merged_branch_finalizes_books_without_moving_main_or_holding() {
    let w = world().await;
    let new_main = w.bare.commit_on(MAIN, &w.task_commit, "main advanced over the task");
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let task = w.task().await;
    assert_eq!((task.state, task.data.send_backs), (TaskState::Merged, 0));
    let entry = w.entry().await;
    assert_eq!(entry.state, GateState::Merged);
    assert!(w.ran().is_empty(), "books-only: no merge, check or diff ran: {:?}", w.ran());
    assert_eq!(w.main(), new_main, "main never moved");
    assert!(!w.bare.exists("refs/heads/task/T-001"), "the already-merged branch is deleted");
    let attempts = w.ctx.store.gate_attempts(w.gate_id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!((attempts[0].state, attempts[0].failures), (AttemptState::Merged, 0));
}

#[tokio::test]
async fn a_legacy_worker_no_op_merge_is_detected_by_the_controller_and_finalized_books_only() {
    let w = world().await;
    let main = w.main();
    // A zero-commit branch at main; claim the attempt by hand so the gate runs the legacy merge.
    w.bare.git(&["update-ref", "refs/heads/task/T-001", &main]);
    w.fake.legacy_no_op.store(true, Ordering::SeqCst);
    let task_row = w.ctx.store.task("T-001").await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let gate_branch = format!("gate/T-001.{}.0.old", w.gate_id);
    let attempt = w
        .ctx
        .store
        .claim_gate_attempt(
            w.gate_id,
            0,
            0,
            "w-01",
            "gate-attempts/demo/old",
            &gate_branch,
            &fp,
            "",
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done, "the no-op landed books-only");
    let row = w.ctx.store.gate_attempt(attempt.id).await.unwrap().unwrap();
    assert_eq!((row.state, row.failures), (AttemptState::Merged, 0), "not an infra failure");
    assert_eq!(row.merged_sha.as_deref(), Some(main.as_str()));
    assert_eq!(row.task_head_sha.as_deref(), Some(main.as_str()));
    assert_eq!(w.task().await.state, TaskState::Merged);
    assert_eq!(w.entry().await.state, GateState::Merged);
    assert_eq!(w.main(), main, "a no-op never moves main");
    assert!(!w.bare.exists(&format!("refs/heads/{gate_branch}")), "the old worker's spurious gate branch is deleted");
    assert!(w.ran().iter().any(|c| c.tool == "repo" && c.input["action"] == "merge"));
}

#[tokio::test]
async fn a_task_branch_moving_during_the_merge_is_superseded_not_infra() {
    let w = world().await;
    let old_head = w.bare.rev("refs/heads/task/T-001");
    w.fake.branch_race.store(true, Ordering::SeqCst);
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let new_head = w.fake.raced_head.lock().unwrap().clone().expect("the branch moved during the first merge");
    assert_ne!(old_head, new_head, "the branch moved during the first merge");
    assert!(w.bare.contains(&new_head, &w.main()), "the moved head was merged on the retry");
    assert_eq!(w.task().await.state, TaskState::Merged);
    let attempts = w.ctx.store.gate_attempts(w.gate_id).await.unwrap();
    assert!(attempts.len() >= 2, "{attempts:?}");
    let first = attempts.iter().find(|a| a.attempt_no == 0).expect("first attempt");
    assert_eq!(first.state, AttemptState::Superseded);
    assert_eq!(first.cause, "task_branch_changed", "a branch-head race is not a worker fault");
    assert_eq!(first.failures, 0, "it must not count toward holds");
    let last = attempts.iter().max_by_key(|a| a.attempt_no).expect("last attempt");
    assert_eq!(last.state, AttemptState::Merged);
}

#[tokio::test]
async fn a_merge_whose_base_is_not_on_main_is_a_worker_fault_not_a_stale_move() {
    let w = world().await;
    let main = w.main();
    let orphan = w.bare.commit_on("orphan-base", &main, "an orphan base");
    *w.fake.base_override.lock().unwrap() = Some(orphan.clone());
    let mut gate = w.gate();
    let step = gate.step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("not on main's history")), "{step:?}");
    assert_eq!(w.main(), main, "main did not move");
    assert_eq!(w.task().await.state, TaskState::Gate, "not held or sent back");
    let attempts = w.ctx.store.gate_attempts(w.gate_id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    let row = &attempts[0];
    assert_eq!((row.state, row.cause.as_str()), (AttemptState::Superseded, "worker_fault"));
    assert_eq!((row.failures, row.moves, row.external_moves), (0, 0, 0), "no failure or move budget burned");
    assert_eq!(row.base_sha.as_deref(), None, "no candidate was recorded");
}

#[tokio::test]
async fn batch_step_merge_no_op_is_a_member_failure_not_infra() {
    let w = world().await;
    let main = w.main();
    w.fake.lie_no_op.store(true, Ordering::SeqCst);
    let task_row = w.ctx.store.task("T-001").await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let attempt = w
        .ctx
        .store
        .claim_gate_attempt(
            w.gate_id,
            0,
            0,
            "w-01",
            "gate-attempts/demo/old",
            "gate/T-001.old.0.0",
            &fp,
            "",
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let merged = w.bare.merge_commit(&main, &w.task_commit, "gate/T-001.old.0.0");
    let tree = w.bare.rev(&format!("{merged}^{{tree}}"));
    assert!(w.ctx.store.attempt_record_candidate(attempt.id, &main, &w.task_commit, &merged, &tree).await.unwrap());
    assert!(w.ctx.store.attempt_ready(attempt.id, &[], None, None, None, &AttemptTimings::default()).await.unwrap());
    let plan_fp = repo::batch_plan_fingerprint(&w.ctx.settings);
    let ulid = repo::new_ulid();
    let entries =
        vec![NewGateBatchEntry { gate_id: w.gate_id, attempt_id: attempt.id, task_id: "T-001".into(), rank: 0 }];
    let batch = w
        .ctx
        .store
        .create_gate_batch(w.ctx.run_id, &main, &plan_fp, "w-01", "gate-batches/demo/", &ulid, &entries)
        .await
        .unwrap()
        .unwrap();
    let batch_entries = w.ctx.store.gate_batch_entries(batch.id).await.unwrap();
    let metrics = Arc::new(GateMetrics::new());
    let outcome =
        run_batch(&w.ctx, &(Arc::clone(&w.fake) as Arc<dyn GateExec>), &metrics, batch, batch_entries, Before::Nothing)
            .await;
    match outcome {
        BatchOutcome::Failed { step, cause, reason } => {
            assert_eq!((step, cause), (Some(0), "no_op_member"), "{reason}");
            assert!(reason.contains("no-op"), "{reason}");
        }
        _ => panic!("a no-op batch step must fail over to serial landing, not infra-retry"),
    }
    assert!(w.ran().iter().any(|c| c.input["action"] == "merge"), "the merge step ran and was classified");
}

#[tokio::test]
async fn batch_member_already_contained_in_the_base_is_excluded_before_any_merge() {
    let w = world().await;
    let main = w.main();
    w.bare.git(&["update-ref", "refs/heads/task/T-001", &main]);
    let task_row = w.ctx.store.task("T-001").await.unwrap().unwrap();
    let fp = repo::plan_fingerprint(&w.ctx.settings, &task_row);
    let attempt = w
        .ctx
        .store
        .claim_gate_attempt(
            w.gate_id,
            0,
            0,
            "w-01",
            "gate-attempts/demo/old",
            "gate/T-001.old.0.0",
            &fp,
            "",
            AttemptCarry::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let tree = w.bare.rev("refs/heads/main^{tree}");
    assert!(w.ctx.store.attempt_record_candidate(attempt.id, &main, &main, &main, &tree).await.unwrap());
    assert!(w.ctx.store.attempt_ready(attempt.id, &[], None, None, None, &AttemptTimings::default()).await.unwrap());
    let plan_fp = repo::batch_plan_fingerprint(&w.ctx.settings);
    let ulid = repo::new_ulid();
    let entries =
        vec![NewGateBatchEntry { gate_id: w.gate_id, attempt_id: attempt.id, task_id: "T-001".into(), rank: 0 }];
    let batch = w
        .ctx
        .store
        .create_gate_batch(w.ctx.run_id, &main, &plan_fp, "w-01", "gate-batches/demo/", &ulid, &entries)
        .await
        .unwrap()
        .unwrap();
    let batch_entries = w.ctx.store.gate_batch_entries(batch.id).await.unwrap();
    let metrics = Arc::new(GateMetrics::new());
    let outcome =
        run_batch(&w.ctx, &(Arc::clone(&w.fake) as Arc<dyn GateExec>), &metrics, batch, batch_entries, Before::Nothing)
            .await;
    match outcome {
        BatchOutcome::Failed { step, cause, reason } => {
            assert_eq!((step, cause), (Some(0), "no_op_member"), "{reason}");
            assert!(reason.contains("already contained"), "{reason}");
        }
        _ => panic!("an already-contained member must fail the batch over to serial landing"),
    }
    assert!(w.ran().is_empty(), "no merge ran for an already-contained member: {:?}", w.ran());
}
