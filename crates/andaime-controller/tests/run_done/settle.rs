//! What the gate does once nothing is open: the run ends, or the overseer hears of it.

use crate::worker::DONE_TEST;
use crate::world::{PATIENCE, escalations, world};
use andaime_controller::run::gate::settle::Settle;
use andaime_controller::run::gate::{Gate, Step, run_gate_with};
use andaime_controller::run::{RunCtx, RunEvent};
use andaime_store::{Level, NewProofRun, NewTask, OutcomeData, OutcomeStep, ProofResult, TaskState};
use std::sync::atomic::Ordering;

/// Rule 2: the gate records the project test's verdict with the commit it ran on; when its merge
/// moves main there and nothing is open, the run is done, and the gate stops.
#[tokio::test]
async fn the_last_merge_with_a_passing_done_test_ends_the_run() {
    let w = world(Some(DONE_TEST), false).await;
    let mut events = w.ctx.events.subscribe();
    let gate = tokio::spawn(run_gate_with(w.ctx.clone(), w.exec()));
    tokio::time::timeout(PATIENCE, gate).await.expect("the gate stops once the run is done").unwrap();

    let run = w.run().await;
    assert!(run.is_done());
    assert_eq!(run.done_commit.as_deref(), Some(w.main().as_str()), "done on the merge");
    assert_eq!(run.done_summary.as_deref(), Some("5 tests passed"));
    assert!(w.ctx.shutdown.is_cancelled(), "the run's own stop fired");
    let ran = w.fake.ran();
    assert!(ran.iter().any(|id| id.contains(".project-test-")), "{ran:?}");
    assert!(ran.iter().all(|id| !id.starts_with("settle.")), "the merge's verdict was main's: {ran:?}");
    let ends = w.ends().await;
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].level, Level::Info);
    let short = &w.main()[..7];
    assert!(ends[0].detail.contains(short) && ends[0].detail.contains("5 passed, 0 failed"), "{}", ends[0].detail);
    let mut seen = Vec::new();
    while let Ok(e) = events.try_recv() {
        seen.push(e);
    }
    assert!(seen.contains(&RunEvent::Run), "{seen:?}");
    assert!(!seen.iter().any(|e| matches!(e, RunEvent::Escalation { .. })), "{seen:?}");

    // A task the owner (or a late plan) adds now is refused: a done run takes no work.
    let late = NewTask { key: "late".into(), cluster: "build".into(), title: "Late".into(), ..NewTask::default() };
    let refused = w.ctx.store.add_tasks(w.ctx.run_id, vec![late]).await.unwrap();
    assert_eq!(refused, Err(andaime_store::TaskProblem::RunDone));
}

/// A project with outcomes and no done-test is done when all of them work on main as it is.
#[tokio::test]
async fn outcomes_that_all_work_on_main_end_the_run() {
    let w = world(None, true).await;
    let store = &w.ctx.store;
    let mut events = w.ctx.events.subscribe();
    let data = OutcomeData { says: "A link is made short".into(), ..OutcomeData::default() };
    let step = OutcomeStep { says: "it is short".into(), ..OutcomeStep::default() };
    store.put_outcome("demo", "A", 1, OutcomeData { steps: vec![step], ..data }).await.unwrap();
    let mut gate = w.gate();
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    assert!(escalations(&mut events).is_empty(), "what does not work asks for its work itself");

    let ran = |commit: &str| NewProofRun {
        project: "demo".into(),
        outcome: "A".into(),
        proof: 1,
        recipe: 1,
        commit: commit.into(),
        worker: "w-01".into(),
        task: None,
        result: ProofResult::Green,
        green: 1,
        detail: String::new(),
        log: String::new(),
        began: 1,
        ms: 1,
    };
    store.add_proof_run(ran("an earlier commit")).await.unwrap();
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle, "it was not tried on what main is now");
    store.add_proof_run(ran(&w.main())).await.unwrap();
    assert_eq!(gate.settle().await.unwrap(), Settle::Done);
    let run = w.run().await;
    assert_eq!((run.done_commit, run.done_summary.as_deref()), (Some(w.main()), Some("all 1 outcomes work")));
    assert!(w.fake.ran().is_empty(), "nothing else had to run");
}

