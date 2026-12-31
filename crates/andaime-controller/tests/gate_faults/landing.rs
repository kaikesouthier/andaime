//! Only the merge that was checked reaches main, whatever workers answer and wherever main goes.

use crate::world::world;
use andaime_controller::run::gate::{HOLD_AFTER, Step};
use andaime_store::{AttemptState, FailureClass, GateState, TaskState};
use std::sync::atomic::Ordering;

/// Control: with workers that behave, the harness merges T-001 and the second entry, so what
/// the other tests see comes from the misbehaviour each one sets up, not from the harness.
#[tokio::test]
async fn well_behaved_workers_merge_both_entries() {
    let w = world(None, 3, 50).await;
    w.second_entry().await;
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(gate.step().await.unwrap(), Step::Idle);
    assert_eq!((w.task("T-001").await.state, w.task("T-003").await.state), (TaskState::Merged, TaskState::Merged));
    assert!(w.bare.contains(&w.task_commit, &w.main()));
}

/// A failure that is not the task's (here a merge that fails without conflicts: unrelated
/// histories, a path the gate worker's OS cannot check out, a stale lock) is tried again in a
/// new round. After `HOLD_AFTER` in a row the gate holds the entry with the reason and
/// escalates once, so it stops taking the slot of the work behind it. The task's send-back
/// budget is never charged.
#[tokio::test]
async fn an_entry_that_keeps_breaking_is_held_without_charging_the_task() {
    let mut w = world(None, 3, 50).await;
    w.second_entry().await;
    w.fake.merge_fails.lock().unwrap().push("task/T-001".into());
    let mut gate = w.gate();
    for _ in 1..HOLD_AFTER {
        // The loop pauses 30 s between these; the outcome per step is the same.
        assert!(matches!(gate.step().await.unwrap(), Step::Wait(_)));
    }
    assert_eq!(w.task("T-001").await.state, TaskState::Gate, "not paused before the last try");
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the last try");
    assert_eq!(w.merges(), HOLD_AFTER);
    let t1 = w.task("T-001").await;
    assert_eq!((t1.state, t1.data.send_backs), (TaskState::Paused, 0), "held, not sent back");
    let entry = w.entry().await;
    assert_eq!(entry.state, GateState::SentBack, "the held entry is closed");
    assert!(entry.reason.contains("unrelated"), "the reason names the fault: {}", entry.reason);
    let attempts = w.ctx.store.gate_attempts(entry.id).await.unwrap();
    let last = attempts.iter().max_by_key(|a| a.attempt_no).expect("an attempt");
    assert_eq!((last.cause.as_str(), last.failures), ("infra", HOLD_AFTER));
    assert!(last.reason.contains("unrelated"), "{}", last.reason);
    let failure = t1.data.last_failure.clone().expect("the hold records its real cause");
    assert_eq!(
        (failure.class, failure.cause.as_str(), failure.attempt_id),
        (FailureClass::WorkerInfra, "infra", Some(last.id))
    );
    assert_eq!(t1.data.held_for, vec![failure]);
    assert!(t1.data.recovery_escalated, "automatic recovery leaves the held task alone");
    assert!(t1.data.paused_at.is_some());
    let escalations = w.escalations();
    assert_eq!(escalations.len(), 1, "{escalations:?}");
    assert!(escalations[0].1.contains("unrelated"), "{escalations:?}");
    let events = w.ctx.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("held by the gate")), "{events:?}");
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-003").await.state, TaskState::Merged, "the entry behind the held one lands");
    assert_eq!(w.bare.git(&["branch", "--list", "gate/*"]), "", "no gate branch is left behind");
}

/// The reason of such a failure names what the worker was asked for once.
#[tokio::test]
async fn a_merge_that_breaks_names_the_step_once() {
    let w = world(None, 3, 50).await;
    w.fake.merge_fails.lock().unwrap().push("task/T-001".into());
    let step = w.gate().step().await.unwrap();
    let Step::Wait(why) = step else { panic!("a merge that breaks is tried again: {step:?}") };
    assert!(why.contains("unrelated histories"), "{why}");
    assert_eq!(why.matches("repo merge:").count(), 1, "{why}");
}

/// The controller moves main only to the merge its own repository bears out: the head of the
/// pushed gate branch, whose parents are main and the task's head. A merge answer that names
/// another commit (here work that never went through the gate) is the worker's failure.
#[tokio::test]
async fn main_moves_only_to_the_pushed_merge_of_main_and_the_task() {
    let w = world(None, 3, 50).await;
    let main = w.main();
    w.bare.commit_file("task/unreviewed", &main, "evil.txt", "never checked\n");
    *w.fake.answer_commit_of.lock().unwrap() = Some("refs/heads/task/unreviewed".into());
    let step = w.gate().step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("is at")), "{step:?}");
    assert_eq!(w.main(), main, "main did not move");
    assert_eq!((w.task("T-001").await.state, w.task("T-002").await.state), (TaskState::Gate, TaskState::Waiting));
    assert!(w.fake.ran.lock().unwrap().iter().all(|c| c.tool == "repo"), "no check ran on a merge it cannot trust");
}

