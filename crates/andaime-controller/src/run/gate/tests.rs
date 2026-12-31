#![allow(clippy::large_futures)]

use super::attempt::{Ran, judge, judge_done_test, shell, tail};
use super::*;
use crate::git::Repos;
use crate::hub::Hub;
use crate::run::repo::{fingerprint, gate_branch};
use crate::run::{Check, ModelRole, Models, RunSettings, Spend, Unavailable};
use andaime_agent::{LadderConfig, Routes};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, ToolOutput, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{GateState, Store, TaskData, TestCounts};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;

fn shell_out(content: &str, meta: Value, is_error: bool) -> ToolOutput {
    let out = if is_error { ToolOutput::error(content) } else { ToolOutput::ok(content) };
    out.with_metadata(meta)
}

#[test]
fn checks_are_judged_by_exit_code_and_timeout() {
    assert_eq!(judge(&shell_out("ok\n[exit code: 0]", json!({"exit_code": 0}), false)), Ran::Passed);
    let failed = judge(&shell_out("boom\n[exit code: 2]", json!({"exit_code": 2}), false));
    assert_eq!(failed, Ran::Failed("boom\n[exit code: 2]".into()));
    let timed_out = judge(&shell_out("slow", json!({"exit_code": null, "timed_out": true}), true));
    assert!(matches!(timed_out, Ran::Failed(_)));
    let killed = judge(&shell_out("x", json!({"exit_code": null, "signal": 9}), false));
    assert!(matches!(killed, Ran::Failed(_)));
    let ran_out =
        "FAIL: build\n[the worker's memory ran out, with all that runs there, and 2 of its processes were killed.]";
    let of = |code: i32| judge(&shell_out(ran_out, json!({"exit_code": code}), false));
    assert!(matches!(of(1), Ran::Broken(_)) && of(0) == Ran::Passed, "its neighbours were at fault");
    let broken = judge(&ToolOutput::error("Error: the working directory gate/x does not exist."));
    assert_eq!(broken, Ran::Broken("Error: the working directory gate/x does not exist.".into()));
}

#[test]
fn broken_checks_from_a_lost_checkout_are_worker_faults() {
    assert!(super::attempt::broken_check_is_lost_checkout("Error: the working directory gate/x does not exist."));
    assert!(super::attempt::broken_check_is_lost_checkout("`agents/a/T-1` is not a checkout on this worker"));
    assert!(!super::attempt::broken_check_is_lost_checkout("Error: the check could not be run: no such toolchain"));
}

#[test]
fn a_done_test_passes_only_when_it_ran_tests_and_none_failed() {
    let ok = |log: &str| shell_out(log, json!({"exit_code": 0}), false);
    let five = TestCounts { passed: 5, failed: 0 };
    assert_eq!(judge_done_test(&ok("5 passed"), Some(five)), Ran::Passed);
    assert_eq!(judge_done_test(&ok("no runner summary"), None), Ran::Passed, "no counts: the exit code decides");
    let none = judge_done_test(&ok("0 passed; 12 filtered out"), Some(TestCounts::default()));
    assert!(matches!(&none, Ran::Failed(log) if log.contains("ran no test")), "{none:?}");
    let failed = judge_done_test(&ok("3 passed; 1 failed"), Some(TestCounts { passed: 3, failed: 1 }));
    assert!(matches!(&failed, Ran::Failed(log) if log.contains("1 test(s) failed")), "{failed:?}");
    let exit = judge_done_test(&shell_out("boom", json!({"exit_code": 1}), false), Some(five));
    assert_eq!(exit, Ran::Failed("boom".into()));
}

#[test]
fn fingerprints_are_stable_and_follow_the_command() {
    assert_eq!(fingerprint(""), "cbf29ce484222325");
    assert_eq!(fingerprint("a"), "af63dc4c8601ec8c", "FNV-1a, the same in every build");
    assert_ne!(fingerprint("cargo build"), fingerprint("cargo build --locked"));
    let id = format!("gate.T-001.12.3.check0-{}", fingerprint("cargo build"));
    assert!(andaime_store::valid_exec_id(&id), "{id}");
}

