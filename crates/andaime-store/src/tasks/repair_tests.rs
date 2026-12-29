//! A task that stood still goes on, a bounded number of times.

use super::*;
use crate::tasks::amend::{AmendProblem, TaskAmend};
use crate::tasks::failure::FailureInfo;
use crate::tasks::testkit::{leased_task, task};
use crate::testing::store;

/// What it was held for and who worked on it are known when it is handed out again.
#[tokio::test]
async fn a_held_task_is_handed_out_again_with_what_is_known_of_it() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let id = s.add_tasks(run, vec![leased_task("a", "build", &["src/a.py"], &[], &[])]).await.unwrap().unwrap();
    for agent in ["builder-01", "builder-02"] {
        let new = crate::NewAgent { id: agent.into(), run_id: run, cluster: "core".into(), role: "builder".into() };
        s.upsert_agent(new).await.unwrap();
        s.start_agent_session(agent, "task", Some(&id[0]), "packet").await.unwrap();
    }
    let held = FailureInfo::now("conflict", "both changed a.py", 5, Some(7), Some(FailureClass::Conflict));
    let data = TaskData { send_backs: 3, held_for: vec![held.clone()], ..s.task(&id[0]).await.unwrap().unwrap().data };
    s.set_task_data(&id[0], &data).await.unwrap();
    s.set_task_state(&id[0], TaskState::Paused, None).await.unwrap();
    let limits = RecoveryLimits { max_reissues_per_lineage: 2, paused_retry_after_ms: 0 };
    let actions = s.recover_paused_tasks(run, &limits, now_ms(), LeasePolicy::Legacy).await.unwrap();
    assert!(
        matches!(actions.as_slice(), [RecoveryAction::Reissued { class: FailureClass::Conflict, .. }]),
        "{actions:?}"
    );
    let task = s.task(&id[0]).await.unwrap().unwrap();
    assert_eq!((task.state, task.data.send_backs), (TaskState::Ready, 0));
    assert_eq!((task.data.held_for, task.data.worked_by), (vec![held], vec!["builder-01".into(), "builder-02".into()]));
}

#[tokio::test]
async fn amend_and_bounded_recovery_repair_paused_tasks() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let mut first = leased_task("a", "build", &["src/a.py"], &[], &["tests/test_a.py"]);
    first.data.done_test = "python -m unittest tests.test_a".into();
    let mut second = leased_task("b", "build", &["src/b.py"], &[], &[]);
    second.deps = vec!["a".into()];
    let ids = s.add_tasks(run, vec![first, second]).await.unwrap().unwrap();
    assert_eq!(ids, ["T-001", "T-002"]);
    let now = 1_000_000;
    let failure = s
        .mark_task_failure(
            run,
            "T-001",
            "done_test_failed",
            "bash: line 1: python: command not found",
            now,
            Some(7),
            true,
            None,
        )
        .await
        .unwrap()
        .expect("failure recorded");
    assert_eq!(failure.class, FailureClass::Environment);
    assert!(!failure.class.charges_send_back(), "environment faults do not charge the task budget");
    let paused = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((paused.state, paused.owner.as_deref(), paused.data.paused_at), (TaskState::Paused, None, Some(now)));
    assert_eq!(paused.data.last_failure.as_ref().map(|f| f.class), Some(FailureClass::Environment));

    let limits = RecoveryLimits { max_reissues_per_lineage: 2, paused_retry_after_ms: 0 };
    let actions = s.recover_paused_tasks(run, &limits, now + 1, LeasePolicy::Legacy).await.unwrap();
    assert!(
        matches!(actions.as_slice(), [RecoveryAction::Normalized { task, from, to }] if task == "T-001" && from.contains("python -m") && to.contains("python3 -m")),
        "{actions:?}"
    );
    let repaired = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((repaired.state, repaired.data.send_backs, repaired.data.auto_reissues), (TaskState::Ready, 0, 1));
    assert_eq!(repaired.data.done_test, "python3 -m unittest tests.test_a");
    assert!(repaired.data.last_failure.is_none());
    assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Waiting);

    // A task-code fault is requeued in place within budget, then escalated once exhausted.
    s.mark_task_failure(run, "T-001", "done_test_failed", "assertion failed in test_a", now, None, true, None)
        .await
        .unwrap();
    let actions = s.recover_paused_tasks(run, &limits, now + 2, LeasePolicy::Legacy).await.unwrap();
    assert!(
        matches!(actions.as_slice(), [RecoveryAction::Reissued { task, class: FailureClass::TaskCode, attempts: 2 }] if task == "T-001"),
        "{actions:?}"
    );
    assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Ready);
    s.mark_task_failure(run, "T-001", "done_test_failed", "assertion failed again", now, None, true, None)
        .await
        .unwrap();
    let actions = s.recover_paused_tasks(run, &limits, now + 3, LeasePolicy::Legacy).await.unwrap();
    assert!(matches!(actions.as_slice(), [RecoveryAction::Escalated { task, .. }] if task == "T-001"), "{actions:?}");
    let escalated = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(escalated.state, TaskState::Paused);
    assert!(escalated.data.recovery_escalated);
    assert!(
        s.recover_paused_tasks(run, &limits, now + 4, LeasePolicy::Legacy).await.unwrap().is_empty(),
        "escalates once"
    );

    // Baseline faults are deferred, not requeued.
    mark_paused(&s, run, "T-002", "ci", "baseline red on main", now).await;
    let actions = s.recover_paused_tasks(run, &limits, now + 5, LeasePolicy::Legacy).await.unwrap();
    assert!(
        matches!(actions.as_slice(), [RecoveryAction::Deferred { task, class: FailureClass::BaselineRedMain }] if task == "T-002"),
        "{actions:?}"
    );
    assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Paused);

    // A task of the machine's own has no done-test, and nothing is wrong with that.
    let mut own = leased_task("own", "build", &[], &[], &[]);
    own.data.done_test.clear();
    let own = s.add_tasks(run, vec![own]).await.unwrap().unwrap().remove(0);
    mark_paused(&s, run, &own, "audit", "the page says nothing", now + 5).await;
    let actions = s.recover_paused_tasks(run, &limits, now + 6, LeasePolicy::Legacy).await.unwrap();
    assert!(actions.iter().any(|a| matches!(a, RecoveryAction::Reissued { task, .. } if *task == own)), "{actions:?}");

    // A bad packet that cannot be normalized asks for a planner repair, bounded by budget,
    // and an in-place amend with `requeue` repairs it and unblocks dependents after merging.
    let mut bad = leased_task("bad", "build", &["src/bad.py"], &[], &[]);
    bad.data.done_test = "python -c \"print('ok')\"".into();
    let bad_id = s.add_tasks(run, vec![bad]).await.unwrap().unwrap().remove(0);
    mark_paused(&s, run, &bad_id, "done_test_failed", "No module named pytest", now + 6).await;
    let mut limits2 = limits;
    limits2.max_reissues_per_lineage = 1;
    let actions = s.recover_paused_tasks(run, &limits2, now + 7, LeasePolicy::Legacy).await.unwrap();
    let needs = actions
        .iter()
        .find(|a| matches!(a, RecoveryAction::NeedsRepair { task, .. } if task == &bad_id))
        .unwrap_or_else(|| panic!("{actions:?}"));
    assert!(matches!(needs, RecoveryAction::NeedsRepair { class: FailureClass::Environment, .. }));
    assert_eq!(s.task(&bad_id).await.unwrap().unwrap().state, TaskState::Paused);
    s.count_auto_reissue(&bad_id).await.unwrap();
    let actions = s.recover_paused_tasks(run, &limits2, now + 8, LeasePolicy::Legacy).await.unwrap();
    assert!(
        actions.iter().any(|a| matches!(a, RecoveryAction::Escalated { task, .. } if task == &bad_id)),
        "{actions:?}"
    );
    let amended = s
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
    assert!(!amended.data.recovery_escalated);
    assert!(amended.data.last_failure.is_none());
    // Stale revision, cycle and illegal states are refused without writing.
    let stale = s
        .amend_task(
            run,
            &bad_id,
            Some(amended.data.lease_rev + 9),
            &TaskAmend { description: Some("x".into()), ..TaskAmend::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(stale, AmendProblem::StaleRev { .. }), "{stale:?}");
    let cyc = s
        .amend_task(
            run,
            "T-001",
            None,
            &TaskAmend { deps: Some(vec!["T-002".into()]), ..TaskAmend::default() },
            LeasePolicy::Legacy,
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(cyc, AmendProblem::Cycle(_)), "{cyc:?}");
    s.set_task_state(&bad_id, TaskState::Merged, None).await.unwrap();
    let state =
        s.amend_task(run, &bad_id, None, &TaskAmend::default(), LeasePolicy::Legacy).await.unwrap().unwrap_err();
    assert!(matches!(state, AmendProblem::State { .. }), "{state:?}");
}

