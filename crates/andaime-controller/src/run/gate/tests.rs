#![allow(clippy::large_futures)]

use super::attempt::{Ran, judge, judge_done_test, shell, tail};
use super::select::{blocked_ready, choose_next};
use super::*;
use crate::run::Caller;
use crate::run::host::{HubLink, WorkerLink};
use crate::run::preflight::LinkExec;
use crate::run::repo::{fingerprint, gate_branch};
use andaime_core::ToolOutput;
use andaime_store::{GateState, TestCounts};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn the_gates_calls_run_as_the_worker_in_no_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let image = crate::sandbox::DEFAULT_IMAGE.into();
    let sandbox = andaime_proto::SandboxCaps { ready: true, image, egress: true, ..Default::default() };
    let caps = andaime_proto::Capabilities { sandbox, tools: vec!["repo".into()], ..Default::default() };
    let mut rx = hub.attach(&worker, caps);
    let call = ExecCall {
        worker: worker.clone(),
        id: "gate.T-001.merge".into(),
        tool: "repo".into(),
        input: json!({"action": "merge", "dir": "gate/demo"}),
        cwd: None,
        timeout: Duration::from_secs(60),
    };
    let cancel = CancellationToken::new();
    let gate = HubExec::new(Arc::clone(&hub));
    let running = {
        let cancel = cancel.clone();
        tokio::spawn(async move { gate.exec(call, &cancel).await })
    };
    match rx.recv().await {
        Some(andaime_proto::ControllerMsg::Exec { exec_id, sandbox, .. }) => {
            assert_eq!((exec_id.as_str(), sandbox), ("gate.T-001.merge", None));
        }
        other => panic!("expected the gate's exec, got {other:?}"),
    }
    cancel.cancel();
    assert!(matches!(running.await.unwrap(), Err(GateError::Stopped)));
}

#[tokio::test]
async fn a_revoked_workers_error_result_is_worker_gone_not_a_tool_error() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let image = crate::sandbox::DEFAULT_IMAGE.into();
    let sandbox = andaime_proto::SandboxCaps { ready: true, image, egress: true, ..Default::default() };
    let caps = andaime_proto::Capabilities { sandbox, tools: vec!["repo".into()], ..Default::default() };
    let mut rx = hub.attach(&worker, caps);
    let gate = HubExec::new(Arc::clone(&hub));
    let call = ExecCall {
        worker: worker.clone(),
        id: "gate.T-001.1.0.check0".into(),
        tool: "shell".into(),
        input: json!({"command": "cargo test"}),
        cwd: None,
        timeout: Duration::from_secs(60),
    };
    let running = tokio::spawn(async move { gate.exec(call, &CancellationToken::new()).await });
    match rx.recv().await {
        Some(andaime_proto::ControllerMsg::Exec { exec_id, .. }) => {
            assert_eq!(exec_id, "gate.T-001.1.0.check0");
        }
        other => panic!("expected the gate's exec, got {other:?}"),
    }
    assert!(hub.revoke(&worker).await.unwrap());
    let out = tokio::time::timeout(Duration::from_secs(5), running).await.expect("the gate stopped waiting").unwrap();
    assert!(matches!(out, Err(GateError::WorkerGone(_))), "a revoked worker's error result is WorkerGone: {out:?}");
}

/// With sandboxes on, what the gate runs in a checkout runs in that checkout's sandbox; the repo
/// tool works on it from outside, and a worker of an older build runs it as before.
#[tokio::test]
async fn a_check_runs_in_the_sandbox_of_its_checkout_on_workers_that_can() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let plan = sandbox_plan();
    let caps = |ready: bool, gate: bool| andaime_proto::Capabilities {
        sandbox: andaime_proto::SandboxCaps { ready, image: plan.image.clone(), gate, ..Default::default() },
        tools: vec!["repo".into(), "look".into()],
        ..Default::default()
    };
    let gate = Arc::new(HubExec::sandboxing(Arc::clone(&hub), plan.clone()));
    let checkout = "gate-attempts/demo/7.0.01abc";
    assert!(gate.sandboxed(&worker, checkout), "it is not back yet, and says nothing");
    let mut asked = 0;
    let mut sent = async |tool: &str, caps: andaime_proto::Capabilities| {
        asked += 1;
        let mut rx = hub.attach(&worker, caps);
        let call = ExecCall {
            worker: worker.clone(),
            id: format!("gate.T-001.7.0.step{asked}"),
            tool: tool.into(),
            input: json!({"command": "make check"}),
            cwd: Some(checkout.into()),
            timeout: Duration::from_secs(60),
        };
        let cancel = CancellationToken::new();
        let running = tokio::spawn({
            let (gate, cancel) = (Arc::clone(&gate), cancel.clone());
            async move { gate.exec(call, &cancel).await }
        });
        let got = match rx.recv().await {
            Some(andaime_proto::ControllerMsg::Exec { sandbox, .. }) => sandbox,
            other => panic!("expected the gate's exec, got {other:?}"),
        };
        cancel.cancel();
        assert!(matches!(running.await.unwrap(), Err(GateError::Stopped)));
        got
    };
    let own = sent("shell", caps(true, true)).await.expect("a check has a sandbox");
    assert_eq!((own.dir.as_str(), Some(own.name)), (checkout, andaime_proto::gate_sandbox_name(checkout)));
    assert!(sent("look", caps(true, true)).await.is_some());
    assert_eq!(sent("repo", caps(true, true)).await, None);
    assert!(gate.sandboxed(&worker, checkout) && gate.worker_info(&worker).unwrap().look);
    assert_eq!(sent("shell", caps(true, false)).await, None, "an older worker cannot");
    assert!(!gate.sandboxed(&worker, checkout));

    // A worker that should run them in sandboxes and cannot now is no gate worker.
    let _rx = hub.attach(&worker, caps(false, true));
    assert_eq!(gate.workers(), Vec::<String>::new());
    let _rx = hub.attach(&worker, caps(false, false));
    assert_eq!(gate.workers(), std::slice::from_ref(&worker));
}