#[test]
fn gate_branches_are_valid_and_never_the_same_twice() {
    let row = |id: &str| TaskRow {
        id: id.into(),
        run_id: 1,
        seq: 1,
        cluster: "build".into(),
        title: String::new(),
        kind: "build".into(),
        priority: "normal".into(),
        state: andaime_store::TaskState::Gate,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: andaime_store::TaskData::default(),
    };
    let entry = GateRow {
        id: 12,
        run_id: 1,
        task_id: "T-001".into(),
        entered_at: 0,
        started_at: None,
        done_at: None,
        state: GateState::Checking,
        checks: Vec::new(),
        reason: String::new(),
        commit_sha: None,
        checks_commit_sha: None,
        checks_tree_sha: None,
    };
    let a = gate_branch(&row("T-001"), &entry, 3);
    let b = gate_branch(&row("T-001"), &entry, 3);
    assert!(a.starts_with("gate/T-001.12.3.") && crate::git::valid_branch(&a), "{a}");
    assert_ne!(a, b);
}

#[test]
fn the_log_keeps_its_end() {
    let log = format!("{}é\nthe last line", "x".repeat(10_000));
    let t = tail(&log, 20);
    assert!(t.starts_with("[…]\n") && t.ends_with("the last line"));
    assert!(t.len() <= 20 + "[…]\n".len());
    assert_eq!(tail("short\n", 20), "short");
}

#[test]
fn shell_timeouts_are_bounded() {
    let (input, timeout) = shell("cargo test", 0);
    assert_eq!(input, json!({"command": "cargo test", "timeout_secs": 1}));
    assert_eq!(timeout, Duration::from_secs(31));
    assert_eq!(shell("x", 99_999).0["timeout_secs"], 3600);
}

// ---- a run, its repository, its worker and its auditor, for the tests of the gate --------------

pub(super) fn test_git(dir: &Path, home: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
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
pub(super) struct TestRepo {
    pub(super) path: PathBuf,
    pub(super) home: PathBuf,
}

impl TestRepo {
    pub(super) fn rev(&self, r: &str) -> String {
        test_git(&self.path, &self.home, &["rev-parse", r])
    }

    pub(super) fn commit_on(&self, branch: &str, parent: &str, message: &str) -> String {
        let tree = self.rev(&format!("{parent}^{{tree}}"));
        let c = test_git(&self.path, &self.home, &["commit-tree", &tree, "-p", parent, "-m", message]);
        test_git(&self.path, &self.home, &["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

    fn merge(&self, branch: &str, gate_branch: &str) -> (String, String) {
        let main = self.rev("refs/heads/main");
        let task = self.rev(&format!("refs/heads/{branch}"));
        let tree = self.rev(&format!("{task}^{{tree}}"));
        let c = test_git(&self.path, &self.home, &["commit-tree", &tree, "-p", &main, "-p", &task, "-m", "merge"]);
        test_git(&self.path, &self.home, &["update-ref", &format!("refs/heads/{gate_branch}"), &c]);
        (main, c)
    }
}

/// A worker whose project done-test or configured check waits until the audit lens has started
/// its session.
pub(super) struct OverlapFake {
    pub(super) repo: TestRepo,
    pub(super) audit_started: Arc<Notify>,
    pub(super) project_ran: AtomicBool,
    pub(super) project_saw_audit: AtomicBool,
    pub(super) check_ran: AtomicBool,
    pub(super) check_saw_audit: AtomicBool,
}

#[async_trait]
impl GateExec for OverlapFake {
    fn workers(&self) -> Vec<String> {
        vec!["w-01".into()]
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let out = match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap();
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                let (base, commit) = self.repo.merge(branch, gate_branch);
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["app.py"], "stat": "app.py | 1 +", "patch": "+b", "truncated": false}).to_string(),
            ),
            ("shell", _) => {
                let command = call.input["command"].as_str().unwrap_or_default();
                match command {
                    "cargo test" => {
                        let log = "test result: ok. 5 passed; 0 failed; finished in 0.01s\n[exit code: 0]";
                        ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
                    }
                    "pytest -q" => {
                        self.project_ran.store(true, Ordering::SeqCst);
                        let overlapped =
                            tokio::time::timeout(Duration::from_secs(5), self.audit_started.notified()).await.is_ok();
                        self.project_saw_audit.store(overlapped, Ordering::SeqCst);
                        assert!(overlapped, "the project done-test waited for an audit that never started");
                        let log = "5 passed in 0.01s\n[exit code: 0]";
                        ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
                    }
                    "cargo build" => {
                        self.check_ran.store(true, Ordering::SeqCst);
                        let overlapped =
                            tokio::time::timeout(Duration::from_secs(5), self.audit_started.notified()).await.is_ok();
                        self.check_saw_audit.store(overlapped, Ordering::SeqCst);
                        assert!(overlapped, "the configured check waited for an audit that never started");
                        ToolOutput::ok("build ok\n[exit code: 0]").with_metadata(json!({"exit_code": 0}))
                    }
                    "pwd" => {
                        let cwd = call.cwd.as_deref().unwrap_or_default();
                        ToolOutput::ok(format!("/work/{cwd}\n"))
                    }
                    other => return Err(GateError::Worker(format!("unexpected shell command `{other}`"))),
                }
            }
            ("read", _) => ToolOutput::ok("print('a')"),
            other => return Err(GateError::Worker(format!("unexpected call {other:?}"))),
        };
        Ok(out)
    }
}