/// A merge answer whose `base` is not the merge's first parent (here the task's head) is
/// refused at once: no checks, no compare-and-swap that can only fail, no spinning.
#[tokio::test]
async fn a_merge_answer_with_the_wrong_base_is_refused() {
    let w = world(None, 3, 50).await;
    w.fake.base_is_task_head.store(true, Ordering::SeqCst);
    let before = w.main();
    let step = w.gate().step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("parents")), "{step:?}");
    assert_eq!((w.merges(), w.main()), (1, before));
}

/// When main moves under the gate, the gate merges again at once the first time, then pauses
/// between rounds (each `Wait` is a pause in the loop), and after `HOLD_AFTER` such rounds it
/// holds the entry and tells the overseer: something besides the gate writes main.
#[tokio::test]
async fn main_moving_under_the_gate_backs_off_then_holds_the_entry() {
    let mut w = world(None, 3, 50).await;
    w.fake.main_keeps_moving.store(true, Ordering::SeqCst);
    let mut gate = w.gate();
    let step = gate.step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("main moved 2 times")), "{step:?}");
    assert_eq!(w.merges(), 2, "merged again at once, then waited");
    let step = gate.step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("main moved 3 times")), "{step:?}");
    assert_eq!(w.merges(), 3, "one round per step from now on");
    let step = gate.step().await.unwrap();
    assert!(matches!(&step, Step::Wait(why) if why.contains("main moved 4 times")), "{step:?}");
    assert_eq!(w.merges(), 4);
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the fifth move");
    assert_eq!(w.merges(), 5);
    let t = w.task("T-001").await;
    assert_eq!(t.state, TaskState::Paused);
    assert!(!w.bare.contains(&w.task_commit, &w.main()), "T-001's work is not on main");
    let attempts = w.ctx.store.gate_attempts(w.gate_id).await.unwrap();
    let last = attempts.iter().max_by_key(|a| a.attempt_no).expect("an attempt");
    assert_eq!(last.cause.as_str(), "main_moved_external");
    let failure = t.data.last_failure.clone().expect("the hold records its real cause");
    assert_eq!(
        (failure.class, failure.cause.as_str(), failure.attempt_id),
        (FailureClass::StaleBase, "main_moved_external", Some(last.id))
    );
    assert_eq!(t.data.held_for, vec![failure]);
    assert!(t.data.recovery_escalated, "automatic recovery leaves the held task alone");
    let escalations = w.escalations();
    assert!(
        escalations.iter().any(|(_, why)| why.contains("Main moved under the merge gate 5 times")),
        "{escalations:?}"
    );
}

