//! The audit begins while what it does not need still runs.

use super::tests::{AuditModels, AuditProvider, OverlapFake, TestRepo, test_git, test_settings};
use super::*;
use crate::git::Repos;
use crate::hub::Hub;
use crate::run::{Check, Models};
use andaime_agent::{Breaker, BreakerConfig, ModelRoute, Routes, Scheduler};
use andaime_provider::Provider;
use andaime_store::{NewTask, Store, TaskData, TaskState};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;

/// The read-only audit lens starts while the project's done-test is still running on the
/// same merged commit instead of waiting for it to finish.
#[tokio::test]
async fn the_audit_overlaps_the_projects_done_test() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let src = dir.path().join("src");
    for d in [&home, &src] {
        std::fs::create_dir_all(d).unwrap();
    }
    test_git(&src, &home, &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('a')\n").unwrap();
    test_git(&src, &home, &["add", "."]);
    test_git(&src, &home, &["commit", "--quiet", "-m", "first"]);
    let repos = Arc::new(Repos::new(dir.path()).unwrap());
    let path = repos.init("demo").await.unwrap();
    let main = repos.import("demo", &src).await.unwrap();
    let repo = TestRepo { path, home };
    repo.commit_on("task/T-001", &main, "work");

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
    store.gate_enter(run_id, "T-001").await.unwrap();

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = test_settings();
    let (events, _) = broadcast::channel(256);
    let started = Arc::new(Notify::new());
    let provider: Arc<dyn Provider> = Arc::new(AuditProvider { audit_started: Arc::clone(&started) });
    let routes = Routes {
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
    };
    let models: Arc<dyn Models> = Arc::new(AuditModels { routes });
    let ctx = RunCtx {
        store: store.clone(),
        hub,
        repos,
        models,
        settings: Arc::new(settings),
        run_id,
        names: crate::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Arc::new(OverlapFake {
        repo,
        audit_started: started,
        project_ran: AtomicBool::new(false),
        project_saw_audit: AtomicBool::new(false),
        check_ran: AtomicBool::new(false),
        check_saw_audit: AtomicBool::new(false),
    });
    let mut gate = Gate::new(ctx, Arc::clone(&fake) as Arc<dyn GateExec>);
    let step = tokio::time::timeout(Duration::from_secs(60), gate.step()).await.expect("the gate did not finish");
    assert_eq!(step.unwrap(), Step::Done);
    assert!(fake.project_ran.load(Ordering::SeqCst), "the project done-test ran");
    assert!(fake.project_saw_audit.load(Ordering::SeqCst), "the audit overlapped the project done-test");
    let task = store.task("T-001").await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged);
}

/// The read-only audit lens starts after the cheap task done-test passes and overlaps the
/// remaining configured checks (and the project's done-test) on the same merged commit.
#[tokio::test]
async fn the_audit_overlaps_configured_checks() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let src = dir.path().join("src");
    for d in [&home, &src] {
        std::fs::create_dir_all(d).unwrap();
    }
    test_git(&src, &home, &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('a')\n").unwrap();
    test_git(&src, &home, &["add", "."]);
    test_git(&src, &home, &["commit", "--quiet", "-m", "first"]);
    let repos = Arc::new(Repos::new(dir.path()).unwrap());
    let path = repos.init("demo").await.unwrap();
    let main = repos.import("demo", &src).await.unwrap();
    let repo = TestRepo { path, home };
    repo.commit_on("task/T-001", &main, "work");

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
    store.gate_enter(run_id, "T-001").await.unwrap();

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let mut settings = test_settings();
    settings.done_test = None;
    settings.checks =
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 600, ..Check::default() }];
    let (events, _) = broadcast::channel(256);
    let started = Arc::new(Notify::new());
    let provider: Arc<dyn Provider> = Arc::new(AuditProvider { audit_started: Arc::clone(&started) });
    let routes = Routes {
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
    };
    let models: Arc<dyn Models> = Arc::new(AuditModels { routes });
    let ctx = RunCtx {
        store: store.clone(),
        hub,
        repos,
        models,
        settings: Arc::new(settings),
        run_id,
        names: crate::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Arc::new(OverlapFake {
        repo,
        audit_started: started,
        project_ran: AtomicBool::new(false),
        project_saw_audit: AtomicBool::new(false),
        check_ran: AtomicBool::new(false),
        check_saw_audit: AtomicBool::new(false),
    });
    let mut gate = Gate::new(ctx, Arc::clone(&fake) as Arc<dyn GateExec>);
    let step = tokio::time::timeout(Duration::from_secs(60), gate.step()).await.expect("the gate did not finish");
    assert_eq!(step.unwrap(), Step::Done);
    assert!(fake.check_ran.load(Ordering::SeqCst), "the configured check ran");
    assert!(
        fake.check_saw_audit.load(Ordering::SeqCst),
        "the configured check overlapped the audit on the merged tree"
    );
    let task = store.task("T-001").await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged);
}
