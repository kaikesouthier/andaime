//! What sends a task back to its writer, and how often it may.

use crate::bare::git;
use crate::world::{World, world};
use andaime_controller::run::RunEvent;
use andaime_controller::run::gate::Step;
use andaime_store::TaskState;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn a_failing_check_sends_the_task_back_with_the_end_of_its_log() {
    let w = world(None, 3).await;
    w.fake.failing.lock().unwrap().push("cargo clippy".into());
    let before = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.main(), before, "main did not move");
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs), (TaskState::SentBack, 1));
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("`lint` failed") && reason.contains("mismatched types"), "{reason}");
    assert!(reason.len() < 4096 + 200, "the log is cut to its end");
    let check_steps: Vec<String> = w.fake.steps().into_iter().filter(|s| s.starts_with("check")).collect();
    assert_eq!(
        check_steps,
        ["check2", "check0", "check1"],
        "the done-test runs first and nothing configured runs after the failure"
    );
    let checks: Vec<String> = w.entry().await.checks.into_iter().map(|c| c.state).collect();
    assert_eq!(checks, ["pass", "fail", "pass"]);
    assert!(w.has_branch("task/T-001"), "the owner goes on on its branch");
}

#[tokio::test]
async fn a_conflict_sends_the_task_back_with_the_files() {
    let w = world(None, 3).await;
    w.fake.conflict.store(true, Ordering::SeqCst);
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("conflicts in: app.py"), "{reason}");
    assert_eq!(w.fake.steps(), ["merge"]);
    assert_eq!(w.task("T-001").await.state, TaskState::SentBack);
}

#[tokio::test]
async fn a_change_to_the_owners_brief_is_never_merged() {
    let mut w = world(None, 3).await;
    let work = w.bare.home.with_file_name("work");
    let at = work.to_str().unwrap();
    w.bare.git(&["worktree", "add", "--quiet", at, "task/T-001"]);
    std::fs::write(work.join("BRIEF.md"), "Something easier.\n").unwrap();
    git(&work, &w.bare.home, &["add", "."]);
    git(&work, &w.bare.home, &["commit", "--quiet", "-m", "a simpler brief"]);
    w.bare.git(&["worktree", "remove", "--force", at]);
    let brief = |text: &str| json!({"text": text, "version": 1, "laid": true}).to_string();
    w.ctx.store.set_meta("brief.demo", &brief("Something hard.\n")).await.unwrap();
    let main = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("`BRIEF.md`: this belongs to the owner"), "{reason}");
    assert_eq!(w.fake.steps(), ["merge"], "no check could make it right");
    assert_eq!((w.task("T-001").await.state, w.main()), (TaskState::SentBack, main));

    // Without a brief too, where the owner says that it is theirs.
    w.ctx.store.set_meta("brief.demo", &brief("")).await.unwrap();
    let main = w.main();
    own(&mut w, &["check/", "BRIEF.md"]);
    reclaim(&mut w).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!((w.task("T-001").await.state, w.main()), (TaskState::SentBack, main));

    // Otherwise it is a file like any other.
    own(&mut w, &["check/"]);
    reclaim(&mut w).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
}

/// A task the gate sent back or held can be claimed again for another round in the gate.
async fn reclaim(w: &mut World) {
    let data = w.task("T-001").await.data;
    assert!(w.ctx.store.claim_task("T-001", "builder-01", data).await.unwrap());
    w.gate_id = w.ctx.store.gate_enter(w.ctx.run_id, "T-001").await.unwrap();
}

/// Makes these files the owner's.
fn own(w: &mut World, files: &[&str]) {
    let mut settings = (*w.ctx.settings).clone();
    settings.gate.owned = files.iter().map(|f| (*f).to_owned()).collect();
    w.ctx.settings = Arc::new(settings);
}

fn set_lease_settings(w: &mut World, policy: andaime_store::LeasePolicy, max_conflict_send_backs: u32) {
    let mut settings = (*w.ctx.settings).clone();
    settings.lease_policy = policy;
    settings.max_conflict_send_backs = max_conflict_send_backs;
    w.ctx.settings = Arc::new(settings);
}

