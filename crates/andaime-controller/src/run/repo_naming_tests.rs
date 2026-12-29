use super::*;
use crate::run::{Check, RunSettings};
use andaime_agent::LadderConfig;
use andaime_store::{GateRow, GateState, LeasePolicy, TaskData, TaskRow};

fn task() -> TaskRow {
    TaskRow {
        id: "T-001".into(),
        run_id: 1,
        seq: 1,
        cluster: "build".into(),
        title: "t".into(),
        kind: "build".into(),
        priority: "normal".into(),
        state: andaime_store::TaskState::Gate,
        owner: None,
        updated_at: 0,
        deps: Vec::new(),
        data: TaskData { done_test: "cargo test".into(), ..TaskData::default() },
    }
}

fn entry() -> GateRow {
    GateRow {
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
    }
}

fn settings(checks: Vec<Check>, done_test: Option<&str>) -> RunSettings {
    RunSettings {
        project: "demo".into(),
        goal: "g".into(),
        standards: None,
        pages: crate::run::pages::Pages::default(),
        done_test: done_test.map(str::to_owned),
        checks,
        clusters: Vec::new(),
        exclude_workers: Vec::new(),
        max_send_backs: 3,
        lease_policy: LeasePolicy::Legacy,
        max_conflict_send_backs: 0,
        gate_parallelism: 1,
        gate_batch_size: 1,
        gate_per_worker: 1,
        gate: crate::run::GateSettings::default(),
        review_every: Duration::from_secs(900),
        max_turns: 50,
        compact_at_pct: 60,
        ladder: LadderConfig::default(),
        sandbox: None,
        pool: crate::run::scale::PoolSettings::default(),
        helpers: andaime_store::HelperLimits::default(),
        critic: crate::config::CriticSection::default(),
        flow: crate::run::FlowSettings::default(),
    }
}

#[test]
fn attempt_settle_batch_and_branch_names_are_unique_valid_and_under_their_roots() {
    let ulid = new_ulid();
    assert_eq!(ulid.len(), 26);
    let dir = attempt_dir("demo", 12, 0, &ulid);
    assert!(dir.starts_with("gate-attempts/demo/") && dir.contains("/12.0."), "{dir}");
    assert_ne!(attempt_dir("demo", 12, 0, &new_ulid()), dir);
    assert!(settle_dir("demo", 3, 1, &ulid).starts_with("gate-main/demo/3.1."));
    assert!(batch_dir("demo", 4, &ulid).starts_with("gate-batches/demo/4."));
    assert_eq!(audit_dir("demo", 12, 0), "gate-audit/demo/12.0");
    assert!(clean_gate_input("gate-attempts/demo/12.0.x", 60)["action"] == "clean_gate");

    let (task, entry) = (task(), entry());
    let a = gate_branch(&task, &entry, 0);
    let b = gate_branch(&task, &entry, 0);
    assert!(a.starts_with("gate/T-001.12.0.") && crate::git::valid_branch(&a), "{a}");
    assert_ne!(a, b);
    assert!(gate_branch(&task, &entry, 7).starts_with("gate/T-001.12.7."));
    let head = "0123456789abcdef0123456789abcdef01234567";
    let dir = preflight_dir("demo", "T-001", head, &ulid);
    assert_eq!(dir, format!("preflight/demo/T-001/0123456789ab-{ulid}"));
    assert_ne!(preflight_dir("demo", "T-001", head, &new_ulid()), dir);
    assert_eq!(normalized_timeout(0), 1);
    assert_eq!(normalized_timeout(MAX_SHELL_SECS + 5), MAX_SHELL_SECS);
    assert_eq!(normalized_timeout(600), 600);

    assert_eq!(gate_exec_prefix("T-001", 12, 0), "gate.T-001.12.0");
    assert_eq!(gate_exec_id("T-001", 12, 0, "merge"), "gate.T-001.12.0.merge");
    assert_eq!(gate_audit_prefix("T-001", 12, 0, 2), "gate.T-001.12.0.audit2");
    let audit = format!("{}.{}", gate_audit_prefix("T-001", 12, 0, 2), "call.12.34.5");
    assert!(andaime_store::valid_exec_id(&audit) && audit.len() <= 128, "{audit}");
}

#[test]
fn plan_fingerprint_tracks_checks_and_done_tests() {
    let task = task();
    let check = |name: &str, command: &str, timeout_secs: u32| Check {
        name: name.into(),
        command: command.into(),
        timeout_secs,
        ..Check::default()
    };
    let base = settings(vec![check("build", "cargo build", 600)], Some("pytest -q"));
    let fp = plan_fingerprint(&base, &task);
    assert_eq!(fp.len(), 16);
    assert_eq!(fp, plan_fingerprint(&base, &task), "stable");
    assert_ne!(fp, plan_fingerprint(&settings(vec![check("lint", "cargo build", 600)], Some("pytest -q")), &task));
    assert_ne!(
        fp,
        plan_fingerprint(&settings(vec![check("build", "cargo build --locked", 600)], Some("pytest -q")), &task)
    );
    assert_ne!(fp, plan_fingerprint(&settings(vec![check("build", "cargo build", 900)], Some("pytest -q")), &task));
    assert_ne!(fp, plan_fingerprint(&settings(vec![check("build", "cargo build", 600)], Some("pytest")), &task));
    assert_ne!(fp, plan_fingerprint(&settings(vec![check("build", "cargo build", 600)], None), &task));
    let mut other_task = task.clone();
    other_task.data.done_test = "cargo test --all".into();
    assert_ne!(fp, plan_fingerprint(&base, &other_task));
    // Order of checks matters (it is the order they run in).
    let two = settings(vec![check("build", "cargo build", 600), check("lint", "cargo clippy", 600)], Some("pytest -q"));
    let swapped =
        settings(vec![check("lint", "cargo clippy", 600), check("build", "cargo build", 600)], Some("pytest -q"));
    assert_ne!(plan_fingerprint(&two, &task), plan_fingerprint(&swapped, &task));
}
