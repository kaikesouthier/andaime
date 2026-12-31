//! The auditor beside the checks: sessions of its own, and a word that stands.

use crate::batch_kit::BATCH_TEST_LOCK;
use crate::models::{JointAuditProvider, StrictOnce, audit_models, joint_audit_models};
use crate::worker::{Hold, worker_cfg};
use crate::world::{World, spawn_scheduler, wait_until, world, world_full, world_settings};
use andaime_agent::Routes;
use andaime_controller::run::gate::{Gate, GateControl, GateExec, GateMetrics, GateScheduler};
use andaime_controller::run::{Check, ModelRole, Models, RunCtx, RunEvent, Spend, Unavailable};
use andaime_core::{Usage, UsageRole};
use andaime_provider::Provider;
use andaime_store::{AttemptState, BatchState, GateBatchRow, TaskState};
use serde_json::json;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Barrier;

#[tokio::test]
async fn parallel_audits_have_distinct_sessions_and_exec_prefixes() {
    let ready = Arc::new(Barrier::new(2));
    let w = world_full(
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
        joint_audit_models(Arc::clone(&ready)),
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merge after their concurrent audits", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let prefixes: HashSet<String> = w
        .fake
        .ran()
        .iter()
        .filter(|c| c.tool == "shell" && c.input["command"] == "pwd")
        .filter_map(|c| c.id.strip_suffix(".pwd").map(str::to_owned))
        .collect();
    assert!(
        prefixes.contains(&format!("gate.{a}.{ga}.0.audit1")),
        "each audit runs under its own entry-scoped prefix: {prefixes:?}"
    );
    assert!(prefixes.contains(&format!("gate.{b}.{gb}.0.audit1")), "{prefixes:?}");
    assert!(prefixes.len() >= 2, "the two concurrent audits kept distinct prefixes: {prefixes:?}");
    for (task, gate) in [(&a, ga), (&b, gb)] {
        let prefix = format!("gate.{task}.{gate}.0.audit1.pwd");
        assert_eq!(w.fake.ran().iter().filter(|c| c.id == prefix).count(), 1, "one pwd per audit: {prefix}");
    }
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main), "each verdict bound its own merge commit");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// B is approved while its check still runs, and loses main to A. Its next attempt merges the
/// same change, so the approval stands and the auditor is not asked again.
#[tokio::test]
async fn an_approval_stands_for_the_next_attempt_of_the_same_change() {
    // Neither is approved before both are asked: A cannot land before B's audit has begun.
    let auditor = Arc::new(JointAuditProvider { ready: Arc::new(Barrier::new(2)), calls: AtomicUsize::new(0) });
    let w = world_full(
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
        audit_models(Arc::clone(&auditor) as Arc<dyn Provider>),
    )
    .await;
    let hold = w.fake.set_worker_hold("w-02", "cargo build", 0);
    let (a, _, _) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A merges and B is audited in its slow check", || async {
        w.task_state(&a).await == TaskState::Merged
            && auditor.calls.load(Ordering::SeqCst) == 2
            && w.fake.hold_waiting() == 1
    })
    .await;
    hold.permits.add_permits(1);
    wait_until("B merges", || async { w.task_state(&b).await == TaskState::Merged }).await;
    let attempts = w.ctx.store.gate_attempts(gb).await.unwrap();
    let lost = attempts.iter().find(|x| x.attempt_no == 0).unwrap();
    assert_eq!((lost.state, lost.cause.as_str()), (AttemptState::Superseded, "main_moved_sibling"));
    let merged = attempts.iter().find(|x| x.state == AttemptState::Merged).expect("a later attempt merged");
    let audit = merged.checks.iter().find(|c| c.name == "audit").expect("it shows its audit");
    assert_eq!((audit.state.as_str(), audit.cached), ("pass", true));
    assert_eq!(auditor.calls.load(Ordering::SeqCst), 2, "one audit for each change");
    assert!(w.bare.contains(&cb, &w.main()));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// No model is configured once the budget is back, so tasks merge on their checks alone.
struct SpentModels(AtomicBool);

