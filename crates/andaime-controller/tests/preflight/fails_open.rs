//! A preflight that cannot be done leaves the work to the gate.

use crate::link::{PROBE, shell_ok};
use crate::world::{World, check, gate, world};
use andaime_agent::{Playbook, Role};
use andaime_controller::run::{CacheMode, Cluster, ControllerTool};
use andaime_controller::sandbox::{DEFAULT_IMAGE, GateSandbox, NetProfile, SandboxPlan};
use andaime_core::ToolOutput;
use andaime_proto::{Capabilities, SandboxCaps};
use andaime_store::{PreflightState, TaskState};
use serde_json::json;
use std::sync::Arc;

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

/// A preflight whose project runs its checks in sandboxes never falls back to the worker itself on
/// a worker that cannot run them: the finish goes on to the gate, and no check runs.
#[tokio::test]
async fn preflight_with_sandboxes_never_runs_checks_bare_on_a_worker_without_them() {
    let unready = SandboxCaps {
        ready: false,
        gate: true,
        problem: Some("Docker does not answer: daemon down".into()),
        ..SandboxCaps::default()
    };
    for (n, sandbox, why) in
        [(0, SandboxCaps::default(), "older than gate sandboxes"), (1, unready, "Docker does not answer")]
    {
        let mut w =
            world(gate(true, false, 300, CacheMode::Off, None), vec![check("build", "cargo build", true)], "").await;
        let mut settings = (*w.ctx.settings).clone();
        settings.sandbox = Some(SandboxPlan {
            image: DEFAULT_IMAGE.into(),
            cpus: 2.0,
            memory_mb: 4096,
            pids: 512,
            profiles: NetProfile::built_in(),
            gate: GateSandbox::default(),
        });
        settings.clusters = vec![Cluster {
            id: "core".into(),
            role: Role::Builder,
            agents: 1,
            playbook: Playbook { name: "core".into(), text: String::new() },
            network_profile: "direct".into(),
        }];
        w.ctx.settings = Arc::new(settings);
        let mut caps = (*w.link.caps.lock().unwrap()).clone().unwrap_or_else(Capabilities::default);
        caps.sandbox = sandbox;
        *w.link.caps.lock().unwrap() = Some(caps);
        let id = format!("builder-01.1.1.{}", 40 + n);
        let r = w.tool().call(&w.ctx, &w.caller(), &id, &World::finish_args()).await;
        assert!(!r.is_error, "case {n}: {}", r.content);
        let task = w.store.task(&w.task).await.unwrap().unwrap();
        assert_eq!(task.state, TaskState::Gate, "case {n}: goes on to the gate");
        let pf = task.data.preflight.expect("preflight was stored");
        assert_eq!(pf.state, PreflightState::Unknown, "case {n}");
        assert!(pf.detail.contains(why), "case {n}: {}", pf.detail);
        assert!(w.link.commands_run().is_empty(), "case {n}: no check ran as the worker itself");
        assert_eq!(w.link.last_dir("checkout_commit"), None, "case {n}: no checkout was made");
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