/// Seen live: tests that began just after a restart of the controller, before the workers were back, ran for an
/// hour as the worker itself, and began anew at the next restart, for they were other calls then.
#[tokio::test]
async fn a_call_for_a_worker_that_is_not_back_yet_waits_with_its_sandbox() {
    let kit = crate::run::testkit::Kit::new().await;
    let settings = RunSettings { sandbox: Some(sandbox_plan()), ..(*kit.ctx.settings).clone() };
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let worker = crate::hub::testing::enroll_as(&ctx.store, "w-late").await;
    let link: Arc<dyn WorkerLink> = Arc::new(HubLink::of_run(&ctx));
    let caller = Caller { agent: "builder-01".into(), session: 1, role: andaime_agent::Role::Builder, task: None };
    let until = std::time::Instant::now() + Duration::from_secs(60);
    let exec = LinkExec::new(&ctx, &link, &caller, &worker, until);
    let checkout = "preflight/demo/T-1/abc-def";
    assert!(exec.sandboxed(&worker, checkout));
    let call = ExecCall {
        worker: worker.clone(),
        id: "builder-01.1.1.0.exam.A.1".into(),
        tool: "shell".into(),
        input: json!({"command": "sh test.sh"}),
        cwd: Some(checkout.into()),
        timeout: Duration::from_secs(30),
    };
    let cancel = CancellationToken::new();
    let asked = async {
        loop {
            if let Some(row) = ctx.store.exec(&call.id).await.unwrap() {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let row = tokio::select! {
        out = exec.exec(call.clone(), &cancel) => panic!("nobody is there to answer: {out:?}"),
        row = asked => row,
    };
    assert_eq!(row.sandbox.map(|s| s.dir), Some(checkout.to_owned()));
}

fn sandbox_plan() -> crate::sandbox::SandboxPlan {
    crate::sandbox::SandboxPlan {
        image: crate::sandbox::DEFAULT_IMAGE.into(),
        cpus: 2.0,
        memory_mb: 4096,
        pids: 512,
        profiles: crate::sandbox::NetProfile::built_in(),
        gate: crate::sandbox::GateSandbox::default(),
    }
}

/// A worker that starts draining while a round is in flight takes no more work: the gate
/// gives the call up at once and its round moves to another worker, instead of waiting for
/// the drain to end or the exec to time out.
#[tokio::test]
async fn a_call_on_a_draining_worker_is_given_up_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let image = crate::sandbox::DEFAULT_IMAGE.into();
    let sandbox = andaime_proto::SandboxCaps { ready: true, image, egress: true, ..Default::default() };
    let caps = andaime_proto::Capabilities { sandbox, tools: vec!["repo".into()], ..Default::default() };
    let _rx = hub.attach(&worker, caps);
    let gate = HubExec::new(Arc::clone(&hub));
    hub.drain(&worker, true).await.unwrap();
    let call = ExecCall {
        worker,
        id: "gate.T-001.1.merge".into(),
        tool: "repo".into(),
        input: json!({"action": "merge", "dir": "gate/demo"}),
        cwd: None,
        timeout: Duration::from_secs(60),
    };
    let out = gate.exec(call, &CancellationToken::new()).await;
    assert!(matches!(out, Err(GateError::WorkerGone(_))), "{out:?}");
}

/// A worker with too much to do says nothing for a minute or two and comes back with all it ran:
/// a check of many minutes is not begun again for that. One that stays away is given up.
#[tokio::test]
async fn a_call_on_a_worker_that_went_silent_is_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let caps = andaime_proto::Capabilities { tools: vec!["repo".into()], ..Default::default() };
    let gate = Arc::new(HubExec::new(Arc::clone(&hub)));
    let call = |id: &str| {
        let call = ExecCall {
            worker: worker.clone(),
            id: id.into(),
            tool: "shell".into(),
            input: json!({"command": "make check"}),
            cwd: None,
            timeout: Duration::from_secs(900),
        };
        let gate = Arc::clone(&gate);
        tokio::spawn(async move { gate.exec(call, &CancellationToken::new()).await })
    };
    let mut rx = hub.attach(&worker, caps.clone());
    let running = call("gate.T-001.1.0.check0");
    assert!(matches!(rx.recv().await, Some(andaime_proto::ControllerMsg::Exec { .. })));

    let falls_silent = |secs: u64| {
        hub.hears_nothing(secs);
        assert!(hub.live_workers().is_empty() && gate.workers().is_empty(), "nothing new goes there");
    };
    falls_silent(36);
    // What is asked of it meanwhile goes out when it is back.
    let next = call("gate.T-001.1.0.check1");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!running.is_finished() && !next.is_finished() && gate.away(&worker));
    let mut rx = hub.attach(&worker, caps.clone());
    match rx.recv().await {
        Some(andaime_proto::ControllerMsg::Exec { exec_id, .. }) => assert_eq!(exec_id, "gate.T-001.1.0.check1"),
        other => panic!("expected the second check, got {other:?}"),
    }
    for id in ["gate.T-001.1.0.check0", "gate.T-001.1.0.check1"] {
        hub.answered(&worker, id, ToolOutput::ok("ok")).await;
    }
    assert_eq!(running.await.unwrap().unwrap().content, "ok");
    assert_eq!(next.await.unwrap().unwrap().content, "ok");

    // It stays away, or is told to go: the round moves to another worker.
    let lost = call("gate.T-001.1.1.check0");
    assert!(rx.recv().await.is_some());
    falls_silent(36);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!lost.is_finished() && gate.away(&worker));
    hub.hears_nothing(300);
    let out = tokio::time::timeout(Duration::from_secs(30), lost).await.expect("not waited for for ever");
    assert!(matches!(out.unwrap(), Err(GateError::WorkerGone(_))));
    let _rx = hub.attach(&worker, caps);
    falls_silent(36);
    assert!(gate.away(&worker));
    hub.drain(&worker, true).await.unwrap();
    assert!(!gate.away(&worker));
}

