//! A task has one owner at a time.

use super::*;
use crate::tasks::GateCheck;
use crate::tasks::testkit::{agent, leased_task, task};
use crate::testing::store;
use crate::{GateState, TaskState};

#[tokio::test]
async fn claiming_is_once_and_merging_frees_dependents() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![task("a", &[]), task("b", &["a"])]).await.unwrap().unwrap();
    let data = TaskData { branch: "task/T-001".into(), ..TaskData::default() };
    assert!(s.claim_task("T-001", "builder-01", data.clone()).await.unwrap());
    assert!(!s.claim_task("T-001", "builder-02", data).await.unwrap(), "no double claim");
    assert!(!s.claim_task("T-002", "builder-02", TaskData::default()).await.unwrap(), "not ready yet");
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(
        (t.state, t.owner.as_deref(), t.data.branch.as_str()),
        (TaskState::Running, Some("builder-01"), "task/T-001")
    );
    let gate = s.gate_enter(run, "T-001").await.unwrap();
    assert_eq!(s.task("T-001").await.unwrap().unwrap().state, TaskState::Gate);
    let next = s.gate_next(run).await.unwrap().unwrap();
    assert_eq!((next.id, next.state), (gate, GateState::Queued));
    let checks = vec![GateCheck { name: "Unit".into(), state: "pass".into(), ..GateCheck::default() }];
    s.gate_update(gate, GateState::Checking, &checks, "", None).await.unwrap();
    s.gate_update(gate, GateState::Merged, &checks, "", Some("abc123")).await.unwrap();
    let ready = s.set_task_state("T-001", TaskState::Merged, None).await.unwrap();
    assert_eq!(ready, ["T-002"]);
    assert!(s.gate_next(run).await.unwrap().is_none());
    let rows = s.gate_rows(run, 10).await.unwrap();
    assert_eq!((rows[0].state, rows[0].commit_sha.as_deref()), (GateState::Merged, Some("abc123")));
    assert!(rows[0].started_at.is_some() && rows[0].done_at.is_some());
    assert_eq!(s.gate_counts(run, 0).await.unwrap(), (1, 0));
}

#[tokio::test]
async fn dispatch_claims_and_gives_the_task_to_the_agent_in_one_write() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.add_tasks(run, vec![task("a", &[]), task("b", &["a"])]).await.unwrap().unwrap();
    let data = TaskData { branch: "task/T-001".into(), claims: 1, worker: Some("w-1".into()), ..TaskData::default() };
    assert!(s.dispatch_task("T-001", "builder-01", "w-1", data.clone()).await.unwrap());
    let t = s.task("T-001").await.unwrap().unwrap();
    let a = s.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(
        (t.state, t.owner.as_deref(), t.data.claims),
        (TaskState::Running, Some("builder-01"), 1),
        "the task is claimed"
    );
    assert_eq!(
        (a.task_id.as_deref(), a.worker_id.as_deref()),
        (Some("T-001"), Some("w-1")),
        "and the agent holds it on its worker"
    );
    assert!(!s.dispatch_task("T-001", "builder-01", "w-1", data).await.unwrap(), "no double claim");
    assert!(!s.dispatch_task("T-002", "builder-01", "w-1", TaskData::default()).await.unwrap(), "not ready yet");
}

