//! What a retired task frees, and what may not be retired.

use super::*;
use crate::GateState;
use crate::lease::LeasePolicy;
use crate::tasks::TaskData;
use crate::tasks::finish::{FinishOutcome, FinishTo};
use crate::tasks::testkit::{agent, helper_limits, helper_new, leased_task, running_parent, task};
use crate::testing::store;

#[tokio::test]
async fn only_a_task_nobody_works_on_or_waits_for_is_retired_as_unused() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![task("a", &[]), task("b", &["a"]), task("c", &[])]).await.unwrap().unwrap();
    let why = async |id: &str| s.retire_unused_task(run, id).await.unwrap().unwrap_err().to_string();
    assert!(why("T-001").await.contains("other tasks wait for it (T-002)"));
    assert_eq!(s.retire_unused_task(run, "T-002").await.unwrap(), Ok(None));
    assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Replaced);
    assert!(why("T-002").await.contains("it is replaced"));

    assert!(s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap());
    assert!(why("T-001").await.contains("an agent is working on it"));
    s.gate_enter(run, "T-001").await.unwrap();
    assert!(why("T-001").await.contains("its work is in the merge gate"), "a queued entry is work too");
    assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Gate, "nothing is written");

    assert!(s.claim_task("T-003", "builder-02", TaskData::default()).await.unwrap());
    s.set_task_state("T-003", TaskState::Paused, None).await.unwrap();
    assert_eq!(s.retire_unused_task(run, "T-003").await.unwrap(), Ok(Some("builder-02".to_owned())));
    assert_eq!(s.task("T-003").await.unwrap().unwrap().owner, None);
}

#[tokio::test]
async fn retiring_a_task_frees_its_dependents_and_keeps_the_task_row() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![task("a", &[]), task("b", &["a"]), task("c", &["b"])]).await.unwrap().unwrap();
    let before = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(s.task("T-002").await.unwrap().unwrap().state, TaskState::Waiting);
    let retired = s.retire_task(run, "T-001", "  duplicate  ").await.unwrap().unwrap();
    assert_eq!((retired.id.as_str(), retired.state, retired.owner.as_deref()), ("T-001", TaskState::Replaced, None));
    assert_eq!(retired.data.done_test, before.data.done_test, "task data is kept");
    assert!(retired.updated_at >= before.updated_at);
    let b = s.task("T-002").await.unwrap().unwrap();
    assert_eq!((b.state, b.deps), (TaskState::Ready, Vec::new()), "the waiting dependent no longer waits");
    let c = s.task("T-003").await.unwrap().unwrap();
    assert_eq!((c.state, c.deps), (TaskState::Waiting, vec!["T-002".to_owned()]), "transitive dependents still wait");
    assert_eq!(s.tasks(run).await.unwrap().len(), 3, "rows are never deleted");
    let problem = s.retire_check(run, "T-001").await.unwrap().expect("refused");
    assert!(
        matches!(&problem, RetireProblem::NotRetirable(id, why) if id == "T-001" && why == "it is replaced"),
        "{problem}"
    );
}

#[tokio::test]
async fn retiring_a_queued_gate_task_withdraws_the_entry_and_releases_the_claim() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.add_tasks(run, vec![leased_task("a", "build", &["src/**"], &[], &[]), task("b", &["a"])]).await.unwrap().unwrap();
    let data = TaskData {
        branch: "task/T-001".into(),
        worker: Some("w-1".into()),
        files: vec!["src/**".into()],
        claims: 1,
        ..TaskData::default()
    };
    assert_eq!(
        s.dispatch_task_leased("T-001", "builder-01", "w-1", data.clone(), LeasePolicy::Legacy).await.unwrap(),
        crate::DispatchOutcome::Claimed
    );
    assert_eq!(
        s.finish_task(run, "T-001", "builder-01", &data, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
        FinishOutcome::Done(Vec::new())
    );
    assert_eq!(s.claim_rows(run).await.unwrap().len(), 1, "the gate holds the claim");
    let gate = s.gate_rows(run, 10).await.unwrap().remove(0);
    assert_eq!((gate.task_id.as_str(), gate.state, gate.done_at), ("T-001", GateState::Queued, None));

    let retired = s.retire_task(run, "T-001", "stale gate task").await.unwrap().unwrap();
    assert_eq!((retired.state, retired.owner), (TaskState::Replaced, None));
    assert_eq!(retired.data.branch, "task/T-001", "task data is kept");
    let gate = s.gate_row(gate.id).await.unwrap().unwrap();
    assert_eq!((gate.state, gate.done_at.is_some()), (GateState::SentBack, true));
    assert!(gate.reason.contains("retired by owner") && gate.reason.contains("stale gate task"), "{}", gate.reason);
    assert!(s.gate_open_entries(run).await.unwrap().is_empty(), "the entry left the open queue");
    assert!(s.gate_waiting_entries(run).await.unwrap().is_empty());
    assert!(s.gate_next(run).await.unwrap().is_none());
    assert!(s.claim_rows(run).await.unwrap().is_empty(), "the active claim is released");
    let b = s.task("T-002").await.unwrap().unwrap();
    assert_eq!((b.state, b.deps), (TaskState::Ready, Vec::new()));
    assert_eq!(s.tasks(run).await.unwrap().len(), 2, "no row is deleted");
}

