//! Lifecycle integration: delta/lane-aware admission, multi-target replacement lineage,
//! done-test validation/normalization, paused-task recovery, in-place amendment, and the flow
//! and dispatch treatment of repair-pending work.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use andaime_controller::run::dispatch::{analyze_blockers_with_limits, assign_with_limits};
use andaime_controller::run::flow::{FlowClusterConfig, FlowLimits, FlowSnapshot};
use andaime_controller::run::plan::{PlanKind, PlanRequest};
use andaime_store::{
    AdmissionPolicy, AgentOrigin, AgentRow, AgentState, AmendProblem, BatchOptions, FailureClass, LeasePolicy, NewTask,
    RecoveryAction, RecoveryLimits, Store, TaskAmend, TaskData, TaskProblem, TaskState, check_done_test,
};
use serde_json::json;
use std::collections::HashSet;

fn build_task(key: &str, done_test: &str, files: &[&str]) -> NewTask {
    NewTask {
        key: key.into(),
        cluster: "build".into(),
        title: format!("Task {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            description: format!("Do {key}."),
            done_test: done_test.into(),
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            ..TaskData::default()
        },
    }
}

fn policy(wip: u32, headroom: u32, repair: u32) -> AdmissionPolicy {
    AdmissionPolicy {
        gate_wip_limit: wip,
        ready_headroom: headroom,
        repair_headroom: repair,
        cluster_wip_per_agent: 0,
        cluster_agents: Vec::new(),
        lease_policy: LeasePolicy::Legacy,
        reject_born_blocked: false,
    }
}

#[tokio::test]
async fn lifecycle_admission_and_multi_target_replacement_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run = store.current_run("demo").await.unwrap().id;
    // Normal gate cap 2 + 1 = 3; repair lane adds 1.
    let adm = policy(2, 1, 1);
    let ids = store
        .add_tasks_with_admission(
            run,
            vec![
                build_task("a", "python3 -m unittest tests.test_a", &["src/a.py"]),
                build_task("b", "python3 -m unittest tests.test_b", &["src/b.py"]),
                build_task("c", "python3 -m unittest tests.test_c", &["src/c.py"]),
            ],
            BatchOptions::default(),
            Vec::new(),
            adm.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids, ["T-001", "T-002", "T-003"]);
    let refused = store
        .add_tasks_with_admission(
            run,
            vec![build_task("d", "python3 -m unittest tests.test_d", &["src/d.py"])],
            BatchOptions::default(),
            Vec::new(),
            adm.clone(),
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&refused, TaskProblem::Admission(m) if m.contains("gate WIP is full")), "{refused}");

    // Research-only and dependency-waiting batches are admitted while the gate is full.
    let mut research = build_task("r", "", &[]);
    research.kind = "research".into();
    research.data.done_test.clear();
    let mut waiting = build_task("w", "python3 -m unittest tests.test_w", &["src/w.py"]);
    waiting.deps = vec!["T-001".into(), "T-002".into()];
    let added = store
        .add_tasks_with_admission(run, vec![research, waiting], BatchOptions::default(), Vec::new(), adm.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(added, ["T-004", "T-005"]);
    assert_eq!(store.task("T-005").await.unwrap().unwrap().state, TaskState::Waiting);

    // Replacing two active-ish tasks (one paused, one ready) with two ready pieces is net-zero
    // and repoints the dependent to both pieces with lineage recorded on both sides.
    store.set_task_state("T-001", TaskState::Paused, None).await.unwrap();
    let pieces = store
        .add_tasks_with_admission(
            run,
            vec![
                build_task("a1", "python3 -m unittest tests.test_a1", &["src/a1.py"]),
                build_task("a2", "python3 -m unittest tests.test_a2", &["src/a2.py"]),
            ],
            BatchOptions::default(),
            vec!["T-001".into(), "T-002".into()],
            adm,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pieces, ["T-006", "T-007"]);
    for old in ["T-001", "T-002"] {
        let row = store.task(old).await.unwrap().unwrap();
        assert_eq!(row.state, TaskState::Replaced);
        assert_eq!(row.data.replaced_by, pieces);
    }
    let dependent = store.task("T-005").await.unwrap().unwrap();
    assert_eq!(dependent.deps, ["T-006", "T-007"]);
    assert_eq!(dependent.state, TaskState::Waiting);
    let piece = store.task("T-006").await.unwrap().unwrap();
    assert_eq!(piece.data.replaces, ["T-001", "T-002"]);
    assert_eq!(piece.data.lineage_root.as_deref(), Some("T-001"));
    assert_eq!(piece.data.reissue_depth, 1);
    // Split request remains structured through the channel encoding.
    let req = PlanRequest::parse(&PlanRequest::split("T-006", "split it").encode());
    assert_eq!(req.kind, PlanKind::Split { target: "T-006".into() });
    let reissue = PlanRequest::parse(&PlanRequest::reissue(&["T-005"], "repair it").encode());
    assert_eq!(reissue.kind, PlanKind::Reissue { targets: vec!["T-005".into()] });
    assert!(reissue.display_reason().contains("amend_task"));
}