/// Rule 3: everything is merged but the done-test fails on main: the overseer is told at once,
/// with the first failing line, and once per main commit while nothing is open.
#[tokio::test]
async fn all_merged_with_a_failing_done_test_escalates_to_the_overseer() {
    let w = world(Some(DONE_TEST), false).await;
    w.fake.failing.lock().unwrap().push(DONE_TEST.into());
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let task = w.ctx.store.task("T-001").await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged, "the project's done-test does not decide the merge");

    let mut events = w.ctx.events.subscribe();
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    let told = escalations(&mut events);
    assert_eq!(told.len(), 1, "{told:?}");
    let short = &w.main()[..7];
    assert!(told[0].contains(&format!("fails on main at {short}: error[E0308]: mismatched types")), "{}", told[0]);
    assert!(told[0].contains("Re-plan"), "{}", told[0]);
    assert!(!w.run().await.is_done());
    assert!(!w.ctx.shutdown.is_cancelled());
    let warned = w.ctx.store.recent_events(50).await.unwrap();
    assert!(warned.iter().any(|e| e.level == Level::Warn && e.title.contains("done-test fails on main")));

    // Waking again on the same main says nothing new.
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    assert!(escalations(&mut events).is_empty());

    // A re-plan's task opens the run; once it closes on the same failing main, the overseer is
    // told again.
    let more =
        NewTask { key: "r".into(), cluster: "study".into(), title: "Read the logs".into(), ..NewTask::default() };
    w.ctx.store.add_tasks(w.ctx.run_id, vec![more]).await.unwrap().unwrap();
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    assert!(escalations(&mut events).is_empty(), "a task is open");
    w.ctx.store.set_task_state("T-002", TaskState::Merged, None).await.unwrap();
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    assert_eq!(escalations(&mut events).len(), 1);
    assert!(w.fake.ran().iter().all(|id| !id.starts_with("settle.")), "main's verdict was known");
    assert!(w.ends().await.is_empty());
}

/// Rule 5: after a restart with nothing open and main's verdict unknown (the first real run's
/// state), the done-test runs once on main, even when the controller stops while it runs and
/// restarts twice; then the run is done.
#[tokio::test]
async fn a_restart_with_nothing_open_checks_main_exactly_once() {
    let w = world(Some(DONE_TEST), true).await;
    let main = w.main();
    let run = w.ctx.run_id;

    // The first start: the check of main begins, and the controller stops while the worker
    // runs the done-test.
    w.fake.hold.store(true, Ordering::SeqCst);
    let first = w.restarted();
    let gate = tokio::spawn(run_gate_with(first.clone(), w.exec()));
    tokio::time::timeout(PATIENCE, w.fake.held.notified()).await.expect("the done-test was sent");
    first.shutdown.cancel();
    tokio::time::timeout(PATIENCE, gate).await.expect("the gate stops").unwrap();
    assert!(!w.run().await.is_done());
    let prefix = format!("settle.{run}.{}.0", &main[..12]);
    let ran = w.fake.ran();
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert_eq!(ran[0], format!("{prefix}.checkout"));
    assert!(ran[1].starts_with(&format!("{prefix}.project-test-")), "{ran:?}");

    // The second start asks for the same execs: the worker's journal answers them.
    w.fake.hold.store(false, Ordering::SeqCst);
    let second = w.restarted();
    let gate = tokio::spawn(run_gate_with(second.clone(), w.exec()));
    tokio::time::timeout(PATIENCE, gate).await.expect("the gate stops once the run is done").unwrap();
    assert_eq!(w.fake.ran(), ran, "nothing ran twice");
    let done = w.run().await;
    assert!(done.is_done());
    assert_eq!(
        (done.done_commit.as_deref(), done.done_summary.as_deref()),
        (Some(main.as_str()), Some("5 tests passed"))
    );
    assert!(second.shutdown.is_cancelled());
    let verdict = w.ctx.store.main_test(run).await.unwrap().unwrap();
    assert_eq!((verdict.commit.as_str(), verdict.passed), (main.as_str(), true));
    assert_eq!(w.ctx.store.test_samples(run).await.unwrap().len(), 1, "the check feeds the chart once");
    let branches = w.bare.git(&["branch", "--list", "gate/*"]);
    assert!(branches.is_empty(), "the check's branch is deleted: {branches}");

    // The third start finds the run done: it runs nothing.
    let third = w.restarted();
    let gate = tokio::spawn(run_gate_with(third, w.exec()));
    tokio::time::timeout(PATIENCE, gate).await.expect("the gate stops at once").unwrap();
    assert_eq!(w.fake.ran(), ran);
    assert_eq!(w.ends().await.len(), 1);
}

/// Rule 4: without a done-test, nothing open tells the overseer to end the run with
/// `finish_run`, once; nothing runs on a worker.
#[tokio::test]
async fn without_a_done_test_the_overseer_is_told_to_finish_the_run() {
    let w = world(None, true).await;
    let mut events = w.ctx.events.subscribe();
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Idle);
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    let told = escalations(&mut events);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("`finish_run`") && told[0].contains("no done-test"), "{}", told[0]);
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    assert!(escalations(&mut events).is_empty());
    assert!(w.fake.ran().is_empty());
    assert!(!w.run().await.is_done());
}

/// A run that has no task yet is being planned, not done.
#[tokio::test]
async fn a_run_with_no_task_is_not_settled() {
    let w = world(Some(DONE_TEST), true).await;
    let ctx = RunCtx { run_id: w.ctx.store.current_run("fresh").await.unwrap().id, ..w.ctx.clone() };
    let mut events = ctx.events.subscribe();
    let mut gate = Gate::new(ctx, w.exec());
    assert_eq!(gate.settle().await.unwrap(), Settle::Idle);
    assert!(escalations(&mut events).is_empty());
    assert!(w.fake.ran().is_empty());
}
