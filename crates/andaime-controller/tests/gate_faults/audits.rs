//! Audits that end without a verdict, and what they may read.

use crate::models::{Answer, call, models};
use crate::world::world;
use andaime_controller::run::gate::{AUDIT_TRIES, Gate, GateExec, HOLD_AFTER, Step};
use andaime_controller::run::{Models, RunCtx};
use andaime_store::{GateState, TaskState};
use serde_json::json;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// An audit that ends without a verdict (out of turns, or parked by the ladder) never lets the
/// change merge on its checks alone: the builder writes the diff the audit reads, so it could
/// steer the audit there. The audit is done again; after `AUDIT_TRIES` the entry is held.
#[tokio::test]
async fn an_audit_without_a_verdict_is_done_again_then_the_entry_is_held() {
    let reads: Vec<Answer> = (0..6).map(|i| call(&format!("c{i}"), "read", &json!({"path": "app.py"}))).collect();
    let mut w = world(Some(reads), 3, 3).await;
    let before = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.main(), before, "the audit gave no verdict: main did not move");
    assert_eq!(w.asked.lock().unwrap().len(), 6, "{AUDIT_TRIES} audits of 3 turns each");
    let audits: HashSet<String> = w
        .fake
        .ran
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.tool == "read")
        .map(|c| c.id.split(".audit").nth(1).unwrap().split('.').next().unwrap().to_owned())
        .collect();
    assert_eq!(audits, HashSet::from(["1".to_owned(), "2".to_owned()]), "each audit has its own exec ids");
    let t = w.task("T-001").await;
    assert_eq!(t.state, TaskState::Paused);
    let audit = w.entry().await.checks.into_iter().last().unwrap();
    assert_eq!((audit.name.as_str(), audit.state.as_str()), ("audit", "fail"));
    let escalations = w.escalations();
    assert!(escalations.iter().any(|(_, why)| why.contains("without a verdict 2 times")), "{escalations:?}");
}

/// A worker that leaves (an update, a drain) answers nothing more: the audit ends there and then,
/// instead of asking it again and again until its turns run out, and is done anew on the next try.
#[tokio::test]
async fn an_audit_whose_worker_leaves_ends_at_once_and_is_done_again() {
    let read = |id| call(id, "read", &json!({"path": "app.py"}));
    let approve = call("c3", "verdict", &json!({"decision": "approve"}));
    let mut w = world(Some(vec![read("c1"), read("c2"), approve]), 3, 50).await;
    let before = w.main();
    w.fake.gone_on_read.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        if w.main() == before {
            w.gate().step().await.unwrap();
        }
    }
    assert_ne!(w.main(), before, "approved and merged");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert_eq!(w.asked.lock().unwrap().len(), 3, "the first audit asked its model nothing more");
    let checks = w.entry().await.checks;
    let audits: Vec<&str> = checks.iter().filter(|c| c.name == "audit").map(|c| c.state.as_str()).collect();
    assert_eq!(audits, ["pass"], "an audit that lost its worker is no verdict");
    assert!(w.escalations().is_empty());
}

/// The audit model is over its budget for the day: the gate starts no attempt, which would hold a
/// worker and a slot until the next day, and nothing merges unaudited.
#[tokio::test]
async fn an_audit_model_over_its_budget_makes_the_gate_wait() {
    let w = world(Some(vec![call("c1", "verdict", &json!({"decision": "approve"}))]), 3, 50).await;
    w.models.left.store(0, Ordering::SeqCst);
    let before = w.main();
    let mut gate = w.gate();
    for _ in 0..2 {
        let step = gate.step().await.unwrap();
        assert!(matches!(&step, Step::Wait(why) if why.contains("budget")), "{step:?}");
    }
    assert_eq!(w.main(), before);
    assert_eq!(w.task("T-001").await.state, TaskState::Gate);
    assert!(w.ctx.store.gate_attempts(w.gate_id).await.unwrap().is_empty(), "no attempt waits with it");
    assert!(w.fake.ran.lock().unwrap().is_empty(), "no worker was used");
    let events = w.ctx.store.recent_events(50).await.unwrap();
    let told = events.iter().filter(|e| e.title.contains("waits for an audit model")).count();
    assert_eq!(told, 1, "said once: {events:?}");
    w.models.left.store(u32::MAX, Ordering::SeqCst);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
}