#[tokio::test]
async fn worker_info_maps_capabilities_and_attaches_to_hub_exec() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, worker) = crate::hub::testing::hub_with_worker(dir.path()).await;
    let caps = andaime_proto::Capabilities {
        boot_id: "0123456789abcdef0123456789abcdef".into(),
        shell_env_digest: "0123456789abcdef".into(),
        checkout_commit: true,
        verify_checkout: true,
        gate_cleanup: true,
        os: "linux".into(),
        arch: "x86_64".into(),
        cpus: 8,
        memory_mb: 16_384,
        slots: 4,
        labels: vec!["heavy".into()],
        tools: vec!["repo".into()],
        ..Default::default()
    };
    let _rx = hub.attach(&worker, caps.clone());
    let gate = HubExec::new(Arc::clone(&hub));
    let info = gate.worker_info(&worker).expect("the connected worker has info");
    assert_eq!(
        info,
        GateWorker {
            id: worker.clone(),
            boot_id: caps.boot_id.clone(),
            os: caps.os.clone(),
            arch: caps.arch.clone(),
            shell_env_digest: caps.shell_env_digest.clone(),
            image: caps.sandbox.image.clone(),
            cpus: 8,
            memory_mb: 16_384,
            slots: 4,
            running: 0,
            labels: vec!["heavy".into()],
            checkout_commit: true,
            verify_checkout: true,
            gate_cleanup: true,
            task_cleanup: false,
            look: false,
            pressure: 0,
            strained: false,
            short_of_disk: false,
            leaves: false,
        }
    );
    assert_eq!(gate.worker_info("w-99"), None);
    assert!(gate.supports_cleanup(&worker));
}

/// The worker never cleans a path it does not know as a gate checkout: that answer is final. A
/// fault of the moment is an error, and the clean-up is tried again.
#[test]
fn a_path_the_worker_refuses_to_clean_is_told_from_a_fault() {
    let answer = |why: &str| super::exec::final_clean_answer(why);
    let refused = answer("Error: `gate-odd/demo/1` is not a gate checkout path Andaime cleans");
    assert!(matches!(&refused, Some(CleanOutcome::Refused(why)) if why.contains("gate-odd/demo/1")), "{refused:?}");
    let old = answer("Error: bad repo input: unknown variant `clean_gate`");
    assert_eq!(old, Some(CleanOutcome::Unsupported), "an older worker may be updated: its rows stay");
    assert_eq!(answer("Error: could not remove gate-attempts/demo/1: the disk is read-only"), None);
}

fn shell_out(content: &str, meta: Value, is_error: bool) -> ToolOutput {
    let out = if is_error { ToolOutput::error(content) } else { ToolOutput::ok(content) };
    out.with_metadata(meta)
}

#[test]
fn checks_are_judged_by_exit_code_and_timeout() {
    assert_eq!(judge(&shell_out("ok\n[exit code: 0]", json!({"exit_code": 0}), false)), Ran::Passed);
    let failed = judge(&shell_out("boom\n[exit code: 2]", json!({"exit_code": 2}), false));
    assert_eq!(failed, Ran::Failed("boom\n[exit code: 2]".into()));
    let timed_out = judge(&shell_out("slow", json!({"exit_code": null, "timed_out": true}), true));
    assert!(matches!(timed_out, Ran::Failed(_)));
    let killed = judge(&shell_out("x", json!({"exit_code": null, "signal": 9}), false));
    assert!(matches!(killed, Ran::Failed(_)));
    let ran_out =
        "FAIL: build\n[the worker's memory ran out, with all that runs there, and 2 of its processes were killed.]";
    let of = |code: i32| judge(&shell_out(ran_out, json!({"exit_code": code}), false));
    assert!(matches!(of(1), Ran::Broken(_)) && of(0) == Ran::Passed, "its neighbours were at fault");
    let broken = judge(&ToolOutput::error("Error: the working directory gate/x does not exist."));
    assert_eq!(broken, Ran::Broken("Error: the working directory gate/x does not exist.".into()));
}