#[tokio::test]
async fn optimistic_conflicts_are_counted_separately_and_the_event_detail_says_merge_conflict() {
    let mut w = world(None, 3).await;
    set_lease_settings(&mut w, andaime_store::LeasePolicy::Optimistic, 2);
    w.fake.conflict.store(true, Ordering::SeqCst);
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs, t.data.conflict_send_backs), (TaskState::SentBack, 1, 1));
    let event = w
        .ctx
        .store
        .recent_events(20)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "gate" && e.subject == "T-001" && e.title.contains("sent back"))
        .expect("a persisted gate event");
    assert!(event.detail.starts_with("merge conflict: "), "{}", event.detail);

    // A second conflict reaches max_conflict_send_backs = 2 and holds, still with the prefix.
    reclaim(&mut w).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs, t.data.conflict_send_backs), (TaskState::Paused, 2, 2));
    let event = w
        .ctx
        .store
        .recent_events(20)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "gate" && e.subject == "T-001" && e.title.contains("held"))
        .expect("a persisted hold event");
    assert!(event.detail.starts_with("merge conflict: "), "{}", event.detail);
}

#[tokio::test]
async fn optimistic_mixed_conflict_and_check_send_backs_hold_at_separate_limits() {
    let mut w = world(None, 3).await;
    set_lease_settings(&mut w, andaime_store::LeasePolicy::Optimistic, 0);
    w.fake.conflict.store(true, Ordering::SeqCst);
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs, t.data.conflict_send_backs), (TaskState::SentBack, 1, 1));
    // Then check failures: under optimistic accounting one conflict + two failures is still
    // below both limits (3 conflicts / 3 other send-backs).
    w.fake.conflict.store(false, Ordering::SeqCst);
    w.fake.failing.lock().unwrap().push("cargo clippy".into());
    for (send, conflict) in [(2u32, 1u32), (3, 1)] {
        reclaim(&mut w).await;
        assert_eq!(w.gate().step().await.unwrap(), Step::Done);
        let t = w.task("T-001").await;
        assert_eq!(
            (t.state, t.data.send_backs, t.data.conflict_send_backs),
            (TaskState::SentBack, send, conflict),
            "mixed history stays sent back until its own limit"
        );
    }
    reclaim(&mut w).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!(
        (t.state, t.data.send_backs, t.data.conflict_send_backs),
        (TaskState::Paused, 4, 1),
        "three non-conflict send-backs hold at max_send_backs"
    );
}

#[tokio::test]
async fn legacy_mixed_conflict_and_check_send_backs_still_hold_at_max_send_backs() {
    let mut w = world(None, 3).await;
    w.fake.conflict.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        assert_eq!(w.gate().step().await.unwrap(), Step::Done);
        let t = w.task("T-001").await;
        assert_eq!(t.state, TaskState::SentBack);
        reclaim(&mut w).await;
    }
    w.fake.conflict.store(false, Ordering::SeqCst);
    w.fake.failing.lock().unwrap().push("cargo clippy".into());
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!(
        (t.state, t.data.send_backs, t.data.conflict_send_backs),
        (TaskState::Paused, 3, 2),
        "defaults preserve the legacy count: 2 conflicts + 1 check holds at 3"
    );
}

#[tokio::test]
async fn send_backs_past_the_limit_go_to_the_overseer() {
    let mut w = world(None, 1).await;
    w.fake.conflict.store(true, Ordering::SeqCst);
    w.gate().step().await.unwrap();
    let escalated =
        w.seen().into_iter().any(|e| matches!(e, RunEvent::Escalation { agent, .. } if agent == "builder-01"));
    assert!(escalated);
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs), (TaskState::Paused, 1), "held for the overseer, not handed back");
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("conflicts in: app.py"), "whoever takes it on hears why: {reason}");
}