#[tokio::test]
async fn retiring_a_gate_task_refuses_an_active_attempt_without_changing_it() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
    let gate = s.gate_enter(run, "T-001").await.unwrap();
    let no = s.gate_attempt_next_no(gate).await.unwrap();
    let attempt = s
        .claim_gate_attempt(gate, no, 0, "w-1", "dir", "gate/T-001", "fp", "", crate::AttemptCarry::default())
        .await
        .unwrap()
        .expect("claimed");
    let before_task = s.task("T-001").await.unwrap().unwrap();
    let before_gate = s.gate_row(gate).await.unwrap().unwrap();
    for state in ["running", "ready", "landing"] {
        if state == "ready" {
            assert!(
                s.attempt_ready(attempt.id, &[], None, None, None, &crate::AttemptTimings::default()).await.unwrap()
            );
        } else if state == "landing" {
            assert!(s.attempt_landing(attempt.id).await.unwrap());
        }
        let check = s.retire_check(run, "T-001").await.unwrap().expect("refused");
        assert!(
            matches!(&check, RetireProblem::GateActive(id, why) if id == "T-001" && why.contains(state)),
            "{check}"
        );
        let refused = s.retire_task(run, "T-001", "stale").await.unwrap().unwrap_err();
        assert!(
            matches!(&refused, RetireProblem::GateActive(id, why) if id == "T-001" && why.contains(state)),
            "{refused}"
        );
        assert!(refused.to_string().contains("checking it now"), "{refused}");
        let after_task = s.task("T-001").await.unwrap().unwrap();
        assert_eq!((after_task.state, after_task.owner), (before_task.state, before_task.owner.clone()));
        let after_gate = s.gate_row(gate).await.unwrap().unwrap();
        assert_eq!(after_gate.state, before_gate.state);
        assert_eq!(after_gate.reason, before_gate.reason);
        assert_eq!(after_gate.done_at, before_gate.done_at);
    }
    assert_eq!(
        s.gate_attempt(attempt.id).await.unwrap().unwrap().state,
        crate::AttemptState::Landing,
        "the live attempt is not cancelled"
    );
    assert_eq!(s.gate_attempts(gate).await.unwrap().len(), 1, "attempt history stays");
    assert_eq!(s.gate_open_entries(run).await.unwrap().len(), 1);

    // Once the attempt ends, the entry can be withdrawn; history is still kept.
    assert!(s.attempt_supersede(attempt.id, "worker_gone", "gone", 0, 0, 0).await.unwrap().is_some());
    let retired = s.retire_task(run, "T-001", "stale after all").await.unwrap().unwrap();
    assert_eq!(retired.state, TaskState::Replaced);
    let gate = s.gate_row(gate).await.unwrap().unwrap();
    assert_eq!(gate.state, GateState::SentBack);
    assert!(gate.reason.contains("stale after all"), "{}", gate.reason);
    let history = s.gate_attempts(gate.id).await.unwrap();
    assert_eq!(history.len(), 1, "attempt history is never deleted");
    assert_eq!(history[0].state, crate::AttemptState::Superseded);
}