#[test]
fn broken_checks_from_a_lost_checkout_are_worker_faults() {
    assert!(super::attempt::broken_check_is_lost_checkout("Error: the working directory gate/x does not exist."));
    assert!(super::attempt::broken_check_is_lost_checkout("`agents/a/T-1` is not a checkout on this worker"));
    assert!(!super::attempt::broken_check_is_lost_checkout("Error: the check could not be run: no such toolchain"));
}

#[test]
fn a_done_test_passes_only_when_it_ran_tests_and_none_failed() {
    let ok = |log: &str| shell_out(log, json!({"exit_code": 0}), false);
    let five = TestCounts { passed: 5, failed: 0 };
    assert_eq!(judge_done_test(&ok("5 passed"), Some(five)), Ran::Passed);
    assert_eq!(judge_done_test(&ok("no runner summary"), None), Ran::Passed, "no counts: the exit code decides");
    let none = judge_done_test(&ok("0 passed; 12 filtered out"), Some(TestCounts::default()));
    assert!(matches!(&none, Ran::Failed(log) if log.contains("ran no test")), "{none:?}");
    let failed = judge_done_test(&ok("3 passed; 1 failed"), Some(TestCounts { passed: 3, failed: 1 }));
    assert!(matches!(&failed, Ran::Failed(log) if log.contains("1 test(s) failed")), "{failed:?}");
    let exit = judge_done_test(&shell_out("boom", json!({"exit_code": 1}), false), Some(five));
    assert_eq!(exit, Ran::Failed("boom".into()));
}

#[test]
fn fingerprints_are_stable_and_follow_the_command() {
    assert_eq!(fingerprint(""), "cbf29ce484222325");
    assert_eq!(fingerprint("a"), "af63dc4c8601ec8c", "FNV-1a, the same in every build");
    assert_ne!(fingerprint("cargo build"), fingerprint("cargo build --locked"));
    let id = format!("gate.T-001.12.3.check0-{}", fingerprint("cargo build"));
    assert!(andaime_store::valid_exec_id(&id), "{id}");
}

#[test]
fn queued_entries_go_by_priority_then_what_they_unblock_then_age() {
    let task = |id: &str, state: TaskState, priority: &str, files: &[&str]| TaskRow {
        id: id.into(),
        run_id: 1,
        seq: 1,
        cluster: "build".into(),
        title: String::new(),
        kind: "build".into(),
        priority: priority.into(),
        state,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: andaime_store::TaskData { files: files.iter().map(|f| (*f).to_owned()).collect(), ..Default::default() },
    };
    let entry = |id: i64, task_id: &str, state: GateState| GateRow {
        id,
        run_id: 1,
        task_id: task_id.into(),
        entered_at: 0,
        started_at: None,
        done_at: None,
        state,
        checks: Vec::new(),
        reason: String::new(),
        commit_sha: None,
        checks_commit_sha: None,
        checks_tree_sha: None,
    };
    let tasks = vec![
        task("T-001", TaskState::Gate, "normal", &["docs/a.md"]),
        task("T-002", TaskState::Gate, "normal", &["docs/guides/README.md"]),
        task("T-003", TaskState::Gate, "path", &["src/x.rs"]),
        task("T-004", TaskState::Ready, "normal", &["docs/guides/README.md"]),
        task("T-005", TaskState::Ready, "normal", &["docs/guides/README.md"]),
    ];
    assert_eq!(blocked_ready(&tasks[1], &tasks, andaime_store::LeasePolicy::Legacy), 2, "T-002 blocks two ready tasks");
    assert_eq!(blocked_ready(&tasks[0], &tasks, andaime_store::LeasePolicy::Legacy), 0);
    let rows = vec![
        entry(1, "T-001", GateState::Queued),
        entry(2, "T-002", GateState::Queued),
        entry(3, "T-003", GateState::Queued),
    ];
    assert_eq!(
        choose_next(rows.clone(), &tasks, andaime_store::LeasePolicy::Legacy).map(|g| g.id),
        Some(3),
        "priority first"
    );
    // With the path entry gone, T-002 goes before T-001: it blocks more ready work though newer.
    let normal = vec![entry(1, "T-001", GateState::Queued), entry(2, "T-002", GateState::Queued)];
    assert_eq!(choose_next(normal.clone(), &tasks, andaime_store::LeasePolicy::Legacy).map(|g| g.id), Some(2));
    // A checking entry from before a restart goes first, whatever its priority or age.
    let checking = vec![entry(1, "T-001", GateState::Checking), entry(3, "T-003", GateState::Queued)];
    assert_eq!(choose_next(checking, &tasks, andaime_store::LeasePolicy::Legacy).map(|g| g.id), Some(1));
    // What builds on work that is not on main yet comes after it, whatever its priority.
    let mut stacked = tasks.clone();
    stacked[2].data.builds_on = Some("T-001".into());
    let next = |rows: Vec<GateRow>, tasks: &[TaskRow]| {
        choose_next(rows, tasks, andaime_store::LeasePolicy::Legacy).map(|g| g.id)
    };
    assert_eq!(next(vec![rows[0].clone(), rows[2].clone()], &stacked), Some(1));
    assert_eq!(next(vec![rows[2].clone()], &stacked), None, "T-001 is still on its way");
    assert_eq!(next(vec![rows[2].clone()], &stacked[1..]), Some(3), "T-001 is not open any more");
    // Equal blocking and priority falls back to the oldest entry.
    let ties = vec![entry(4, "T-002", GateState::Queued), entry(5, "T-002", GateState::Queued)];
    assert_eq!(choose_next(ties, &tasks, andaime_store::LeasePolicy::Legacy).map(|g| g.id), Some(4));
}

