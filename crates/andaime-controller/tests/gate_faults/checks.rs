//! Checks that changed, that keep failing or that ran nothing.

use crate::world::world;
use andaime_controller::run::dispatch::assign;
use andaime_controller::run::gate::{Gate, GateExec, HOLD_AFTER, Step};
use andaime_controller::run::{Check, RunCtx};
use andaime_store::{AgentRow, AgentState, AttemptState, FailureClass, GateState, TaskState};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// A check's exec id carries a fingerprint of its command. The owner makes a check stricter
/// and restarts the controller while an entry is mid-gate: the restarted round runs the new
/// command on the merged tree instead of taking the old command's result from the journal.
#[tokio::test]
async fn a_check_changed_across_a_restart_runs_its_new_command() {
    let w = world(None, 3, 50).await;
    *w.fake.stop_on_command.lock().unwrap() = Some(("cargo build".into(), w.ctx.shutdown.clone()));
    assert_eq!(w.gate().step().await.unwrap(), Step::Stopped, "stopped after `cargo build` ran");

    let strict = "cargo build --locked && cargo deny check";
    w.fake.shell.lock().unwrap().insert(strict.into(), ("error: banned crate\n[exit code: 1]".into(), 1));
    let mut settings = (*w.ctx.settings).clone();
    settings.checks =
        vec![Check { name: "build".into(), command: strict.into(), timeout_secs: 600, ..Check::default() }];
    let ctx = RunCtx { shutdown: CancellationToken::new(), settings: Arc::new(settings), ..w.ctx.clone() };
    let before = w.main();
    let mut gate = Gate::new(ctx, Arc::clone(&w.fake) as Arc<dyn GateExec>);
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert!(w.fake.ran.lock().unwrap().iter().any(|c| c.input["command"] == strict), "the new command ran");
    assert_eq!(w.main(), before);
    assert_eq!(w.task("T-001").await.state, TaskState::SentBack);
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("banned crate"), "{reason}");
}

/// Past `max_send_backs` the task is paused for the overseer, not left `sent_back` for the
/// dispatcher to hand straight back to its owner: builder and gate would loop without end.
#[tokio::test]
async fn past_max_send_backs_the_task_waits_for_the_overseer() {
    let mut w = world(None, 1, 50).await;
    w.fake.shell.lock().unwrap().insert("cargo build".into(), ("error[E0308]\n[exit code: 101]".into(), 101));
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs), (TaskState::Paused, 1));
    let attempts = w.ctx.store.gate_attempts(1).await.unwrap();
    assert_eq!(attempts.last().map(|a| (a.state, a.cause.as_str())), Some((AttemptState::Held, "check")));
    let held = t.data.held_for.first().expect("its record says why");
    assert_eq!((held.cause.as_str(), held.class), ("check", andaime_store::FailureClass::TaskCode));
    assert!(held.reason.contains("error[E0308]"), "{}", held.reason);
    let escalations = w.escalations();
    assert!(
        escalations.iter().any(|(agent, why)| agent == "builder-01" && why.contains("sent back 1 times")),
        "the overseer heard of it: {escalations:?}"
    );
    let tasks = w.ctx.store.tasks(w.ctx.run_id).await.unwrap();
    let agent = AgentRow {
        id: "builder-01".into(),
        run_id: w.ctx.run_id,
        cluster: "build".into(),
        role: "builder".into(),
        state: AgentState::Idle,
        updated_at: 0,
        worker_id: Some("w-01".into()),
        task_id: None,
        doing: String::new(),
        turns: 0,
        session: 0,
        paused_reason: String::new(),
        data: Value::Null,
        origin: andaime_store::AgentOrigin::Configured,
    };
    let online: HashSet<String> = ["w-01".to_owned()].into();
    let picks = assign(&tasks, &[agent], &online, &HashSet::new(), &HashSet::new(), andaime_store::LeasePolicy::Legacy);
    assert!(!picks.iter().any(|p| p.task == "T-001"), "the dispatcher does not hand T-001 back: {picks:?}");
}

/// A done-test that ran no test at all (`cargo test the_new_test` after the builder renamed or
/// deleted that test: 0 passed, N filtered out, exit 0) does not pass.
#[tokio::test]
async fn a_done_test_that_ran_no_test_sends_the_task_back() {
    let w = world(None, 3, 50).await;
    let log = "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out; \
               finished in 0.00s\n[exit code: 0]";
    w.fake.shell.lock().unwrap().insert("cargo test".into(), (log.into(), 0));
    let before = w.main();
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    assert_eq!(w.main(), before);
    assert_eq!(w.task("T-001").await.state, TaskState::SentBack);
    let reason = w.ctx.store.gate_reason("T-001").await.unwrap().unwrap();
    assert!(reason.contains("`done-test` failed") && reason.contains("ran no test"), "{reason}");
}

/// A configured check that cannot run in the worker's environment is not the task's fault: the
/// entry waits, is charged no send-back, and after `HOLD_AFTER` such faults in a row is held and
/// the overseer told. The first environment fault is still announced at once.
#[tokio::test]
async fn environment_faults_are_bounded_and_held_without_charging_the_task() {
    let mut w = world(None, 3, 50).await;
    w.fake
        .shell
        .lock()
        .unwrap()
        .insert("cargo build".into(), ("sh: 1: cargo: not found\n[exit code: 127]".into(), 127));
    let before = w.main();
    let mut gate = w.gate();
    for _ in 1..HOLD_AFTER {
        let step = gate.step().await.unwrap();
        assert!(matches!(&step, Step::Wait(why) if why.contains("could not run in the gate environment")), "{step:?}");
        let t = w.task("T-001").await;
        assert_eq!((t.state, t.data.send_backs), (TaskState::Gate, 0), "not held or charged before the bound");
    }
    assert_eq!(gate.step().await.unwrap(), Step::Done, "held at the last try");
    assert_eq!(w.main(), before, "main never moved");
    let t = w.task("T-001").await;
    assert_eq!((t.state, t.data.send_backs), (TaskState::Paused, 0), "held, never sent back");
    let entry = w.entry().await;
    assert_eq!(entry.state, GateState::SentBack, "the held entry is closed");
    assert!(entry.reason.contains("could not check T-001 5 times in a row"), "{}", entry.reason);
    let attempts = w.ctx.store.gate_attempts(entry.id).await.unwrap();
    assert_eq!(attempts.len(), usize::try_from(HOLD_AFTER).unwrap(), "one attempt per try");
    let last = attempts.iter().max_by_key(|a| a.attempt_no).unwrap();
    assert_eq!((last.cause.as_str(), last.failures), ("env_command_not_found", HOLD_AFTER));
    let failure = t.data.last_failure.clone().expect("the hold records its real cause");
    assert_eq!(
        (failure.class, failure.cause.as_str(), failure.attempt_id),
        (FailureClass::Environment, "env_command_not_found", Some(last.id))
    );
    assert_eq!(t.data.held_for, vec![failure]);
    assert!(t.data.recovery_escalated, "automatic recovery leaves the held task alone");
    assert!(t.data.paused_at.is_some());
    let escalations = w.escalations();
    assert!(
        escalations.iter().any(|(_, why)| why.contains("could not run in the gate environment")),
        "the first environment fault is told: {escalations:?}"
    );
    assert!(
        escalations.iter().any(|(_, why)| why.contains("could not check T-001 5 times in a row")),
        "the hold is told: {escalations:?}"
    );
    let events = w.ctx.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title == "gate.environment_fault"), "{events:?}");
    assert!(events.iter().any(|e| e.title.contains("held by the gate")), "{events:?}");
}
