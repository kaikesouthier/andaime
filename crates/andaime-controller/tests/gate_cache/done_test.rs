//! The task's own test: run first, once, and no attempt lost where it cannot run at all.

use crate::worker::shell_ok;
use crate::world::{WorldOpts, check, world};
use andaime_controller::run::CacheMode;
use andaime_controller::run::gate::Step;
use andaime_store::{AttemptState, TaskState, TestCounts};

// ---- fast feedback, typed failures, baseline attribution and preflight reuse ----------------------

#[tokio::test]
async fn done_test_first_fails_fast_and_environment_faults_are_not_charged() {
    let done = "python3 -m pytest tests/test_a.py";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_command(done, shell_ok("/usr/bin/python3: No module named pytest\n[exit code: 1]", 1));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert!(w.fake.shell_ids("cargo build").is_empty(), "the cheap done-test failed before the full project check ran");
    assert_eq!(w.fake.shell_ids(done).len(), 1, "the task done-test ran once");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(
        (task.state, task.data.send_backs),
        (TaskState::SentBack, 0),
        "an environment fault is handed back without charging the task"
    );
    let reason = w.store.gate_reason(&w.task).await.unwrap().unwrap();
    assert!(
        reason.contains("could not run in the gate environment") && reason.contains("env_missing_module"),
        "{reason}"
    );
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let build = row.checks.iter().find(|c| c.name == "build").unwrap();
    assert_eq!(build.state, "queued", "no configured check ran after the done-test failed");
    let done_check = row.checks.iter().find(|c| c.name == "done-test").unwrap();
    assert_eq!(done_check.state, "fail");
    let attempts = w.store.gate_attempts(row.id).await.unwrap();
    let last = attempts.last().unwrap();
    assert_eq!((last.state, last.cause.as_str()), (AttemptState::SentBack, "env_missing_module"));
    assert_eq!(
        w.store.gate_failure_of_task(&w.task).await.unwrap(),
        Some(("environment".into(), "env_missing_module".into())),
        "the typed class and cause are persisted in task data for lifecycle recovery"
    );
    let events = w.store.recent_events(50).await.unwrap();
    assert!(events.iter().any(|e| e.title.contains("sent back by the gate (environment fault)")), "{events:?}");
}

#[tokio::test]
async fn unittest_done_test_counts_are_parsed_into_task_data() {
    let done = "python3 -m unittest tests.test_a";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    w.fake.set_command(done, shell_ok("....\nRan 3 tests in 0.002s\n\nOK\n[exit code: 0]", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged);
    assert_eq!(task.data.tests, Some(TestCounts { passed: 3, failed: 0 }));
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let done_check = row.checks.iter().find(|c| c.name == "done-test").unwrap();
    assert_eq!((done_check.state.as_str(), done_check.detail.as_str()), ("pass", "3 passed, 0 failed"));
}

#[tokio::test]
async fn placeholder_done_test_is_rejected_before_any_check_and_not_charged() {
    let done = "python3 -c \"import sys; sys.exit(0 if 'T-2698 reissue placeholder' else 1)\"";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    w.fake.set_probe(shell_ok("toolchain A", 0));
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert!(w.fake.shell_ids("cargo build").is_empty(), "no configured check ran");
    assert!(w.fake.shell_ids(done).is_empty(), "the placeholder never ran as a test");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(
        (task.state, task.data.send_backs),
        (TaskState::SentBack, 0),
        "a packet fault is not charged to the task"
    );
    let reason = w.store.gate_reason(&w.task).await.unwrap().unwrap();
    assert!(reason.contains("not a real test"), "{reason}");
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let attempts = w.store.gate_attempts(row.id).await.unwrap();
    let last = attempts.last().unwrap();
    assert_eq!((last.state, last.cause.as_str()), (AttemptState::SentBack, "packet_invalid_noop_done_test"));
    assert_eq!(
        w.store.gate_failure_of_task(&w.task).await.unwrap(),
        Some(("packet_invalid".into(), "packet_invalid_noop_done_test".into()))
    );
}

#[tokio::test]
async fn task_done_test_equal_to_a_configured_check_runs_once() {
    let mut opts = WorldOpts::gate(vec![check("ci", "sh ./ci.sh", 600)], None, "sh ./ci.sh");
    opts.gate.cache = CacheMode::Off;
    opts.gate.toolchain_probe = None;
    let w = world(opts).await;
    w.fake.set_command(
        "sh ./ci.sh",
        shell_ok("test result: ok. 4 passed; 0 failed; finished in 0.01s\n[exit code: 0]", 0),
    );
    let mut gate = w.gate();
    assert_eq!(gate.step().await.unwrap(), Step::Done);
    assert_eq!(w.fake.shell_ids("sh ./ci.sh").len(), 1, "the duplicated done-test/check command runs once");
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged);
    assert_eq!(task.data.tests, Some(TestCounts { passed: 4, failed: 0 }));
    let row = w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().remove(0);
    let by_name = |name: &str| row.checks.iter().find(|c| c.name == name).cloned().unwrap();
    assert_eq!((by_name("ci").state.as_str(), by_name("done-test").state.as_str()), ("pass", "pass"));
    assert_eq!(by_name("done-test").detail, "4 passed, 0 failed");
}

