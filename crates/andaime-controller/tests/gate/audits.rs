//! What the audit decides, and what it is asked for.

use crate::models::{approve_after_reading, call};
use crate::world::world;
use andaime_agent::{Priority, Ticket};
use andaime_controller::run::gate::{ExecCall, Step};
use andaime_store::TaskState;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[tokio::test]
async fn the_audit_can_send_the_task_back() {
    let audit = vec![call("c1", "verdict", &json!({"decision": "send_back", "reasons": ["The test is skipped."]}))];
    let w = world(Some(audit), 3).await;
    let before = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.main(), before);
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("The audit sent it back") && reason.contains("The test is skipped."), "{reason}");
    let audit = w.entry().await.checks.into_iter().last().unwrap();
    assert_eq!((audit.name.as_str(), audit.state.as_str()), ("audit", "fail"));
}

/// One at a time, they would cost the agent and the gate a round each.
#[tokio::test]
async fn what_the_audit_found_goes_back_with_the_check_that_failed() {
    let audit = vec![call("c1", "verdict", &json!({"decision": "send_back", "reasons": ["The test is skipped."]}))];
    let w = world(Some(audit), 3).await;
    w.fake.failing.lock().unwrap().push("cargo clippy".into());
    *w.fake.after_audit.lock().unwrap() = Some(Arc::clone(&w.models));
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("`lint` failed") && reason.contains("The test is skipped."), "{reason}");
    assert_eq!(w.task("T-001").await.data.send_backs, 1);
}

#[tokio::test]
async fn a_change_to_a_page_merges_only_after_the_audit_has_seen_it() {
    let approve = json!({"decision": "approve"});
    let audit = vec![
        call("c1", "verdict", &approve),
        call("c2", "look", &json!({"root": "dist", "pages": ["/"]})),
        call("c3", "verdict", &approve),
    ];
    let w = world(Some(audit), 3).await;
    w.fake.pages.store(true, Ordering::SeqCst);
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert_eq!(w.models.used.lock().unwrap().len(), 3, "the first approval, given blind, did not count");
    let looks: Vec<ExecCall> = w.fake.ran.lock().unwrap().iter().filter(|c| c.tool == "look").cloned().collect();
    assert_eq!(looks.len(), 1);
    assert!(looks[0].cwd.as_deref().is_some_and(|d| d.starts_with("gate-attempts/demo/")), "{looks:?}");
}

/// Past the cap, masters run on the bulk provider "behind the workers" (`Models::routes`,
/// `plan::control_priority`). The audit lens is a master too: on the shared pool its turns must
/// not go ahead of the workers' (review M2-A).
#[tokio::test]
async fn past_the_cap_the_audit_lens_queues_behind_the_workers() {
    let w = world(Some(approve_after_reading()), 3).await;
    w.models.capped.store(true, Ordering::SeqCst);
    let pool = Arc::clone(&w.models.routes.as_ref().unwrap().main.scheduler);
    // The workers hold every stream, and one more worker waits.
    let worker = |n: u32| Ticket {
        agent: format!("builder-0{n}"),
        what: "T-009".into(),
        priority: Priority::Normal,
        unblocks: 0,
    };
    let mut held = Vec::new();
    for n in 0..4 {
        held.push(pool.acquire(worker(n)).await);
    }
    let waiting_worker = {
        let pool = Arc::clone(&pool);
        tokio::spawn(async move { pool.acquire(worker(5)).await })
    };
    let mut gate = w.gate();
    let step = tokio::spawn(async move { gate.step().await });
    // The audit asks for its routes, then queues for a stream without waiting on anything else.
    let queue = tokio::time::timeout(Duration::from_secs(60), async {
        w.models.routed.notified().await;
        loop {
            let snap = pool.snapshot();
            if snap.waiting.iter().any(|q| q.agent == "master-audit") {
                return snap.waiting;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the audit never queued");
    step.abort();
    waiting_worker.abort();
    drop(held);
    let order: Vec<(String, Priority)> = queue.iter().map(|q| (q.agent.clone(), q.priority)).collect();
    assert_eq!(
        order.iter().map(|(a, _)| a.as_str()).collect::<Vec<_>>(),
        ["builder-05", "master-audit"],
        "with DeepSeek capped the audit lens waits behind the worker; the queue is {order:?}"
    );
    assert_eq!(order[1].1, Priority::Improve);
}