#[tokio::test]
async fn lifecycle_failure_recovery_amend_and_failure_class_contract() {
    // Failure classification contract for gate integration: only task-code failures charge
    // send-back budgets; environment/baseline/infra/stale/audit faults do not.
    let cases = [
        ("environment_fault", "done-test could not start", FailureClass::Environment),
        ("task_code", "assertion failed", FailureClass::TaskCode),
        ("done_test_failed", "bash: line 1: python: command not found", FailureClass::Environment),
        ("done_test_failed", "/usr/bin/python3: No module named pytest", FailureClass::Environment),
        ("check_failed", "ci: baseline red on main at abc123", FailureClass::BaselineRedMain),
        ("conflict", "merge conflict in src/a.py", FailureClass::Conflict),
        ("superseded", "main moved while the attempt was ready", FailureClass::StaleBase),
        ("audit", "audit ended without a verdict after timeout", FailureClass::AuditNoVerdict),
        ("worker_failed", "worker w-02 lost the checkout", FailureClass::WorkerInfra),
        ("done_test_failed", "assertion failed: expected 2, got 1", FailureClass::TaskCode),
    ];
    for (cause, reason, want) in cases {
        assert_eq!(FailureClass::classify(cause, reason), want, "{cause}: {reason}");
    }
    assert!(FailureClass::TaskCode.charges_send_back());
    assert!(FailureClass::Conflict.charges_send_back());
    for class in [
        FailureClass::Environment,
        FailureClass::BaselineRedMain,
        FailureClass::WorkerInfra,
        FailureClass::StaleBase,
        FailureClass::AuditNoVerdict,
        FailureClass::Unknown,
    ] {
        assert!(!class.charges_send_back(), "{class:?} must not charge the task budget");
    }
    assert_eq!(check_done_test("build", "python -m unittest tests.test_a").command, "python3 -m unittest tests.test_a");
    assert!(check_done_test("build", "pytest tests/test_a.py").problems.is_empty(), "pytest is installed on workers");
    assert!(!check_done_test("build", "true").problems.is_empty());

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
    let run = store.current_run("demo").await.unwrap().id;
    let mut first = build_task("a", "python -m unittest tests.test_a", &["src/a.py", "tests/test_a.py"]);
    first.data.files.clear();
    first.data.files = vec!["src/a.py".into()];
    let mut second = build_task("b", "python3 -m unittest tests.test_b", &["src/b.py"]);
    second.deps = vec!["a".into()];
    let ids = store.add_tasks(run, vec![first, second]).await.unwrap().unwrap();
    assert_eq!(ids, ["T-001", "T-002"]);

    // Environment failure pauses the task; recovery normalizes and requeues it in place.
    let failure = store
        .mark_task_failure(
            run,
            "T-001",
            "done_test_failed",
            "bash: line 1: python: command not found",
            10,
            Some(3),
            true,
            None,
        )
        .await
        .unwrap()
        .expect("failure recorded");
    assert_eq!(failure.class, FailureClass::Environment);
    assert_eq!(store.task("T-001").await.unwrap().unwrap().state, TaskState::Paused);
    let limits = RecoveryLimits { max_reissues_per_lineage: 2, paused_retry_after_ms: 0 };
    let actions = store.recover_paused_tasks(run, &limits, 20, LeasePolicy::Legacy).await.unwrap();
    assert!(
        matches!(actions.as_slice(), [RecoveryAction::Normalized { task, to, .. }] if task == "T-001" && to == "python3 -m unittest tests.test_a"),
        "{actions:?}"
    );
    let recovered = store.task("T-001").await.unwrap().unwrap();
    assert_eq!(recovered.state, TaskState::Ready);
    assert_eq!(recovered.data.auto_reissues, 1);

    // A paused task with a bad packet (always-true command) asks for repair instead of looping;
    // in-place amendment repairs it and unblocks dependents once it merges.
    let mut bad = build_task("bad", "true", &["src/bad.py"]);
    bad.title = "Bad packet".into();
    let bad_id = store.add_tasks(run, vec![bad]).await.unwrap().unwrap().remove(0);
    store
        .mark_task_failure(run, &bad_id, "done_test_failed", "No module named pytest", 30, None, true, None)
        .await
        .unwrap();
    let actions = store.recover_paused_tasks(run, &limits, 40, LeasePolicy::Legacy).await.unwrap();
    assert!(
        actions.iter().any(|a| matches!(a, RecoveryAction::NeedsRepair { task, class: FailureClass::Environment, .. } if task == &bad_id)),
        "{actions:?}"
    );
    let amended = store
        .amend_task(
            run,
            &bad_id,
            None,
            &TaskAmend {
                done_test: Some("python3 -m unittest tests.test_bad".into()),
                requeue: true,
                ..TaskAmend::default()
            },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(amended.state, TaskState::Ready);
    assert_eq!(amended.data.done_test, "python3 -m unittest tests.test_bad");
    assert!(amended.data.last_failure.is_none());
    let stale = store
        .amend_task(
            run,
            &bad_id,
            Some(99),
            &TaskAmend { description: Some("stale".into()), ..TaskAmend::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(stale, AmendProblem::StaleRev { .. }), "{stale:?}");

    // Merging the repaired task frees its dependent; tightening a ready task's deps to an open
    // task moves it to Waiting in place.
    store.set_task_state(&recovered.id, TaskState::Merged, None).await.unwrap();
    assert_eq!(store.task("T-002").await.unwrap().unwrap().state, TaskState::Ready);
    let waited = store
        .amend_task(
            run,
            &bad_id,
            None,
            &TaskAmend { deps: Some(vec!["T-002".into()]), ..TaskAmend::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(waited.state, TaskState::Waiting);
    assert_eq!(waited.deps, ["T-002"]);
}

#[test]
fn lifecycle_flow_and_dispatch_respect_repair_pending_and_research() {
    let task = |id: &str, state: TaskState, kind: &str, cluster: &str, files: &[&str]| {
        let mut data = TaskData {
            description: "x".into(),
            done_test: if kind == "build" { "python3 -m unittest tests.test_x".into() } else { String::new() },
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            ..TaskData::default()
        };
        if id == "T-003" {
            data.repair_pending = true;
        }
        andaime_store::TaskRow {
            id: id.into(),
            run_id: 1,
            seq: 1,
            cluster: cluster.into(),
            title: id.into(),
            kind: kind.into(),
            priority: "normal".into(),
            state,
            owner: None,
            updated_at: 0,
            deps: Vec::new(),
            data,
        }
    };
    let agents = vec![
        AgentRow {
            id: "builder-01".into(),
            run_id: 1,
            cluster: "build".into(),
            role: "builder".into(),
            state: AgentState::Idle,
            updated_at: 0,
            worker_id: Some("w-1".into()),
            task_id: None,
            doing: String::new(),
            turns: 0,
            session: 0,
            paused_reason: String::new(),
            data: json!({}),
            origin: AgentOrigin::Configured,
        },
        AgentRow {
            id: "builder-02".into(),
            run_id: 1,
            cluster: "build".into(),
            role: "builder".into(),
            state: AgentState::Idle,
            updated_at: 0,
            worker_id: Some("w-1".into()),
            task_id: None,
            doing: String::new(),
            turns: 0,
            session: 0,
            paused_reason: String::new(),
            data: json!({}),
            origin: AgentOrigin::Configured,
        },
        AgentRow {
            id: "research-01".into(),
            run_id: 1,
            cluster: "research".into(),
            role: "researcher".into(),
            state: AgentState::Idle,
            updated_at: 0,
            worker_id: Some("w-1".into()),
            task_id: None,
            doing: String::new(),
            turns: 0,
            session: 0,
            paused_reason: String::new(),
            data: json!({}),
            origin: AgentOrigin::Configured,
        },
    ];
    let tasks = vec![
        task("T-001", TaskState::Ready, "build", "build", &["src/a.py"]),
        task("T-002", TaskState::Ready, "research", "research", &[]),
        task("T-003", TaskState::Ready, "build", "build", &["src/b.py"]),
    ];
    let configured = vec![
        FlowClusterConfig { id: "build".into(), role: "builder".into(), agents: 2 },
        FlowClusterConfig { id: "research".into(), role: "researcher".into(), agents: 1 },
    ];
    let limits = FlowLimits::default();
    let snapshot = FlowSnapshot::snapshot(
        &tasks,
        &agents,
        &HashSet::new(),
        &HashSet::new(),
        LeasePolicy::Legacy,
        &limits,
        &[],
        &configured,
        1_000_000,
    );
    assert_eq!(snapshot.clusters["build"].repair_pending, 1);
    assert_eq!(snapshot.clusters["build"].runnable, 1);
    assert_eq!(snapshot.clusters["research"].runnable, 1);
    let online: HashSet<String> = ["w-1".to_owned()].into_iter().collect();
    let picks =
        assign_with_limits(&tasks, &agents, &online, &HashSet::new(), &HashSet::new(), LeasePolicy::Legacy, &limits);
    let picked: Vec<&str> = picks.iter().map(|p| p.task.as_str()).collect();
    assert_eq!(picked, ["T-001", "T-002"], "repair-pending build task is skipped, research is not");
    let summary = analyze_blockers_with_limits(
        &tasks,
        &agents,
        &online,
        &HashSet::new(),
        &HashSet::new(),
        LeasePolicy::Legacy,
        &limits,
    );
    assert_eq!(summary.repair_pending, 1);
    assert_eq!(summary.runnable, 2);
    assert!(summary.compact().contains("repair pending 1"), "{}", summary.compact());
    assert_eq!(limits.repair_headroom(), 2);
    assert_eq!(PlanRequest::reissue(&["T-001"], "fix").replace_targets(), vec!["T-001".to_owned()]);
}
