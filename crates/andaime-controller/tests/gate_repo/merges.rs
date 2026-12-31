//! One task's merge that has nothing to do, or that is not what it says.

use crate::world::world;
use andaime_controller::git::MAIN;
use andaime_controller::run::RunEvent;
use andaime_controller::run::gate::{HOLD_AFTER, Step};
use andaime_controller::run::repo;
use andaime_store::{AttemptCarry, AttemptState, GateState, TaskState};
use std::sync::atomic::Ordering;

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
    assert_eq!(
        (row.failures, row.moves, row.external_moves),
        (1, 0, 0),
        "it counts toward the non-task fault bound, with no move budget burned"
    );
    assert_eq!(row.base_sha.as_deref(), None, "no candidate was recorded");
}

/// A worker fault that keeps happening is bounded: the entry waits, is never charged to the
/// task, and after `HOLD_AFTER` in a row is held with the reason for the overseer.
#[tokio::test]
async fn a_worker_fault_that_keeps_happening_is_bounded_and_held_without_charging_the_task() {
    let w = world().await;
    let main = w.main();
    let orphan = w.bare.commit_on("orphan-base", &main, "an orphan base");
    *w.fake.base_override.lock().unwrap() = Some(orphan);
    let mut events = w.ctx.events.subscribe();
    let mut gate = w.gate();
    for _ in 1..HOLD_AFTER {
        let step = gate.step().await.unwrap();
        assert!(matches!(&step, Step::Wait(why) if why.contains("not on main's history")), "{step:?}");
        let task = w.task().await;
        assert_eq!((task.state, task.data.send_backs), (TaskState::Gate, 0), "not held or charged");
    }
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the last try");
    assert_eq!(w.main(), main, "main never moved");
    let task = w.task().await;
    assert_eq!((task.state, task.data.send_backs), (TaskState::Paused, 0), "held, never sent back");
    let entry = w.entry().await;
    assert_eq!(entry.state, GateState::SentBack, "the held entry is closed");
    assert!(entry.reason.contains("could not check T-001 5 times in a row"), "{}", entry.reason);
    assert!(entry.reason.contains("not on main's history"), "{}", entry.reason);
    let attempts = w.ctx.store.gate_attempts(w.gate_id).await.unwrap();
    assert_eq!(attempts.len(), usize::try_from(HOLD_AFTER).unwrap(), "one attempt per try");
    let last = attempts.iter().max_by_key(|a| a.attempt_no).unwrap();
    assert_eq!((last.cause.as_str(), last.failures), ("worker_fault", HOLD_AFTER));
    let events_seen = w.ctx.store.recent_events(50).await.unwrap();
    assert!(events_seen.iter().any(|e| e.title.contains("held by the gate")), "{events_seen:?}");
    let escalations: Vec<String> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|e| match e {
            RunEvent::Escalation { agent, reason } if agent == "gate" => Some(reason),
            _ => None,
        })
        .collect();
    assert_eq!(escalations.len(), 1, "{escalations:?}");
    assert!(escalations[0].contains("not on main's history"), "{escalations:?}");
}

#[tokio::test]
async fn the_time_a_merge_took_is_still_there_when_the_task_has_landed() {
    let w = world().await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let attempts = w.ctx.store.gate_attempts(w.gate_id).await.unwrap();
    let [row] = attempts.as_slice() else { panic!("one attempt: {attempts:?}") };
    assert_eq!(row.state, AttemptState::Merged);
    assert!(row.timings.merge_ms > 0, "git made a real merge: {:?}", row.timings);
}