/// The budget runs out while an attempt is checked: the attempt ends and gives its worker back,
/// counting toward the non-task bound (never a send-back), and the next one merges once there is
/// a model again.
#[tokio::test]
async fn an_audit_model_that_goes_away_during_an_attempt_ends_it() {
    let w = world(Some(vec![call("c1", "verdict", &json!({"decision": "approve"}))]), 3, 50).await;
    // The look before the attempt finds the model; the audit does not.
    w.models.left.store(1, Ordering::SeqCst);
    let before = w.main();
    let mut gate = w.gate();
    let step = gate.step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("budget")), "{step:?}");
    assert_eq!(w.main(), before, "nothing merges unaudited");
    assert!(w.ctx.store.active_gate_attempt_for(w.gate_id).await.unwrap().is_none(), "the worker is free");
    let attempts = w.ctx.store.gate_attempts(w.gate_id).await.unwrap();
    let ended = attempts.last().unwrap();
    assert_eq!((ended.cause.as_str(), ended.failures), ("audit_unavailable", 1));
    w.models.left.store(u32::MAX, Ordering::SeqCst);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let task = w.task("T-001").await;
    assert_eq!((task.state, task.data.send_backs), (TaskState::Merged, 0));
}

/// An audit model that keeps going away between the look before the attempt and the audit itself
/// is a bounded non-task fault: the entry waits, nothing is charged, and at `HOLD_AFTER` in a row
/// it is held for the overseer.
#[tokio::test]
async fn an_audit_model_that_keeps_going_away_is_bounded_and_held_without_charging_the_task() {
    let script = vec![call("c1", "verdict", &json!({"decision": "approve"}))];
    let mut w = world(Some(script), 3, 50).await;
    w.models.fail_every_second.store(true, Ordering::SeqCst);
    let before = w.main();
    let mut gate = w.gate();
    for _ in 1..HOLD_AFTER {
        let step = gate.step().await.unwrap();
        assert!(matches!(&step, Step::Wait(why) if why.contains("budget")), "{step:?}");
        let t = w.task("T-001").await;
        assert_eq!((t.state, t.data.send_backs), (TaskState::Gate, 0), "not held or charged before the bound");
    }
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the last try");
    assert_eq!(w.main(), before, "nothing merges unaudited");
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs), (TaskState::Paused, 0), "held, never sent back");
    let entry = w.entry().await;
    assert_eq!(entry.state, GateState::SentBack, "the held entry is closed");
    assert!(entry.reason.contains("could not check T-001 5 times in a row"), "{}", entry.reason);
    let attempts = w.ctx.store.gate_attempts(entry.id).await.unwrap();
    assert_eq!(attempts.len(), usize::try_from(HOLD_AFTER).unwrap(), "one attempt per try");
    let last = attempts.iter().max_by_key(|a| a.attempt_no).unwrap();
    assert_eq!((last.cause.as_str(), last.failures), ("audit_unavailable", HOLD_AFTER));
    let escalations = w.escalations();
    assert_eq!(escalations.len(), 1, "{escalations:?}");
    assert!(escalations[0].1.contains("could not check T-001 5 times in a row"), "{escalations:?}");
    let events = w.ctx.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("held by the gate")), "{events:?}");
}

/// The audit keeps no journal and is done from its start after a restart, with exec ids of its
/// own: the worker's journal must not answer the new audit's `read` of `app.py` with what the
/// old audit's first call read (`secret.txt`).
#[tokio::test]
async fn an_audit_done_again_after_a_restart_gets_its_own_answers() {
    let first = vec![call("c1", "read", &json!({"path": "secret.txt"}))];
    let w = world(Some(first), 3, 50).await;
    w.fake.files.lock().unwrap().insert("secret.txt".into(), "THE OLD AUDIT'S FILE".into());
    *w.fake.stop_on_read.lock().unwrap() = Some(w.ctx.shutdown.clone());
    assert_eq!(w.gate().step().await.unwrap(), Step::Stopped, "the controller stopped during the audit");

    // The restart: same store, workers and repository; a new audit session.
    let asked = Arc::new(Mutex::new(Vec::new()));
    let second =
        vec![call("d1", "read", &json!({"path": "app.py"})), call("d2", "verdict", &json!({"decision": "approve"}))];
    let ctx = RunCtx {
        shutdown: CancellationToken::new(),
        models: models(Some(second), Arc::clone(&asked)) as Arc<dyn Models>,
        ..w.ctx.clone()
    };
    let mut gate = Gate::new(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let asked = asked.lock().unwrap().clone();
    let answer_to_read = asked.get(1).cloned().unwrap_or_default();
    assert_eq!(answer_to_read, "print('b')", "the new audit read app.py and was answered with {answer_to_read:?}");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
}

/// The audit's read tools are kept in the gate checkout: a path outside it is refused before
/// it reaches the worker.
#[tokio::test]
async fn the_audit_reads_only_inside_the_gate_checkout() {
    let audit = vec![
        call("c1", "read", &json!({"path": "/home/worker/.andaime/worker.key"})),
        call("c2", "read", &json!({"path": "../../agents/builder-02/secret.txt"})),
        call("c3", "verdict", &json!({"decision": "approve"})),
    ];
    let w = world(Some(audit), 3, 50).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert!(!w.fake.ran.lock().unwrap().iter().any(|c| c.tool == "read"), "no read reached the worker");
    let asked = w.asked.lock().unwrap().clone();
    assert!(asked[1].contains("outside your workspace") && asked[2].contains("outside your workspace"), "{asked:?}");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
}