#[test]
fn blocked_ready_counts_only_hard_blocked_ready_work() {
    let task =
        |id: &str, state: TaskState, files: &[&str], mode: andaime_store::LeaseMode, exclusive: &[&str]| TaskRow {
            id: id.into(),
            run_id: 1,
            seq: 1,
            cluster: "build".into(),
            title: id.into(),
            kind: "build".into(),
            priority: "normal".into(),
            state,
            owner: None,
            updated_at: 0,
            deps: Vec::new(),
            data: andaime_store::TaskData {
                files: files.iter().map(|f| (*f).to_owned()).collect(),
                exclusive: exclusive.iter().map(|f| (*f).to_owned()).collect(),
                lease_mode: mode,
                ..Default::default()
            },
        };
    let holder = task("T-001", TaskState::Gate, &["src/**"], andaime_store::LeaseMode::Optimistic, &[]);
    let optimistic = task("T-002", TaskState::Ready, &["src/a.rs"], andaime_store::LeaseMode::Optimistic, &[]);
    let serial = task("T-003", TaskState::Ready, &["src/b.rs"], andaime_store::LeaseMode::Serial, &[]);
    let tasks = vec![holder.clone(), optimistic.clone(), serial];
    assert_eq!(
        blocked_ready(&holder, &tasks, andaime_store::LeasePolicy::Optimistic),
        1,
        "only the serial waiter is hard-blocked"
    );
    assert_eq!(
        blocked_ready(&holder, &[holder.clone(), optimistic.clone()], andaime_store::LeasePolicy::Optimistic),
        0
    );
    assert_eq!(
        blocked_ready(&holder, &tasks, andaime_store::LeasePolicy::Legacy),
        2,
        "legacy treats both as hard-blocked"
    );

    let mut resource_holder =
        task("T-004", TaskState::Gate, &["docs/**"], andaime_store::LeaseMode::Optimistic, &["resource:db"]);
    let db_writer =
        task("T-005", TaskState::Ready, &["src/b.rs"], andaime_store::LeaseMode::Optimistic, &["resource:db"]);
    let path_writer = task("T-006", TaskState::Ready, &["src/c.rs"], andaime_store::LeaseMode::Optimistic, &[]);
    let tasks = vec![resource_holder.clone(), db_writer, path_writer];
    assert_eq!(
        blocked_ready(&resource_holder, &tasks, andaime_store::LeasePolicy::Optimistic),
        1,
        "exclusive resource blocks its writers"
    );
    resource_holder.data.exclusive.clear();
    assert_eq!(blocked_ready(&resource_holder, &tasks, andaime_store::LeasePolicy::Optimistic), 0);
}

#[test]
fn gate_branches_are_valid_and_never_the_same_twice() {
    let row = |id: &str| TaskRow {
        id: id.into(),
        run_id: 1,
        seq: 1,
        cluster: "build".into(),
        title: String::new(),
        kind: "build".into(),
        priority: "normal".into(),
        state: andaime_store::TaskState::Gate,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: andaime_store::TaskData::default(),
    };
    let entry = GateRow {
        id: 12,
        run_id: 1,
        task_id: "T-001".into(),
        entered_at: 0,
        started_at: None,
        done_at: None,
        state: GateState::Checking,
        checks: Vec::new(),
        reason: String::new(),
        commit_sha: None,
        checks_commit_sha: None,
        checks_tree_sha: None,
    };
    let a = gate_branch(&row("T-001"), &entry, 3);
    let b = gate_branch(&row("T-001"), &entry, 3);
    assert!(a.starts_with("gate/T-001.12.3.") && crate::git::valid_branch(&a), "{a}");
    assert_ne!(a, b);
}

#[test]
fn the_log_keeps_its_end() {
    let log = format!("{}é\nthe last line", "x".repeat(10_000));
    let t = tail(&log, 20);
    assert!(t.starts_with("[…]\n") && t.ends_with("the last line"));
    assert!(t.len() <= 20 + "[…]\n".len());
    assert_eq!(tail("short\n", 20), "short");
}

#[test]
fn shell_timeouts_are_bounded() {
    let (input, timeout) = shell("cargo test", 0);
    assert_eq!(input, json!({"command": "cargo test", "timeout_secs": 1}));
    assert_eq!(timeout, Duration::from_secs(31));
    assert_eq!(shell("x", 99_999).0["timeout_secs"], 3600);
}

// ---- concurrency of the audit lens and the project's done-test -------------------------------