/// The controller's repositories fsync refs and objects (the store is `synchronous = FULL`), so
/// after a power loss `main` is never behind a task the store says is merged. Existing
/// repositories get the setting when the controller starts (`init` runs again).
#[tokio::test]
async fn the_repositories_fsync_refs_and_objects() {
    let w = world(None, 3, 50).await;
    let fsync = || {
        let out = std::process::Command::new("git")
            .current_dir(&w.bare.path)
            .env("HOME", &w.bare.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["config", "--get-all", "core.fsync"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    assert_eq!(fsync(), "all");
    w.bare.git(&["config", "--unset", "core.fsync"]);
    assert_eq!(fsync(), "", "an older repository");
    w.ctx.repos.init("demo").await.unwrap();
    assert_eq!(fsync(), "all");
    assert_eq!(w.bare.git(&["config", "core.fsyncMethod"]), "fsync");
    // Workers that all fetch at once do not take the controller's memory.
    assert_eq!(w.bare.git(&["config", "pack.threads"]), "1");
    assert_eq!(w.bare.git(&["config", "pack.windowMemory"]), "48m");
    assert_eq!(w.bare.git(&["config", "core.bigFileThreshold"]), "4m");
}

/// A gate branch is named with a random part when its round begins: a branch pushed ahead of
/// the gate under the name a round would have had does not block it, and is cleaned up with
/// the entry's own.
#[tokio::test]
async fn a_gate_branch_pushed_ahead_of_the_gate_does_not_block_it() {
    let w = world(None, 3, 50).await;
    let main = w.main();
    let squatted = format!("gate/T-001.{}.0", w.gate_id);
    w.bare.commit_file(&squatted, &main, "evil.txt", "in the way\n");
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert_eq!(w.bare.git(&["branch", "--list", "gate/*"]), "", "the entry's gate branches are gone");
}

/// After a restart, an entry whose stored merge commit the repository does not have (lost in
/// a crash before main moved) is merged again rather than taken as merged.
#[tokio::test]
async fn a_merge_commit_the_repository_lost_is_merged_again() {
    let w = world(None, 3, 50).await;
    let lost = "0123456789abcdef0123456789abcdef01234567";
    w.ctx.store.gate_update(w.gate_id, GateState::Checking, &[], "", Some(lost)).await.unwrap();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.merges(), 1, "merged again");
    assert_eq!(w.task("T-001").await.state, TaskState::Merged);
    assert!(w.bare.contains(&w.task_commit, &w.main()));
}

/// A worker that keeps going away (still listed, but every attempt finds it gone) is bounded:
/// each failure counts toward the entry's streak, the entry waits between tries instead of
/// spinning, and at `HOLD_AFTER` it is held without charging the task's send-backs.
#[tokio::test]
async fn a_worker_that_keeps_going_away_is_bounded_and_held_without_charging_the_task() {
    let mut w = world(None, 3, 50).await;
    let before = w.main();
    w.fake.gone_calls.store(HOLD_AFTER, Ordering::SeqCst);
    let mut gate = w.gate();
    for _ in 1..HOLD_AFTER {
        let step = gate.step().await.unwrap();
        assert!(matches!(&step, Step::Wait(why) if why.contains("cannot host the gate")), "{step:?}");
        let t = w.task("T-001").await;
        assert_eq!((t.state, t.data.send_backs), (TaskState::Gate, 0), "not held or charged before the bound");
    }
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the last try");
    assert_eq!(w.main(), before, "main never moved");
    assert_eq!(w.merges(), 0, "no merge ran on the gone worker");
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs), (TaskState::Paused, 0), "held, never sent back");
    let entry = w.entry().await;
    assert_eq!(entry.state, GateState::SentBack, "the held entry is closed");
    assert!(entry.reason.contains("could not check T-001 5 times in a row"), "{}", entry.reason);
    assert!(entry.reason.contains("cannot host the gate"), "{}", entry.reason);
    let attempts = w.ctx.store.gate_attempts(entry.id).await.unwrap();
    assert_eq!(attempts.len(), usize::try_from(HOLD_AFTER).unwrap(), "one attempt per try");
    let last = attempts.iter().max_by_key(|a| a.attempt_no).unwrap();
    assert_eq!((last.cause.as_str(), last.failures), ("worker_gone", HOLD_AFTER));
    let failure = t.data.last_failure.clone().expect("the hold records its real cause");
    assert_eq!(
        (failure.class, failure.cause.as_str(), failure.attempt_id),
        (FailureClass::WorkerInfra, "worker_gone", Some(last.id))
    );
    assert_eq!(t.data.held_for, vec![failure]);
    assert!(t.data.recovery_escalated, "automatic recovery leaves the held task alone");
    let escalations = w.escalations();
    assert_eq!(escalations.len(), 1, "{escalations:?}");
    assert!(escalations[0].1.contains("could not check T-001 5 times in a row"), "{escalations:?}");
    let events = w.ctx.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("held by the gate")), "{events:?}");
}

/// A worker that goes away twice and comes back: the failures carry in the streak, the healthy
/// attempt lands the task, nothing is charged and no hold happens.
#[tokio::test]
async fn a_worker_that_comes_back_resets_the_fault_streak_and_the_task_lands() {
    let mut w = world(None, 3, 50).await;
    w.fake.gone_calls.store(2, Ordering::SeqCst);
    let mut gate = w.gate();
    for _ in 0..2 {
        let step = gate.step().await.unwrap();
        assert!(matches!(&step, Step::Wait(why) if why.contains("cannot host the gate")), "{step:?}");
        assert_eq!(w.task("T-001").await.state, TaskState::Gate);
    }
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs), (TaskState::Merged, 0), "healthy recovery lands uncharged");
    let entry = w.entry().await;
    let attempts = w.ctx.store.gate_attempts(entry.id).await.unwrap();
    let merged = attempts.iter().max_by_key(|a| a.attempt_no).unwrap();
    assert_eq!(
        (merged.state, merged.failures),
        (AttemptState::Merged, 2),
        "the streak carried into the healthy attempt, which reset it by ending cleanly"
    );
    let events = w.ctx.store.recent_events(50).await.unwrap();
    assert!(events.iter().all(|e| !e.title.contains("held by the gate")), "{events:?}");
    assert!(w.escalations().is_empty(), "nothing to escalate");
}
