//! A project whose agents only read, and whose owner's check decides alone (`[project] reviewer = false`).

use super::tests::{AuditModels, AuditProvider, OverlapFake, TestRepo, test_run, test_settings};
use super::{Gate, GateExec, Step};
use crate::run::{Check, GateSettings, RunCtx};
use andaime_agent::{Breaker, BreakerConfig, ModelRoute, Routes, Scheduler};
use andaime_store::{NewTask, TaskData, TaskState};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::sync::Notify;

/// A piece that waits at the gate of a reading project, and the worker that merges it.
async fn waiting(dir: &std::path::Path, reviewer: bool) -> (RunCtx, OverlapFake) {
    let mut settings = test_settings();
    settings.done_test = None;
    settings.checks = vec![Check { name: "form".into(), command: "cargo test".into(), ..Check::default() }];
    settings.gate = GateSettings { fills_in: vec!["app.py".into()], reviewer, ..GateSettings::default() };
    let mut ctx = test_run(dir, settings).await;
    let repo = TestRepo { path: ctx.repos.path("demo").unwrap(), home: dir.join("home") };
    repo.commit_on("task/T-001", &repo.rev("main"), "work");
    let data = TaskData { branch: "task/T-001".into(), ..TaskData::default() };
    let task = NewTask {
        key: "a".into(),
        cluster: "build".into(),
        title: "answer a".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: data.clone(),
    };
    ctx.store.add_tasks(ctx.run_id, vec![task]).await.unwrap().unwrap();
    assert!(ctx.store.claim_task("T-001", "builder-01", data).await.unwrap());
    ctx.store.gate_enter(ctx.run_id, "T-001").await.unwrap();
    let audit_started = Arc::new(Notify::new());
    let main = ModelRoute {
        provider: Arc::new(AuditProvider { audit_started: Arc::clone(&audit_started) }),
        model: "qwen".into(),
        scheduler: Scheduler::new("bulk", 4, Duration::from_secs(60)),
        breaker: Arc::new(Breaker::new("bulk", BreakerConfig::default())),
        accepts_images: true,
        context_window: 100_000,
        max_tokens: 1000,
    };
    ctx.models = Arc::new(AuditModels { routes: Routes { main, fallback: None, rescue: None, pool: Vec::new() } });
    let no = || AtomicBool::new(false);
    let fake = OverlapFake {
        repo,
        audit_started,
        project_ran: no(),
        project_saw_audit: no(),
        check_ran: no(),
        check_saw_audit: no(),
    };
    (ctx, fake)
}

#[tokio::test]
async fn where_the_owners_check_decides_alone_no_reviewer_is_asked() {
    for reviewer in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, fake) = waiting(dir.path(), reviewer).await;
        let (store, asked) = (ctx.store.clone(), Arc::clone(&fake.audit_started));
        let mut gate = Gate::new(ctx, Arc::new(fake) as Arc<dyn GateExec>);
        let step = tokio::time::timeout(Duration::from_secs(60), gate.step()).await.expect("the gate did not finish");
        assert_eq!(step.unwrap(), Step::Done);
        assert_eq!(store.task("T-001").await.unwrap().unwrap().state, TaskState::Merged);
        let heard = tokio::time::timeout(Duration::from_millis(50), asked.notified()).await.is_ok();
        assert_eq!(heard, reviewer, "the reviewer was asked");
    }
}