use crate::git::Repos;
use crate::hub::Hub;
use crate::run::{Check, ModelRole, Models, RunSettings, Spend, Unavailable};
use andaime_agent::{Breaker, BreakerConfig, LadderConfig, ModelRoute, Routes, Scheduler};
use andaime_core::{ChatRequest, FinishReason, StreamEvent, Usage, UsageRole};
use andaime_provider::{EventStream, Provider, ProviderError};
use andaime_store::{NewTask, Store, TaskData, TaskState};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

fn test_git(dir: &Path, home: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[derive(Clone)]
struct TestRepo {
    path: PathBuf,
    home: PathBuf,
}

impl TestRepo {
    fn rev(&self, r: &str) -> String {
        test_git(&self.path, &self.home, &["rev-parse", r])
    }

    fn commit_on(&self, branch: &str, parent: &str, message: &str) -> String {
        let tree = self.rev(&format!("{parent}^{{tree}}"));
        let c = test_git(&self.path, &self.home, &["commit-tree", &tree, "-p", parent, "-m", message]);
        test_git(&self.path, &self.home, &["update-ref", &format!("refs/heads/{branch}"), &c]);
        c
    }

    fn merge(&self, branch: &str, gate_branch: &str) -> (String, String) {
        let main = self.rev("refs/heads/main");
        let task = self.rev(&format!("refs/heads/{branch}"));
        let tree = self.rev(&format!("{task}^{{tree}}"));
        let c = test_git(&self.path, &self.home, &["commit-tree", &tree, "-p", &main, "-p", &task, "-m", "merge"]);
        test_git(&self.path, &self.home, &["update-ref", &format!("refs/heads/{gate_branch}"), &c]);
        (main, c)
    }
}

/// A worker whose project done-test or configured check waits until the audit lens has started
/// its session.
struct OverlapFake {
    repo: TestRepo,
    audit_started: Arc<Notify>,
    project_ran: AtomicBool,
    project_saw_audit: AtomicBool,
    check_ran: AtomicBool,
    check_saw_audit: AtomicBool,
}

#[async_trait]
impl GateExec for OverlapFake {
    fn workers(&self) -> Vec<String> {
        vec!["w-01".into()]
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        if cancel.is_cancelled() {
            return Err(GateError::Stopped);
        }
        let action = call.input.get("action").and_then(Value::as_str).unwrap_or_default();
        let out = match (call.tool.as_str(), action) {
            ("repo", "merge") => {
                let branch = call.input["branch"].as_str().unwrap();
                let gate_branch = call.input["gate_branch"].as_str().unwrap();
                let (base, commit) = self.repo.merge(branch, gate_branch);
                ToolOutput::ok(json!({"merged": true, "base": base, "commit": commit, "conflicts": []}).to_string())
            }
            ("repo", "diff") => ToolOutput::ok(
                json!({"files": ["app.py"], "stat": "app.py | 1 +", "patch": "+b", "truncated": false}).to_string(),
            ),
            ("shell", _) => {
                let command = call.input["command"].as_str().unwrap_or_default();
                match command {
                    "cargo test" => {
                        let log = "test result: ok. 5 passed; 0 failed; finished in 0.01s\n[exit code: 0]";
                        ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
                    }
                    "pytest -q" => {
                        self.project_ran.store(true, Ordering::SeqCst);
                        let overlapped =
                            tokio::time::timeout(Duration::from_secs(5), self.audit_started.notified()).await.is_ok();
                        self.project_saw_audit.store(overlapped, Ordering::SeqCst);
                        assert!(overlapped, "the project done-test waited for an audit that never started");
                        let log = "5 passed in 0.01s\n[exit code: 0]";
                        ToolOutput::ok(log).with_metadata(json!({"exit_code": 0}))
                    }
                    "cargo build" => {
                        self.check_ran.store(true, Ordering::SeqCst);
                        let overlapped =
                            tokio::time::timeout(Duration::from_secs(5), self.audit_started.notified()).await.is_ok();
                        self.check_saw_audit.store(overlapped, Ordering::SeqCst);
                        assert!(overlapped, "the configured check waited for an audit that never started");
                        ToolOutput::ok("build ok\n[exit code: 0]").with_metadata(json!({"exit_code": 0}))
                    }
                    "pwd" => {
                        let cwd = call.cwd.as_deref().unwrap_or_default();
                        ToolOutput::ok(format!("/work/{cwd}\n"))
                    }
                    other => return Err(GateError::Worker(format!("unexpected shell command `{other}`"))),
                }
            }
            ("read", _) => ToolOutput::ok("print('a')"),
            other => return Err(GateError::Worker(format!("unexpected call {other:?}"))),
        };
        Ok(out)
    }
}

struct AuditProvider {
    audit_started: Arc<Notify>,
}

#[async_trait]
impl Provider for AuditProvider {
    fn id(&self) -> &str {
        "bulk"
    }

    async fn stream(&self, _req: ChatRequest, _cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.audit_started.notify_one();
        let events = vec![
            Ok(StreamEvent::ToolCallStart { index: 0, id: "c1".into(), name: "verdict".into() }),
            Ok(StreamEvent::ToolCallArgsDelta { index: 0, delta: json!({"decision": "approve"}).to_string() }),
            Ok(StreamEvent::Usage { usage: Usage { input_tokens: 10, output_tokens: 1, ..Usage::default() } }),
            Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

struct AuditModels {
    routes: Routes,
}

impl Models for AuditModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        assert_eq!(role, ModelRole::Audit);
        Ok(self.routes.clone())
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

/// A run of project `demo` on a repository with one commit, in `dir`, and no model.
pub(super) async fn test_run(dir: &Path, settings: RunSettings) -> RunCtx {
    let (home, src) = (dir.join("home"), dir.join("src"));
    for d in [&home, &src] {
        std::fs::create_dir_all(d).unwrap();
    }
    test_git(&src, &home, &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('a')\n").unwrap();
    test_git(&src, &home, &["add", "."]);
    test_git(&src, &home, &["commit", "--quiet", "-m", "first"]);
    let repos = Arc::new(Repos::new(dir).unwrap());
    repos.init("demo").await.unwrap();
    repos.import("demo", &src).await.unwrap();
    let store = Store::open(&dir.join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    RunCtx {
        store,
        hub,
        repos,
        models: Arc::new(NoModels),
        settings: Arc::new(settings),
        run_id,
        names: crate::run::names::Names::default(),
        events: broadcast::channel(256).0,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    }
}

struct NoModels;

impl Models for NoModels {
    fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
        Err(Unavailable::NotConfigured(role))
    }

    fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}

    fn spend(&self) -> Vec<Spend> {
        Vec::new()
    }
}

pub(super) fn test_settings() -> RunSettings {
    RunSettings {
        project: "demo".into(),
        goal: "a demo".into(),
        standards: None,
        pages: crate::run::pages::Pages::default(),
        done_test: Some("pytest -q".into()),
        checks: Vec::<Check>::new(),
        clusters: Vec::new(),
        exclude_workers: Vec::new(),
        max_send_backs: 3,
        lease_policy: andaime_store::LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate: crate::run::GateSettings::default(),
        pool: crate::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        flow: crate::run::FlowSettings::default(),
    }
}

#[test]
fn send_back_hold_limits_are_separated_only_when_optimistic_or_configured() {
    let data = |send: u32, conflicts: u32| TaskData {
        send_backs: send,
        conflict_send_backs: conflicts,
        ..TaskData::default()
    };
    // Legacy default (max_conflict_send_backs = 0): every send-back counts alike.
    let legacy = test_settings();
    assert!(!super::send_back_holds(&legacy, &data(2, 2)));
    assert!(super::send_back_holds(&legacy, &data(3, 2)), "2 conflicts + 1 check still holds at 3 under legacy");
    assert!(super::send_back_holds(&legacy, &data(3, 0)));
    // Optimistic policy with the default conflict limit = max_send_backs: pure histories hold at
    // the same count, mixed histories hold later (each cause at its own limit).
    let mut optimistic = test_settings();
    optimistic.lease_policy = andaime_store::LeasePolicy::Optimistic;
    assert!(!super::send_back_holds(&optimistic, &data(3, 2)));
    assert!(super::send_back_holds(&optimistic, &data(3, 3)), "3 conflicts hold at 3");
    assert!(super::send_back_holds(&optimistic, &data(5, 2)), "3 non-conflict send-backs hold at 3");
    assert!(!super::send_back_holds(&optimistic, &data(3, 1)), "2 others + 1 conflict still below both limits");
    // An explicit conflict limit separates even under the legacy policy.
    let mut explicit = test_settings();
    explicit.max_conflict_send_backs = 2;
    assert!(!super::send_back_holds(&explicit, &data(2, 1)));
    assert!(super::send_back_holds(&explicit, &data(2, 2)), "conflicts hold at their own limit 2");
    assert!(!super::send_back_holds(&explicit, &data(3, 1)), "non-conflict count is 2, below max_send_backs 3");
    assert!(super::send_back_holds(&explicit, &data(4, 2)), "3 non-conflict send-backs hold at 3");
}

/// The read-only audit lens starts while the project's done-test is still running on the
/// same merged commit instead of waiting for it to finish.
#[tokio::test]
async fn the_audit_overlaps_the_projects_done_test() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let src = dir.path().join("src");
    for d in [&home, &src] {
        std::fs::create_dir_all(d).unwrap();
    }
    test_git(&src, &home, &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('a')\n").unwrap();
    test_git(&src, &home, &["add", "."]);
    test_git(&src, &home, &["commit", "--quiet", "-m", "first"]);
    let repos = Arc::new(Repos::new(dir.path()).unwrap());
    let path = repos.init("demo").await.unwrap();
    let main = repos.import("demo", &src).await.unwrap();
    let repo = TestRepo { path, home };
    repo.commit_on("task/T-001", &main, "work");

    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    store
        .add_tasks(
            run_id,
            vec![NewTask {
                key: "a".into(),
                cluster: "build".into(),
                title: "task a".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData { done_test: "cargo test".into(), ..TaskData::default() },
            }],
        )
        .await
        .unwrap()
        .unwrap();
    let data = TaskData { branch: "task/T-001".into(), done_test: "cargo test".into(), ..TaskData::default() };
    assert!(store.claim_task("T-001", "builder-01", data).await.unwrap());
    store.gate_enter(run_id, "T-001").await.unwrap();

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let settings = test_settings();
    let (events, _) = broadcast::channel(256);
    let started = Arc::new(Notify::new());
    let provider: Arc<dyn Provider> = Arc::new(AuditProvider { audit_started: Arc::clone(&started) });
    let routes = Routes {
        main: ModelRoute {
            provider,
            model: "qwen".into(),
            scheduler: Scheduler::new("bulk", 4, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("bulk", BreakerConfig::default())),
            accepts_images: true,
            context_window: 100_000,
            max_tokens: 1000,
        },
        fallback: None,
        rescue: None,
        pool: Vec::new(),
    };
    let models: Arc<dyn Models> = Arc::new(AuditModels { routes });
    let ctx = RunCtx {
        store: store.clone(),
        hub,
        repos,
        models,
        settings: Arc::new(settings),
        run_id,
        names: crate::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Arc::new(OverlapFake {
        repo,
        audit_started: started,
        project_ran: AtomicBool::new(false),
        project_saw_audit: AtomicBool::new(false),
        check_ran: AtomicBool::new(false),
        check_saw_audit: AtomicBool::new(false),
    });
    let mut gate = Gate::new(ctx, Arc::clone(&fake) as Arc<dyn GateExec>);
    let step = tokio::time::timeout(Duration::from_secs(60), gate.step()).await.expect("the gate did not finish");
    assert_eq!(step.unwrap(), Step::Done);
    assert!(fake.project_ran.load(Ordering::SeqCst), "the project done-test ran");
    assert!(fake.project_saw_audit.load(Ordering::SeqCst), "the audit overlapped the project done-test");
    let task = store.task("T-001").await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged);
}

/// The read-only audit lens starts after the cheap task done-test passes and overlaps the
/// remaining configured checks (and the project's done-test) on the same merged commit.
#[tokio::test]
async fn the_audit_overlaps_configured_checks() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let src = dir.path().join("src");
    for d in [&home, &src] {
        std::fs::create_dir_all(d).unwrap();
    }
    test_git(&src, &home, &["init", "--quiet"]);
    std::fs::write(src.join("app.py"), "print('a')\n").unwrap();
    test_git(&src, &home, &["add", "."]);
    test_git(&src, &home, &["commit", "--quiet", "-m", "first"]);
    let repos = Arc::new(Repos::new(dir.path()).unwrap());
    let path = repos.init("demo").await.unwrap();
    let main = repos.import("demo", &src).await.unwrap();
    let repo = TestRepo { path, home };
    repo.commit_on("task/T-001", &main, "work");

    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run_id = store.current_run("demo").await.unwrap().id;
    store
        .add_tasks(
            run_id,
            vec![NewTask {
                key: "a".into(),
                cluster: "build".into(),
                title: "task a".into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: Vec::new(),
                data: TaskData { done_test: "cargo test".into(), ..TaskData::default() },
            }],
        )
        .await
        .unwrap()
        .unwrap();
    let data = TaskData { branch: "task/T-001".into(), done_test: "cargo test".into(), ..TaskData::default() };
    assert!(store.claim_task("T-001", "builder-01", data).await.unwrap());
    store.gate_enter(run_id, "T-001").await.unwrap();

    let shutdown = CancellationToken::new();
    let ca = Arc::new(andaime_pki::Ca::generate().unwrap());
    let hub = Hub::new(store.clone(), ca, Duration::from_secs(10), shutdown.clone());
    let mut settings = test_settings();
    settings.done_test = None;
    settings.checks =
        vec![Check { name: "build".into(), command: "cargo build".into(), timeout_secs: 600, ..Check::default() }];
    let (events, _) = broadcast::channel(256);
    let started = Arc::new(Notify::new());
    let provider: Arc<dyn Provider> = Arc::new(AuditProvider { audit_started: Arc::clone(&started) });
    let routes = Routes {
        main: ModelRoute {
            provider,
            model: "qwen".into(),
            scheduler: Scheduler::new("bulk", 4, Duration::from_secs(60)),
            breaker: Arc::new(Breaker::new("bulk", BreakerConfig::default())),
            accepts_images: true,
            context_window: 100_000,
            max_tokens: 1000,
        },
        fallback: None,
        rescue: None,
        pool: Vec::new(),
    };
    let models: Arc<dyn Models> = Arc::new(AuditModels { routes });
    let ctx = RunCtx {
        store: store.clone(),
        hub,
        repos,
        models,
        settings: Arc::new(settings),
        run_id,
        names: crate::run::names::Names::default(),
        events,
        shutdown,
        live: Arc::default(),
        known: Arc::default(),
    };
    let fake = Arc::new(OverlapFake {
        repo,
        audit_started: started,
        project_ran: AtomicBool::new(false),
        project_saw_audit: AtomicBool::new(false),
        check_ran: AtomicBool::new(false),
        check_saw_audit: AtomicBool::new(false),
    });
    let mut gate = Gate::new(ctx, Arc::clone(&fake) as Arc<dyn GateExec>);
    let step = tokio::time::timeout(Duration::from_secs(60), gate.step()).await.expect("the gate did not finish");
    assert_eq!(step.unwrap(), Step::Done);
    assert!(fake.check_ran.load(Ordering::SeqCst), "the configured check ran");
    assert!(
        fake.check_saw_audit.load(Ordering::SeqCst),
        "the configured check overlapped the audit on the merged tree"
    );
    let task = store.task("T-001").await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Merged);
}