#[tokio::test]
async fn dispatch_refuses_a_paused_stopped_busy_or_missing_agent_and_leaves_the_task_ready() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.upsert_agent(agent("builder-01", run)).await.unwrap();
    s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
    let data = TaskData { branch: "task/T-001".into(), claims: 1, worker: Some("w-1".into()), ..TaskData::default() };
    let ready = |s: &Store| {
        let data = data.clone();
        let s = s.clone();
        async move { s.dispatch_task("T-001", "builder-01", "w-1", data).await.unwrap() }
    };
    assert!(!s.dispatch_task("T-001", "builder-99", "w-1", data.clone()).await.unwrap(), "no such agent");
    s.set_agent_hold("builder-01", crate::AgentState::Paused, "Paused by the owner.").await.unwrap();
    assert!(!ready(&s).await, "a paused agent");
    s.set_agent_hold("builder-01", crate::AgentState::Stopped, "Stopped by the owner.").await.unwrap();
    assert!(!ready(&s).await, "a stopped agent");
    s.set_agent_hold("builder-01", crate::AgentState::Idle, "").await.unwrap();
    s.set_agent_work("builder-01", Some("T-009"), Some("w-1")).await.unwrap();
    assert!(!ready(&s).await, "an agent that already holds a task");
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(
        (t.state, t.owner.as_deref(), t.data.claims),
        (TaskState::Ready, None, 0),
        "the task is left ready, not claimed"
    );
    s.set_agent_work("builder-01", None, None).await.unwrap();
    assert!(ready(&s).await, "an idle agent without a task");
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner.as_deref()), (TaskState::Running, Some("builder-01")));
}

#[tokio::test]
async fn running_tasks_no_agent_holds_go_back_to_the_queue() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    for id in ["builder-01", "builder-02"] {
        s.upsert_agent(agent(id, run)).await.unwrap();
    }
    s.add_tasks(run, vec![task("a", &[]), task("b", &[]), task("c", &[])]).await.unwrap().unwrap();
    // T-001: the old two-write path crashed after the claim: running, but no agent holds it.
    assert!(s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap());
    // T-002: claimed and given to its agent in one write: it stays where it is.
    assert!(s.dispatch_task("T-002", "builder-02", "w-1", TaskData::default()).await.unwrap());
    // T-003: running under a builder that holds another task.
    assert!(s.claim_task("T-003", "builder-02", TaskData::default()).await.unwrap());
    let mut released = s.release_unheld_tasks(run).await.unwrap();
    released.sort();
    assert_eq!(released, ["T-001", "T-003"]);
    for id in ["T-001", "T-003"] {
        let t = s.task(id).await.unwrap().unwrap();
        assert_eq!((t.state, t.owner.as_deref()), (TaskState::Ready, None), "{id} is back in the queue");
    }
    let t = s.task("T-002").await.unwrap().unwrap();
    let a = s.agent("builder-02").await.unwrap().unwrap();
    assert_eq!((t.state, t.owner.as_deref()), (TaskState::Running, Some("builder-02")));
    assert_eq!(a.task_id.as_deref(), Some("T-002"));
    assert!(
        s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap(),
        "a recovered task is claimed again"
    );
}

#[tokio::test]
async fn sent_back_tasks_can_be_claimed_again_and_priority_changes() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![task("a", &[])]).await.unwrap().unwrap();
    s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap();
    s.set_task_state("T-001", TaskState::SentBack, None).await.unwrap();
    assert!(s.claim_task("T-001", "builder-01", TaskData::default()).await.unwrap());
    s.set_task_state("T-001", TaskState::Ready, Some(None)).await.unwrap();
    assert_eq!(s.task("T-001").await.unwrap().unwrap().owner, None);
    assert!(s.set_task_priority("T-001", "path").await.unwrap());
    assert!(!s.set_task_priority("T-999", "path").await.unwrap());
}

#[tokio::test]
async fn set_task_base_sha_changes_once_and_preserves_the_rest() {
    let (_d, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    s.add_tasks(run, vec![leased_task("a", "build", &["src/**"], &[], &[])]).await.unwrap().unwrap();
    assert!(s.set_task_base_sha("T-001", "1a2b3c4d5e").await.unwrap());
    assert!(!s.set_task_base_sha("T-001", "1a2b3c4d5e").await.unwrap());
    let t = s.task("T-001").await.unwrap().unwrap();
    assert_eq!(
        (t.data.base_sha.as_str(), t.data.files.as_slice(), t.data.lease_rev),
        ("1a2b3c4d5e", &["src/**".to_owned()][..], 0)
    );
    assert!(!s.set_task_base_sha("T-404", "abc").await.unwrap());
}