pub(super) struct AuditProvider {
    pub(super) audit_started: Arc<Notify>,
}

#[async_trait]
impl Provider for AuditProvider {
    fn id(&self) -> &str {
        "bulk"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.audit_started.notify_one();
        let events = vec![
            Ok(StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "verdict".into() }),
            Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: json!({"decision": "approve"}).to_string() }),
            Ok(StreamEvent::Usage { usage: Usage { input_tokens: 10, output_tokens: 1, ..Usage::default() } }),
            Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub(super) struct AuditModels {
    pub(super) routes: Routes,
}

impl Models for AuditModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        assert_eq!(role, ModelRole::Audit);
        Ok(self.routes.clone())
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

/// A run of project `demo` on a repository with one commit, in `dir`, and no model.
pub(super) async fn test_run(dir: &Path, settings: RunSettings) -> RunCtx {
    let (home, src) = (dir.join("home"), dir.join("src"));
    for d in [&home, &src] {
        std::fs::create_dir_all(d).unwrap();
    }
    test_git(&src, &home, &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('a')\n").unwrap();
    test_git(&src, &home, &["add", "."]);
    test_git(&src, &home, &["commit", "--quiet", "-m", "first"]);
    let repos = Arc::new(Repos::new(dir).unwrap());
    repos.init("demo").await.unwrap();
    repos.import("demo", &src).await.unwrap();
    let store = Store::open(&dir.join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    RunCtx {
        store,
        hub,
        repos,
        models: Arc::new(NoModels),
        settings: Arc::new(settings),
        run_id,
        names: crate::run::names::Names::default(),
        events: broadcast::channel(256).0,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    }
}

struct NoModels;

impl Models for NoModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

pub(super) fn test_settings() -> RunSettings {
    RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: crate::run::pages::Pages::default(),
        done_test: Some("pytest -q".into()),
        checks: Vec::<Check>::new(),
        clusters: Vec::new(),
        exclude_workers: Vec::new(),
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate: crate::run::GateSettings::default(),
        pool: crate::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        critic: crate::config::CriticSection::default(),
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: crate::run::FlowSettings::default(),
    }
}

#[test]
fn send_back_hold_limits_are_separated_only_when_optimistic_or_configured() {
    let data = |send: u32, conflicts: u32| TaskData {
        send_backs: send,
        conflict_send_backs: conflicts,
        ..TaskData::default()
    };
    // Legacy default (max_conflict_send_backs = 0): every send-back counts alike.
    let legacy = test_settings();
    assert!(!super::send_back_holds(&legacy, &data(2, 2)));
    assert!(super::send_back_holds(&legacy, &data(3, 2)), "2 conflicts + 1 check still holds at 3 under legacy");
    assert!(super::send_back_holds(&legacy, &data(3, 0)));
    // Optimistic policy with the default conflict limit = max_send_backs: pure histories hold at
    // the same count, mixed histories hold later (each cause at its own limit).
    let mut optimistic = test_settings();
    optimistic.lease_policy = andaime_store::LeasePolicy::Optimistic;
    assert!(!super::send_back_holds(&optimistic, &data(3, 2)));
    assert!(super::send_back_holds(&optimistic, &data(3, 3)), "3 conflicts hold at 3");
    assert!(super::send_back_holds(&optimistic, &data(5, 2)), "3 non-conflict send-backs hold at 3");
    assert!(!super::send_back_holds(&optimistic, &data(3, 1)), "2 others + 1 conflict still below both limits");
    // An explicit conflict limit separates even under the legacy policy.
    let mut explicit = test_settings();
    explicit.max_conflict_send_backs = 2;
    assert!(!super::send_back_holds(&explicit, &data(2, 1)));
    assert!(super::send_back_holds(&explicit, &data(2, 2)), "conflicts hold at their own limit 2");
    assert!(!super::send_back_holds(&explicit, &data(3, 1)), "non-conflict count is 2, below max_send_backs 3");
    assert!(super::send_back_holds(&explicit, &data(4, 2)), "3 non-conflict send-backs hold at 3");
}