#[tokio::test]
async fn retiring_refuses_unknown_merged_replaced_and_open_helper_parents() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let other = s.current_run("q").await.unwrap().id;
    s.add_tasks(run, vec![task("done", &[]), task("old", &[])]).await.unwrap().unwrap();
    s.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
    s.set_task_state("T-002", TaskState::Replaced, None).await.unwrap();
    let merged = s.retire_task(run, "T-001", "stale").await.unwrap().unwrap_err();
    assert_eq!(merged, RetireProblem::NotRetirable("T-001".into(), "it is merged".into()));
    let replaced = s.retire_task(run, "T-002", "stale").await.unwrap().unwrap_err();
    assert_eq!(replaced, RetireProblem::NotRetirable("T-002".into(), "it is replaced".into()));
    let unknown = s.retire_task(run, "T-404", "stale").await.unwrap().unwrap_err();
    assert_eq!(unknown, RetireProblem::NotRetirable("T-404".into(), "it is not a task of this run".into()));
    let elsewhere = s.add_tasks(other, vec![task("ql", &[])]).await.unwrap().unwrap().remove(0);
    let wrong_run = s.retire_task(run, &elsewhere, "stale").await.unwrap().unwrap_err();
    assert_eq!(wrong_run, RetireProblem::NotRetirable(elsewhere.clone(), "it is not a task of this run".into()));
    assert_eq!(s.task(&elsewhere).await.unwrap().unwrap().state, TaskState::Ready, "another run's task is untouched");
    assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Merged, "refusals write nothing");

    // Open helper children block retirement until they close.
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.upsert_agent(agent("builder-02", run)).await.unwrap();
    let parent = running_parent(&s, run, "builder-01", &["src/**"], "normal").await;
    let child = s
        .add_helper_task(run, &parent, "builder-01", helper_new("Helper", &[]), helper_limits(), "retire-h")
        .await
        .unwrap()
        .unwrap();
    let refused = s.retire_task(run, &parent, "stale").await.unwrap().unwrap_err();
    assert!(
        matches!(&refused, RetireProblem::NotRetirable(id, why) if id == &parent && why.contains(&child) && why.contains("open helper")),
        "{refused}"
    );
    let still = s.task(&parent).await.unwrap().unwrap();
    assert_eq!((still.state, still.owner.as_deref()), (TaskState::Running, Some("builder-01")));
    assert_eq!(s.retire_check(run, &parent).await.unwrap(), Some(refused), "the check matches the write");
    s.set_task_state(&child, TaskState::Merged, None).await.unwrap();
    let retired = s.retire_task(run, &parent, "stale").await.unwrap().unwrap();
    assert_eq!(retired.state, TaskState::Replaced);
}

#[tokio::test]
async fn forcing_retirement_of_a_gate_task_supersedes_a_running_attempt_and_releases_dependents_and_claims() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.add_tasks(run, vec![leased_task("a", "build", &["src/**"], &[], &[]), task("b", &["a"])]).await.unwrap().unwrap();
    let data = TaskData {
        branch: "task/T-001".into(),
        worker: Some("w-1".into()),
        files: vec!["src/**".into()],
        claims: 1,
        ..TaskData::default()
    };
    assert_eq!(
        s.dispatch_task_leased("T-001", "builder-01", "w-1", data.clone(), LeasePolicy::Legacy).await.unwrap(),
        crate::DispatchOutcome::Claimed
    );
    assert_eq!(
        s.finish_task(run, "T-001", "builder-01", &data, FinishTo::Gate, LeasePolicy::Legacy).await.unwrap(),
        FinishOutcome::Done(Vec::new())
    );
    assert_eq!(s.claim_rows(run).await.unwrap().len(), 1, "the gate holds the claim");
    let gate = s.gate_rows(run, 10).await.unwrap().remove(0);
    let no = s.gate_attempt_next_no(gate.id).await.unwrap();
    let attempt = s
        .claim_gate_attempt(
            gate.id,
            no,
            0,
            "w-1",
            "gate-attempts/p/1.0.dir",
            "gate/T-001.1.0.dir",
            "fp",
            "",
            crate::AttemptCarry::default(),
        )
        .await
        .unwrap()
        .expect("claimed");
    assert_eq!(attempt.state, crate::AttemptState::Running);
    s.set_meta(&format!("gate_progress.{}", gate.id), "{}").await.unwrap();
    let before_task = s.task("T-001").await.unwrap().unwrap();
    let before_gate = s.gate_row(gate.id).await.unwrap().unwrap();

    // Without force the live attempt still refuses the retirement and writes nothing.
    assert!(matches!(s.retire_check_with(run, "T-001", false).await.unwrap(), Some(RetireProblem::GateActive(..))));
    let refused = s.retire_task_with(run, "T-001", "stuck audit", false).await.unwrap().unwrap_err();
    assert!(
        matches!(&refused, RetireProblem::GateActive(id, why) if id == "T-001" && why.contains("running")),
        "{refused}"
    );
    assert_eq!(
        (
            s.task("T-001").await.unwrap().unwrap().state,
            s.gate_row(gate.id).await.unwrap().unwrap().state,
            s.gate_attempt(attempt.id).await.unwrap().unwrap().state,
            s.claim_rows(run).await.unwrap().len(),
            s.meta(&format!("gate_progress.{}", gate.id)).await.unwrap().as_deref().map(str::to_owned),
        ),
        (before_task.state, before_gate.state, crate::AttemptState::Running, 1, Some("{}".to_owned()),),
        "the refused forced-off retirement mutates nothing"
    );

    // With force the attempt is allowed; the check passes.
    assert_eq!(s.retire_check_with(run, "T-001", true).await.unwrap(), None);
    let retired = s.retire_task_with(run, "T-001", "stuck audit", true).await.unwrap().unwrap();
    assert_eq!((retired.id.as_str(), retired.state, retired.owner.as_deref()), ("T-001", TaskState::Replaced, None));
    assert_eq!(retired.data.branch, "task/T-001", "task data is kept");
    assert!(retired.updated_at >= before_task.updated_at);

    let gate = s.gate_row(gate.id).await.unwrap().unwrap();
    assert_eq!(gate.state, GateState::SentBack);
    assert!(gate.done_at.is_some());
    assert!(gate.reason.contains("retired by owner") && gate.reason.contains("stuck audit"), "{}", gate.reason);
    assert_eq!(s.meta(&format!("gate_progress.{}", gate.id)).await.unwrap(), None);

    let attempt_row = s.gate_attempt(attempt.id).await.unwrap().unwrap();
    assert_eq!(attempt_row.state, crate::AttemptState::Superseded);
    assert_eq!(attempt_row.cause, "retired");
    assert!(
        attempt_row.reason.contains("retired by owner") && attempt_row.reason.contains("stuck audit"),
        "{}",
        attempt_row.reason
    );
    assert!(attempt_row.ended_at.is_some());
    assert!(!attempt_row.dir_clean, "the cleanup still owns the attempt's checkout dir");
    let history = s.gate_attempts(gate.id).await.unwrap();
    assert_eq!(history.len(), 1, "attempt history is never deleted");
    assert_eq!(history[0].id, attempt.id);

    assert!(s.gate_open_entries(run).await.unwrap().is_empty(), "the entry left the open queue");
    assert!(s.gate_waiting_entries(run).await.unwrap().is_empty());
    assert!(s.gate_next(run).await.unwrap().is_none());
    assert!(s.claim_rows(run).await.unwrap().is_empty(), "the active claim is released");
    let b = s.task("T-002").await.unwrap().unwrap();
    assert_eq!((b.state, b.deps), (TaskState::Ready, Vec::new()));
    assert_eq!(s.tasks(run).await.unwrap().len(), 2, "no row is deleted");
    let again = s.retire_check_with(run, "T-001", true).await.unwrap().expect("refused");
    assert!(
        matches!(&again, RetireProblem::NotRetirable(id, why) if id == "T-001" && why == "it is replaced"),
        "{again}"
    );
}