/// No attempt of a done-test with an open quote can pass: the packet goes back before a worker
/// or a slot is used, and the task is not charged.
#[tokio::test]
async fn a_done_test_that_is_no_shell_command_never_costs_an_attempt() {
    let done = "python3 -c 'import app";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::SentBack, 0));
    assert!(w.store.gate_attempts(w.gate_id).await.unwrap().is_empty(), "no attempt was made");
    assert!(w.fake.procs().is_empty(), "no worker was asked");
    let reason = w.store.gate_reason(&w.task).await.unwrap().unwrap();
    assert!(reason.contains("not a valid command") && reason.contains(done), "{reason}");
    assert_eq!(
        w.store.gate_failure_of_task(&w.task).await.unwrap(),
        Some(("packet_invalid".into(), "packet_invalid_done_test_syntax".into()))
    );
}

/// The same for code Python cannot read, and the builder is told how to hand it back.
#[tokio::test]
async fn a_done_test_python_cannot_read_never_costs_an_attempt() {
    let done = "python3 -c 'import app; try: app.run() finally: app.stop()'";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::SentBack, 0));
    assert!(w.fake.procs().is_empty(), "no worker was asked");
    let reason = w.store.gate_reason(&w.task).await.unwrap().unwrap();
    assert!(reason.contains("Python takes no `try`") && reason.contains("outcome `blocked`"), "{reason}");
}

/// What only Python can tell: it could not parse the code the command gives it.
#[tokio::test]
async fn a_done_test_python_calls_invalid_is_the_packets_fault() {
    let done = "python3 -c 'import app; assert app.run('";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    let log = "  File \"<string>\", line 1\n    import app; assert app.run(\n                              ^\nSyntaxError: '(' was never closed\n[exit code: 1]";
    w.fake.set_command(done, shell_ok(log, 1));
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::SentBack, 0));
    let reason = w.store.gate_reason(&w.task).await.unwrap().unwrap();
    assert!(reason.contains("'(' was never closed"), "{reason}");
}

/// What only the shell can tell: it could not parse the command, so the packet is at fault.
#[tokio::test]
async fn a_done_test_the_shell_cannot_parse_is_the_packets_fault() {
    let done = "if test -f app.py; then python3 -m unittest";
    let w = world(WorldOpts::gate(vec![check("build", "cargo build", 600)], None, done)).await;
    let log = "/bin/bash: -c: line 2: syntax error: unexpected end of file\n[exit code: 2]";
    w.fake.set_command(done, shell_ok(log, 2));
    assert_eq!(w.gate().step().await.unwrap(), Step::Done);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::SentBack, 0));
    assert!(w.fake.shell_ids("cargo build").is_empty(), "no check ran after it");
    assert_eq!(
        w.store.gate_failure_of_task(&w.task).await.unwrap(),
        Some(("packet_invalid".into(), "packet_invalid_done_test_syntax".into()))
    );
}
