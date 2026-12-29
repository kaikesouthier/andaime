//! What works for a customer is tried before main moves.

use crate::batch_kit::{BATCH_TEST_LOCK, all_merged, all_ready};
use crate::worker::{TRIAL, worker_cfg};
use crate::world::{spawn_scheduler, wait_until, world_batch};
use andaime_controller::run::{Check, RunEvent};
use andaime_store::{AttemptState, BatchState, TaskState};
use std::time::Duration;

// ---- what works for a customer keeps working ---------------------------------------------------------

/// Seen live: one change made the sign-up form ask for more. All checks of the project passed, it landed, and
/// five outcomes were lost until somebody repaired them. Now the batch fails, its parts are tried, and only C
/// goes back, with what the customer could not do.
#[tokio::test]
async fn a_batch_that_breaks_what_worked_is_parted_and_only_the_one_at_fault_goes_back() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 3, vec![build], None, workers).await;
    w.works(&["A1", "A2"]).await;
    let (tasks, gates) = all_ready(&w, &["a.txt", "b.txt", "c.txt"]).await;
    *w.fake.breaks_outcomes.lock().unwrap() = Some("c.txt".into());
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A and B are merged, and C is sent back", || async {
        all_merged(&w, &tasks[..2]).await && w.task_state(&tasks[2]).await == TaskState::SentBack
    })
    .await;
    let main = w.main();
    assert_eq!(["a.txt", "b.txt", "c.txt"].map(|file| w.bare.has_file(&main, file)), [true, true, false]);
    let batches = w.batches_of().await;
    assert_eq!(batches[0], (BatchState::Failed, tasks.clone()), "{batches:?}");
    let failed: Vec<&Vec<String>> =
        batches.iter().filter(|(s, _)| *s == BatchState::Failed).map(|(_, of)| of).collect();
    assert!(failed.iter().all(|of| of.contains(&tasks[2])), "nobody else was ever blamed: {batches:?}");
    let first = &w.batches().await[0].reason;
    let all = tasks.join(", ");
    assert!(first.contains(&format!("worked on main and does not work with {all} merged into it")), "{first}");
    for (task, sent_back) in tasks.iter().zip([0, 0, 1]) {
        assert_eq!(w.send_backs(task).await, sent_back);
    }
    let sent_back = w.only_attempt(gates[2]).await;
    assert_eq!((sent_back.state, sent_back.cause.as_str()), (AttemptState::SentBack, "check"));
    let reason = w.ctx.store.gate_reason(&tasks[2]).await.unwrap().unwrap();
    for part in [
        ": They sign up",
        "1. [works] they open the form",
        "2. [does not work] they have an account",
        "| /api/signup answered 400",
        "Merge main into your branch",
        "has to change: ",
    ] {
        assert!(reason.contains(part), "{part}\n---\n{reason}");
    }
    assert!(!reason.contains("Your branch passed on main as it was"), "{reason}");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// The project's checks are over in no time, and the trial of what works for a customer takes a quarter of an
/// hour. While one goes on, the changes behind it have their first look and share the next.
#[tokio::test]
async fn what_works_for_a_customer_is_tried_once_for_a_group() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 4, vec![build], None, workers).await;
    w.works(&["A1"]).await;
    let trial = w.fake.set_batch_hold(TRIAL, 0);
    let (a, ..) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("A is tried", || async { w.fake.batch_hold_waiting() == 1 }).await;

    // C first: a B that passes before C is in the line has nobody to wait for.
    let look = w.fake.set_hold("test c", 0);
    let (c, ..) = w.add_task("c", &["c.txt"], "c.txt", "c\n", "test c").await;
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("C has its first look", || async { w.fake.hold_waiting() == 1 }).await;
    let (b, _, gb) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("B passed its first look, and C has not", || async {
        let of_b = w.ctx.store.gate_attempts(gb).await.unwrap();
        of_b.iter().any(|a| a.state == AttemptState::Ready) && w.fake.hold_waiting() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(w.batches_of().await, [(BatchState::Checking, vec![a.clone()])], "B waits for C");
    look.permits.add_permits(1);
    wait_until("the two are tried together", || async { w.fake.batch_hold_waiting() == 2 }).await;
    assert_eq!(w.batches_of().await[1], (BatchState::Checking, vec![b.clone(), c.clone()]));

    trial.permits.add_permits(1);
    wait_until("all of them land", || async { all_merged(&w, &[a.clone(), b.clone(), c.clone()]).await }).await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// Two changes pass beside each other, each with all that works, and one lands. What the other makes of the main
/// that has it now is tried in short: here the product does not work with both of them.
#[tokio::test]
async fn what_breaks_only_together_does_not_land() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=4).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(4, 2, vec![build], None, workers).await;
    w.works(&["A1"]).await;
    let trial = w.fake.set_batch_hold(TRIAL, 0);
    *w.fake.breaks_outcomes.lock().unwrap() = Some("a.txt+b.txt".into());
    let (a, ..) = w.add_task("a", &["a.txt"], "a.txt", "a\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("the first is tried", || async { w.fake.batch_hold_waiting() == 1 }).await;
    let (b, ..) = w.add_task("b", &["b.txt"], "b.txt", "b\n", "").await;
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("both are tried, each by itself", || async { w.fake.batch_hold_waiting() == 2 }).await;
    w.fake.clear_batch_hold();
    trial.permits.add_permits(1);
    wait_until("one lands, and the other goes back", || async {
        let states = [w.task_state(&a).await, w.task_state(&b).await];
        states.contains(&TaskState::Merged) && states.contains(&TaskState::SentBack)
    })
    .await;
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

/// A single change that passed on the very main it lands on is tried too. It needs no other check again.
#[tokio::test]
async fn a_change_that_would_land_alone_is_tried_as_well() {
    let _serial = BATCH_TEST_LOCK.lock().await;
    let build = Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 300, ..Check::default() };
    let workers = (1..=2).map(|n| worker_cfg(&format!("w-0{n}"), 4, true)).collect();
    let w = world_batch(2, 3, vec![build], None, workers).await;
    w.works(&["A1"]).await;
    *w.fake.breaks_outcomes.lock().unwrap() = Some("bad.txt".into());
    let (bad, ..) = w.add_task("bad", &["bad.txt"], "bad.txt", "x\n", "").await;
    let (handle, _metrics, _control) = spawn_scheduler(&w, w.ctx.clone(), None, None, None);
    wait_until("it is sent back", || async { w.task_state(&bad).await == TaskState::SentBack }).await;
    let (good, ..) = w.add_task("good", &["good.txt"], "good.txt", "x\n", "").await;
    let _ = w.ctx.events.send(RunEvent::Gate);
    wait_until("the other lands", || async { w.task_state(&good).await == TaskState::Merged }).await;
    assert_eq!(w.batches_of().await, [(BatchState::Failed, vec![bad]), (BatchState::Merged, vec![good])]);
    let on_main = w.fake.ran().iter().filter(|c| c.id.ends_with(".main.A1.1")).count();
    assert_eq!(on_main, 1, "main is tried on the same worker before the one goes back, and else not");
    w.ctx.shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}
