//! How a preflight ends: the task goes on, or it enters the gate, and what is kept of it.

use crate::link::{FakeLink, PROBE, shell_ok};
use crate::world::{World, check, expected_env, gate, world};
use andaime_controller::run::gate::{CleanOutcome, ExecCall, Gate, GateError, GateExec, GateScheduler};
use andaime_controller::run::host::WorkerLink;
use andaime_controller::run::repo;
use andaime_controller::run::{CacheMode, ControllerTool, GateSettings};
use andaime_core::ToolOutput;
use andaime_store::{CheckCacheEntry, CheckKey, GATE_CACHE_SCHEMA, NewExec, PreflightState, TaskState, TestCounts};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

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

/// The writer of work that fails two checks hears of both, whatever passes between them.
#[tokio::test]
async fn all_checks_that_fail_are_told_in_one_answer() {
    let checks =
        vec![check("lint", "lint all", true), check("docs", "docs all", true), check("unit", "unit all", true)];
    let w = world(gate(true, false, 300, CacheMode::Off, None), checks, "cargo test").await;
    w.link.set_command("lint all", shell_ok("b.py: unused import\n[exit code: 1]", 1));
    w.link.set_command("unit all", shell_ok("1 failed\n[exit code: 1]", 1));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.6", &World::finish_args()).await;
    assert!(r.is_error && r.content.starts_with("Error: the task is not finished, for 2 reasons."), "{}", r.content);
    for part in ["1. The pre-gate check `lint` failed", "b.py: unused import", "2. The pre-gate check `unit` failed"] {
        assert!(r.content.contains(part), "{part} is missing in: {}", r.content);
    }
    let pf = w.store.task(&w.task).await.unwrap().unwrap().data.preflight.unwrap();
    assert_eq!((pf.state, pf.detail.as_str()), (PreflightState::Failed, "check `lint` failed; check `unit` failed"));
    let states: Vec<_> = pf.checks.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect();
    assert_eq!(states, [("lint", "fail"), ("docs", "pass"), ("unit", "fail")]);

    // The last one cannot be told of any more: what failed before it still counts.
    *w.link.error_on_command.lock().unwrap() = Some("unit all".to_owned());
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.7", &World::finish_args()).await;
    assert!(r.is_error && r.content.starts_with("Error: the pre-gate check `lint` failed"), "{}", r.content);
    assert!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().is_empty());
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