#[tokio::test]
async fn forcing_retirement_supersedes_ready_and_landing_gate_attempts() {
    for state in ["ready", "landing"] {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
        let gate = s.gate_enter(run, "T-001").await.unwrap();
        let no = s.gate_attempt_next_no(gate).await.unwrap();
        let attempt = s
            .claim_gate_attempt(
                gate,
                no,
                0,
                "w-1",
                "gate-attempts/p/1.0.dir",
                "gate/T-001.1.0.dir",
                "fp",
                "",
                crate::AttemptCarry::default(),
            )
            .await
            .unwrap()
            .expect("claimed");
        if state == "ready" {
            assert!(
                s.attempt_ready(attempt.id, &[], None, None, None, &crate::AttemptTimings::default()).await.unwrap()
            );
        } else {
            assert!(
                s.attempt_ready(attempt.id, &[], None, None, None, &crate::AttemptTimings::default()).await.unwrap()
            );
            assert!(s.attempt_landing(attempt.id).await.unwrap());
        }
        assert!(
            matches!(
                s.retire_check_with(run, "T-001", false).await.unwrap(),
                Some(RetireProblem::GateActive(id, why)) if id == "T-001" && why.contains(state)
            ),
            "{state}"
        );
        assert_eq!(s.retire_check_with(run, "T-001", true).await.unwrap(), None, "{state}");
        let retired = s.retire_task_with(run, "T-001", "stuck", true).await.unwrap().unwrap();
        assert_eq!(retired.state, TaskState::Replaced, "{state}");
        let row = s.gate_row(gate).await.unwrap().unwrap();
        assert_eq!((row.state, row.done_at.is_some()), (GateState::SentBack, true), "{state}");
        let attempt_row = s.gate_attempt(attempt.id).await.unwrap().unwrap();
        assert_eq!(attempt_row.state, crate::AttemptState::Superseded, "{state}");
        assert_eq!(attempt_row.cause, "retired", "{state}");
        assert!(attempt_row.reason.contains("stuck"), "{state}: {}", attempt_row.reason);
        assert!(attempt_row.ended_at.is_some(), "{state}");
        assert!(!attempt_row.dir_clean, "{state}");
        assert_eq!(s.gate_attempts(gate).await.unwrap().len(), 1, "{state}: history kept");
        assert!(s.gate_open_entries(run).await.unwrap().is_empty(), "{state}");
    }
}
