//! The exec journal across restarts with many entries: no finished exec runs again, old results
//! are not rewritten as interrupted, and the journal does not grow on a restart without work.
//! (Regression tests for an audit finding.)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use andaime_worker::executor::{Executor, Start};
use std::fmt::Write as _;
use std::path::Path;

/// A journal of `n` execs that all started and finished successfully, as a long-running worker
/// leaves it (one `started` and one `done` line each).
fn write_journal(data: &Path, n: usize) {
    std::fs::create_dir_all(data).unwrap();
    let mut text = String::new();
    for i in 1..=n {
        writeln!(text, r#"{{"event":"started","exec_id":"x_{i}"}}"#).unwrap();
        writeln!(text, r#"{{"event":"done","exec_id":"x_{i}","output":{{"content":"result {i}","is_error":false,"truncated":false}},"duration_ms":1}}"#).unwrap();
    }
    std::fs::write(data.join("execs.jsonl"), text).unwrap();
}

fn lines(data: &Path) -> usize {
    std::fs::read_to_string(data.join("execs.jsonl")).unwrap().lines().count()
}

#[tokio::test]
async fn after_one_restart_the_latest_result_is_forgotten_and_the_exec_would_run_again() {
    let dir = tempfile::tempdir().unwrap();
    let (data, ws) = (dir.path().join("data"), dir.path().join("ws"));
    write_journal(&data, 4000);
    let before = lines(&data);

    // The worker restarts (systemd restart, install-worker.sh update, crash).
    let ex = Executor::new(&data, &ws).unwrap();

    // x_4000 finished; its ExecDone was lost with the old process, so the controller still has
    // it open and re-sends it after the reconnect. It must be answered from the journal...
    match ex.begin("x_4000").unwrap() {
        Start::AlreadyDone(out, _) => assert_eq!(out.content, "result 4000"),
        Start::New(_) => panic!("x_4000 already ran, but begin() says New"),
        Start::AlreadyRunning => panic!("unexpected AlreadyRunning"),
    }
    drop(ex);
    assert_eq!(lines(&data), before, "a restart without work adds nothing to the journal");
}

#[tokio::test]
async fn a_restart_rewrites_successful_old_results_as_interrupted_and_grows_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let (data, ws) = (dir.path().join("data"), dir.path().join("ws"));
    write_journal(&data, 2100);
    let before = lines(&data);
    let ex = Executor::new(&data, &ws).unwrap();
    let after = lines(&data);
    // x_1 finished successfully ("result 1"), yet the journal now answers it as interrupted.
    let Start::AlreadyDone(out, _) = ex.begin("x_1").unwrap() else { panic!("x_1 not done") };
    assert!(!out.is_error && out.content == "result 1", "x_1 is now reported as: {:?}", out.content);
    assert_eq!(after, before, "the journal did not grow");
}

#[tokio::test]
async fn repeated_restarts_without_new_work_evict_the_latest_result() {
    let dir = tempfile::tempdir().unwrap();
    let (data, ws) = (dir.path().join("data"), dir.path().join("ws"));
    write_journal(&data, 2500);
    for restart in 1..=4 {
        let ex = Executor::new(&data, &ws).unwrap();
        if let Start::New(_) = ex.begin("x_2500").unwrap() {
            panic!("after restart {restart}, x_2500 would run a second time");
        }
    }
}

#[tokio::test]
async fn an_interrupted_call_is_answered_once_and_stays_answered() {
    let dir = tempfile::tempdir().unwrap();
    let (data, ws) = (dir.path().join("data"), dir.path().join("ws"));
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("execs.jsonl"), "{\"event\":\"started\",\"exec_id\":\"x_1\"}\n").unwrap();
    for _ in 0..3 {
        let ex = Executor::new(&data, &ws).unwrap();
        let Start::AlreadyDone(out, _) = ex.begin("x_1").unwrap() else { panic!("x_1 must not run") };
        assert!(out.is_error && out.content.contains("stopped before this call finished"));
    }
    assert_eq!(lines(&data), 2, "one started and one done line, however many restarts");
}