async fn mark_paused(s: &Store, run: i64, id: &str, cause: &str, reason: &str, at: i64) {
    s.mark_task_failure(run, id, cause, reason, at, None, true, None).await.unwrap();
    assert_eq!(s.task(id).await.unwrap().unwrap().state, TaskState::Paused);
}

#[tokio::test]
async fn a_hold_for_repair_leaves_a_running_task_and_its_agent_alone() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![task("a", &[]), task("b", &["a"])]).await.unwrap().unwrap();
    for id in ["T-001", "T-002"] {
        assert!(s.hold_for_repair(id).await.unwrap(), "a ready and a waiting task are held");
        assert!(s.task(id).await.unwrap().unwrap().data.repair_pending);
        assert!(s.set_task_repair_pending(id, false).await.unwrap());
    }
    assert!(s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap());
    assert!(!s.hold_for_repair("T-001").await.unwrap());
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner.as_deref(), t.data.repair_pending), (TaskState::Running, Some("builder-01"), false));
    s.gate_enter(run, "T-001").await.unwrap();
    assert!(!s.hold_for_repair("T-001").await.unwrap(), "work in the gate goes on");
    assert!(!s.hold_for_repair("T-099").await.unwrap());
}

#[tokio::test]
async fn repair_pending_releases_a_running_task_without_pausing_it() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![leased_task("a", "build", &["src/a.rs"], &[], &[])]).await.unwrap().unwrap();
    s.set_task_state("T-001", TaskState::Running, Some(Some("builder-01"))).await.unwrap();
    assert!(s.set_task_repair_pending("T-001", true).await.unwrap());
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner), (TaskState::Ready, None), "ready with no owner, never paused");
    assert!(t.data.repair_pending);
    assert!(s.set_task_repair_pending("T-001", false).await.unwrap());
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(t.state, TaskState::Ready);
    assert!(!t.data.repair_pending);
    s.set_task_state("T-001", TaskState::Gate, None).await.unwrap();
    assert!(!s.set_task_repair_pending("T-001", true).await.unwrap(), "gate tasks are not held for repair");
}