impl Models for SpentModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        if self.0.load(Ordering::SeqCst) {
            return Err(Unavailable::OverBudget { provider: "control".into() });
        }
        Err(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _key: Option<&str>, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

/// While the audit model's budget is spent no attempt is claimed; nothing tells the gate when it
/// is back, so its next maintenance pass finds out.
#[tokio::test]
async fn no_attempt_is_claimed_while_the_audit_model_is_away() {
    let w = world(1, vec![worker_cfg("w-01", 4, true)]).await;
    let (a, _, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let models = Arc::new(SpentModels(AtomicBool::new(true)));
    let ctx = RunCtx { models: Arc::clone(&models) as Arc<dyn Models>, ..w.ctx.clone() };
    let (handle, _metrics, _control) = spawn_scheduler(&w, ctx, None, Some(Duration::from_millis(500)), None);
    let told = || async {
        let events = w.ctx.store.recent_events(50).await.unwrap();
        events.iter().filter(|e| e.title.contains("waits for an audit model")).count()
    };
    wait_until("the gate says that it waits", || async { told().await >= 1 }).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(told().await, 1, "it says so once");
    assert!(w.ctx.store.gate_attempts(ga).await.unwrap().is_empty(), "no attempt keeps a worker");
    models.0.store(false, Ordering::SeqCst);
    wait_until("the task merges", || async { w.task_state(&a).await == TaskState::Merged }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

#[tokio::test]
async fn batch_audit_sessions_distinct_across_concurrent_members() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let ready = Arc::new(Barrier::new(2));
    let w = world_settings(
        2,
        2,
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 600, ..Check::default() }],
        None,
        vec![worker_cfg("w-01", 4, true), worker_cfg("w-02", 4, true)],
        joint_audit_models(Arc::clone(&ready)),
    )
    .await;
    let (a, ca, ga) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (b, cb, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("both tasks merge after their concurrent audits", || async {
        w.task_state(&a).await == TaskState::Merged && w.task_state(&b).await == TaskState::Merged
    })
    .await;
    let batches = w.batches().await;
    let fell = |b: &GateBatchRow| !matches!(b.state, BatchState::Merged | BatchState::Superseded);
    assert!(!batches.is_empty() && !batches.iter().any(fell), "they land with a group: {batches:?}");
    let prefixes: HashSet<String> = w
        .fake
        .ran()
        .iter()
        .filter(|c| c.tool == "shell" && c.input["command"] == "pwd")
        .filter_map(|c| c.id.strip_suffix(".pwd").map(str::to_owned))
        .collect();
    for (task, gate) in [(&a, ga), (&b, gb)] {
        assert!(
            prefixes.contains(&format!("gate.{task}.{gate}.0.audit1")),
            "each member audit keeps its own prefix: {prefixes:?}"
        );
        let attempts = w.ctx.store.gate_attempts(gate).await.unwrap();
        let first = attempts.iter().find(|x| x.attempt_no == 0).unwrap();
        assert_eq!(first.audits, 1, "the audit ran once on the individual candidate");
        assert!(first.checks.iter().any(|c| c.name == "audit" && c.state == "pass"));
        let row = w.ctx.store.gate_row(gate).await.unwrap().unwrap();
        assert_eq!(row.checks_tree_sha.as_deref(), first.tree_sha.as_deref());
        assert!(w.bare.contains(row.commit_sha.as_deref().unwrap(), &w.main()));
    }
    assert!(
        !prefixes.iter().any(|p| p.starts_with("batch.")),
        "the batch itself runs no audit; member audits stay bound to their attempts: {prefixes:?}"
    );
    let main = w.main();
    assert!(w.bare.contains(&ca, &main) && w.bare.contains(&cb, &main));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

// ---- what the audit asks for is told while the checks run -------------------------------------------

/// One gate place and a strict auditor. A is audited while its first check hangs.
async fn world_of_a_strict_audit() -> (World, String, i64, Hold) {
    let check = |name: &str, command: &str| Check {
        name: name.into(),
        command: command.into(),
        timeout_secs: 300,
        ..Check::default()
    };
    let checks = vec![check("build", "cargo build"), check("lint", "cargo clippy")];
    let w = world_full(1, checks, None, vec![worker_cfg("w-01", 4, true)], audit_models(Arc::<StrictOnce>::default()))
        .await;
    let hold = w.fake.set_hold("cargo build", 0);
    let (a, _, gate) = w.add_task("a", &["a.txt"], "a.txt", "a", "").await;
    (w, a, gate, hold)
}

/// The audit sends A back while its checks run: A is back at once. The checks go on in their place, and
/// what fails in them is added to the reason and told whoever works on A by then.
#[tokio::test]
async fn a_rejection_is_told_while_the_checks_run_and_what_they_find_is_added() {
    let (w, a, gate, hold) = world_of_a_strict_audit().await;
    w.fake.failing.lock().unwrap().insert("cargo clippy".into());
    let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let live = {
        let told = Arc::clone(&told);
        andaime_controller::run::LiveSessions::none()
            .with_tell(move |task, found| told.lock().unwrap().push((task.to_owned(), found.to_owned())))
    };
    let exec = Arc::clone(&w.fake) as Arc<dyn GateExec>;
    let (control, metrics) = (Arc::new(GateControl::new()), Arc::new(GateMetrics::new()));
    let gate_of_run = Gate::with_control(w.ctx.clone(), exec, control, metrics).with_live(live);
    let handle = tokio::spawn(GateScheduler::new(gate_of_run).with_dir_grace(Duration::ZERO).run());
    wait_until("A is back", || async { w.task_state(&a).await == TaskState::SentBack }).await;
    assert_eq!(w.fake.hold_waiting(), 1, "its check still runs");
    let reason = async || w.ctx.store.gate_reason(&a).await.unwrap().unwrap();
    assert_eq!(reason().await, "The audit sent it back:\n- The key is logged.");
    assert!(!w.gate_branches().is_empty(), "a second run of a check needs the merged commit");

    let (b, _, gate_b) = w.add_task("b", &["b.txt"], "b.txt", "b", "").await;
    w.ctx.emit(RunEvent::Gate);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(w.ctx.store.gate_attempts(gate_b).await.unwrap().is_empty(), "the gate's only place is taken");
    assert!(w.fake.cleaned.lock().unwrap().is_empty(), "its checkout is in use");

    hold.permits.add_permits(1);
    wait_until("the failed check is told", || async { !told.lock().unwrap().is_empty() }).await;
    let all = reason().await;
    assert!(all.starts_with("The audit sent it back:\n- The key is logged.\n\nIts checks ran on"), "{all}");
    assert!(all.contains("The check `lint` failed"), "{all}");
    let (task, found) = told.lock().unwrap()[0].clone();
    assert!(task == a && found.contains("The check `lint` failed"), "{found}");
    let attempt = w.only_attempt(gate).await;
    assert_eq!((attempt.state, attempt.cause.as_str()), (AttemptState::SentBack, "audit"));
    let ended: Vec<(&str, &str)> = attempt.checks.iter().map(|c| (c.name.as_str(), c.state.as_str())).collect();
    assert_eq!(ended, [("build", "pass"), ("lint", "fail"), ("audit", "fail")]);
    let failed = w.ctx.store.failed_gate_checks(w.run_id, 0, 9).await.unwrap();
    assert!(failed.iter().any(|(task, said, _)| *task == a && said.contains("`lint` failed")), "{failed:?}");
    assert_eq!(w.ctx.store.task(&a).await.unwrap().unwrap().data.send_backs, 1, "it is one round");
    wait_until("B is checked", || async { w.task_state(&b).await == TaskState::SentBack }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A new version of A is in the gate before the checks of the old one ended. They are stopped, and the
/// new one has their place.
#[tokio::test]
async fn the_checks_of_a_version_that_was_mended_already_are_stopped() {
    let (w, a, gate, _hold) = world_of_a_strict_audit().await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A is back", || async { w.task_state(&a).await == TaskState::SentBack }).await;
    *w.fake.hold.lock().unwrap() = None;
    let branch = format!("task/{a}");
    w.bare.commit_file(&branch, &branch, "a.txt", "a, mended");
    let data = w.ctx.store.task(&a).await.unwrap().unwrap().data;
    assert!(w.ctx.store.claim_task(&a, "builder-01", data).await.unwrap());
    w.ctx.store.gate_enter(w.run_id, &a).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("A is merged", || async { w.task_state(&a).await == TaskState::Merged }).await;
    let stopped = format!("gate.{a}.{gate}.0.");
    assert!(w.fake.abandoned.lock().unwrap().iter().any(|(_, prefix)| *prefix == stopped));
    assert_eq!(w.only_attempt(gate).await.state, AttemptState::SentBack);
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Seen live: a check that builds the same panel eight times kept 68 of 82 busy processors, and a quarter of that was
/// for work that the auditor sent back a few minutes later. Now such a check begins once the auditor approved.
#[tokio::test]
async fn a_check_that_takes_minutes_waits_for_the_auditor() {
    let (w, a, gate, hold) = world_of_a_strict_audit().await;
    hold.permits.add_permits(9);
    let known = json!({"build": {"runs": [290_000, 300_000, 310_000]}, "lint": {"runs": [20_000]}});
    w.ctx.store.set_meta(&format!("pace.{}", w.ctx.settings.project), &known.to_string()).await.unwrap();
    let ran = |command: &str| w.fake.ran_commands().iter().filter(|c| c.contains(command)).count();
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A is back", || async { w.task_state(&a).await == TaskState::SentBack }).await;
    wait_until("its attempt is over", || async { w.only_attempt(gate).await.state == AttemptState::SentBack }).await;
    assert_eq!(ran("cargo build"), 0, "nobody waits for that any more");

    let branch = format!("task/{a}");
    w.bare.commit_file(&branch, &branch, "a.txt", "a, mended");
    let data = w.ctx.store.task(&a).await.unwrap().unwrap().data;
    assert!(w.ctx.store.claim_task(&a, "builder-01", data).await.unwrap());
    w.ctx.store.gate_enter(w.run_id, &a).await.unwrap();
    w.ctx.emit(RunEvent::Gate);
    wait_until("A is merged", || async { w.task_state(&a).await == TaskState::Merged }).await;
    assert_eq!((ran("cargo build"), ran("cargo clippy") > 0), (1, true));
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
