//! A preflight that cannot be done leaves the work to the gate.

use crate::link::{PROBE, shell_ok};
use crate::world::{World, check, gate, world};
use andaime_controller::run::{CacheMode, ControllerTool};
use andaime_core::ToolOutput;
use andaime_store::{PreflightState, TaskState};
use serde_json::json;

#[tokio::test]
async fn preflight_timeout_or_signal_fails_open_to_the_gate() {
    let cases = [
        ToolOutput::ok("timed out").with_metadata(json!({"timed_out": true})),
        ToolOutput::ok("[the worker's memory ran out, with all that runs there]")
            .with_metadata(json!({"exit_code": 1})),
        ToolOutput::ok("FAIL: test_a\nsqlite3.OperationalError: database or disk is full")
            .with_metadata(json!({"exit_code": 1})),
        ToolOutput::ok("killed").with_metadata(json!({"signal": "SIGKILL"})),
        ToolOutput::ok("no exit code"),
    ];
    for (i, out) in cases.into_iter().enumerate() {
        let w =
            world(gate(true, false, 300, CacheMode::Run, Some(PROBE)), vec![check("build", "cargo build", true)], "")
                .await;
        w.link.set_command("cargo build", out);
        let exec_id = format!("builder-01.1.1.{}", 10 + i);
        let r = w.tool().call(&w.ctx, &w.caller(), &exec_id, &World::finish_args()).await;
        assert!(!r.is_error, "case {i}: {}", r.content);
        let task = w.store.task(&w.task).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Gate, "case {i}: fails open to the gate");
        assert_eq!(task.data.preflight.unwrap().state, PreflightState::Unknown, "case {i}");
        assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1, "case {i}");
        assert_eq!(w.store.gate_cache_prune(i64::MAX, 0).await.unwrap(), 0, "case {i}: nothing cached");
    }
}

#[tokio::test]
async fn preflight_budget_exhausted_fails_open_without_running_the_rest() {
    let w = world(
        // Seconds: a loaded machine needs a few before the first check starts.
        gate(true, false, 10, CacheMode::Off, None),
        vec![check("first", "first-check", true), check("second", "second-check", true)],
        "",
    )
    .await;
    w.link.set_command("first-check", shell_ok("5 passed\n[exit code: 0]", 0));
    w.link.set_command("second-check", shell_ok("5 passed\n[exit code: 0]", 0));
    *w.link.sleep_on.lock().unwrap() = Some(("first-check".into(), 10_100));
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.20", &World::finish_args()).await;
    assert!(!r.is_error, "the budget running out fails open: {}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1);
    let pf = task.data.preflight.unwrap();
    assert_eq!(pf.state, PreflightState::Unknown);
    assert_eq!(pf.detail, "the preflight budget ran out");
    assert_eq!((pf.checks[0].state.as_str(), pf.checks[1].state.as_str()), ("pass", "queued"));
    let commands = w.link.commands_run();
    assert!(commands.contains(&"first-check".to_owned()), "{commands:?}");
    assert!(!commands.contains(&"second-check".to_owned()), "the second check never ran: {commands:?}");
}

#[tokio::test]
async fn worker_gone_during_preflight_enqueues_gate_without_blocking() {
    // No capabilities at all: unknown before any checkout, gate enqueued.
    let w =
        world(gate(true, false, 300, CacheMode::Run, Some(PROBE)), vec![check("build", "cargo build", true)], "").await;
    *w.link.caps.lock().unwrap() = None;
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.30", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1);
    let pf = task.data.preflight.unwrap();
    assert_eq!(pf.state, PreflightState::Unknown);
    assert!(pf.detail.contains("capabilities"), "{}", pf.detail);
    let ids = w.link.ids();
    assert_eq!(ids.len(), 1, "only the commit ran, no checkout: {ids:?}");

    // A worker link error mid-preflight still enqueues the gate and keeps the task.
    let w = world(gate(true, false, 300, CacheMode::Off, None), vec![check("build", "cargo build", true)], "").await;
    *w.link.error_on_command.lock().unwrap() = Some("cargo build".into());
    let r = w.tool().call(&w.ctx, &w.caller(), "builder-01.1.1.31", &World::finish_args()).await;
    assert!(!r.is_error, "{}", r.content);
    let task = w.store.task(&w.task).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Gate);
    assert_eq!(w.store.gate_rows(w.ctx.run_id, 10).await.unwrap().len(), 1);
    let pf = task.data.preflight.unwrap();
    assert_eq!(pf.state, PreflightState::Unknown);
    assert!(pf.detail.contains("worker call failed"), "{}", pf.detail);
}
