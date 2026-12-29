//! Who is added, who may leave, and what stays of them.

use super::*;
use crate::agents::testkit::with_agent;
use crate::testing::store;
use crate::{AgentOrigin, AgentState};

#[tokio::test]
async fn a_new_run_takes_the_agent_back_idle_with_its_sessions() {
    let (_d, s, run) = with_agent().await;
    s.start_agent_session("builder-01", "task", Some("T-001"), "\"packet\"").await.unwrap();
    s.set_agent_activity("builder-01", AgentState::Thinking, "").await.unwrap();
    let builder =
        |run_id| NewAgent { id: "builder-01".into(), run_id, cluster: "build".into(), role: "builder".into() };
    let other = s.current_run("other").await.unwrap().id;
    assert!(s.upsert_agent(builder(other)).await.is_err(), "it is another project's");
    assert!(!s.ensure_configured_agent(builder(other)).await.unwrap());
    let a = s.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((a.state, a.run_id), (AgentState::Thinking, run), "and its work goes on");

    let next = s.new_run("p").await.unwrap().id;
    assert_ne!(next, run);
    s.upsert_agent(builder(next)).await.unwrap();
    let a = s.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((a.state, a.run_id, a.session), (AgentState::Idle, next, 1));
    assert_eq!(
        s.start_agent_session("builder-01", "task", None, "\"p\"").await.unwrap(),
        2,
        "session numbers never repeat"
    );
}

/// Before names said whose they are, every project's overseer was the same row.
#[tokio::test]
async fn a_center_agent_left_by_another_project_is_taken_over() {
    let (_d, s) = store().await;
    let overseer =
        |run_id| NewAgent { id: "overseer".into(), run_id, cluster: "center".into(), role: "overseer".into() };
    let one = s.current_run("one").await.unwrap().id;
    let two = s.current_run("two").await.unwrap().id;
    s.upsert_agent(overseer(one)).await.unwrap();
    s.upsert_agent(overseer(two)).await.unwrap();
    assert_eq!(s.agent("overseer").await.unwrap().unwrap().run_id, two);
}

#[tokio::test]
async fn ensure_configured_agent_promotes_an_extra_and_clears_only_a_pool_retired_hold() {
    let (_d, s, run) = with_agent().await;
    let retired = s.create_extra_agent(run, "build", "builder", "builder", 5).await.unwrap().unwrap();
    assert_eq!(retired, "builder-02");
    assert!(s.retire_extra_agent(&retired).await.unwrap());
    let ensure = |id: &str| NewAgent { id: id.into(), run_id: run, cluster: "build".into(), role: "builder".into() };
    s.ensure_configured_agent(ensure(&retired)).await.unwrap();
    let row = s.agent(&retired).await.unwrap().unwrap();
    assert_eq!(
        (row.origin, row.state, row.paused_reason.as_str()),
        (AgentOrigin::Configured, AgentState::Idle, ""),
        "a pool-retired extra promoted into the floor becomes active idle"
    );
    assert!(!row.is_retired());

    let held = s.create_extra_agent(run, "build", "builder", "builder", 5).await.unwrap().unwrap();
    s.set_agent_hold(&held, AgentState::Stopped, "Stopped by the owner.").await.unwrap();
    s.ensure_configured_agent(ensure(&held)).await.unwrap();
    let row = s.agent(&held).await.unwrap().unwrap();
    assert_eq!(
        (row.origin, row.state, row.paused_reason.as_str()),
        (AgentOrigin::Configured, AgentState::Stopped, "Stopped by the owner."),
        "another hold stays as it is"
    );

    // Moving the row into another run clears a stale hold reason with its task.
    s.set_agent_hold(&held, AgentState::Paused, "Paused for a reason of the last run.").await.unwrap();
    let next = s.new_run("p").await.unwrap();
    s.ensure_configured_agent(NewAgent {
        id: held.clone(),
        run_id: next.id,
        cluster: "build".into(),
        role: "builder".into(),
    })
    .await
    .unwrap();
    let row = s.agent(&held).await.unwrap().unwrap();
    assert_eq!(
        (row.run_id, row.state, row.task_id, row.paused_reason.as_str()),
        (next.id, AgentState::Idle, None, ""),
        "a cross-run move clears the stale paused reason"
    );
}

#[tokio::test]
async fn create_extra_agent_counts_active_and_retired_rows_and_skips_ids_of_other_runs() {
    let (_d, s, run) = with_agent().await;
    assert_eq!(
        s.create_extra_agent(run, "build", "builder", "builder", 2).await.unwrap().as_deref(),
        Some("builder-02")
    );
    assert_eq!(
        s.create_extra_agent(run, "build", "builder", "builder", 2).await.unwrap().as_deref(),
        Some("builder-03")
    );
    assert_eq!(s.create_extra_agent(run, "build", "builder", "builder", 2).await.unwrap(), None);
    assert!(s.retire_extra_agent("builder-02").await.unwrap());
    assert_eq!(
        s.create_extra_agent(run, "build", "builder", "builder", 2).await.unwrap(),
        None,
        "retired extra rows still count against max_extra"
    );

    let other = s.current_run("other").await.unwrap().id;
    assert_ne!(other, run);
    assert_eq!(
        s.create_owner_agent(other, "build", "builder", "builder").await.unwrap(),
        "builder-04",
        "an owner agent skips the ids another run holds"
    );
    assert_eq!(
        s.create_extra_agent(other, "build", "builder", "builder", 5).await.unwrap().as_deref(),
        Some("builder-05")
    );
    assert_eq!(s.agent("builder-02").await.unwrap().unwrap().origin, AgentOrigin::Extra);
    assert_eq!(s.agent("builder-03").await.unwrap().unwrap().origin, AgentOrigin::Extra);
    assert_eq!(s.agent("builder-04").await.unwrap().unwrap().origin, AgentOrigin::Owner);
    assert_eq!(s.agent("builder-05").await.unwrap().unwrap().origin, AgentOrigin::Extra);
    let rows: Vec<String> = s.agents(run).await.unwrap().into_iter().map(|a| a.id).collect();
    assert_eq!(rows, ["builder-01", "builder-02", "builder-03"], "the old run's rows stay untouched");
}

#[tokio::test]
async fn retire_extra_agent_refuses_base_owner_held_busy_and_open_session_rows_and_keeps_history() {
    let (_d, s, run) = with_agent().await;
    assert!(!s.retire_extra_agent("builder-01").await.unwrap(), "configured rows never retire");
    let owner = s.create_owner_agent(run, "build", "builder", "builder").await.unwrap();
    assert_eq!(owner, "builder-02");
    assert!(!s.retire_extra_agent(&owner).await.unwrap(), "owner rows never retire");
    let extra = s.create_extra_agent(run, "build", "builder", "builder", 5).await.unwrap().unwrap();
    assert_eq!(extra, "builder-03");

    s.set_agent_hold(&extra, AgentState::Paused, "owner").await.unwrap();
    assert!(!s.retire_extra_agent(&extra).await.unwrap(), "a paused row never retires");
    s.set_agent_hold(&extra, AgentState::Idle, "").await.unwrap();
    s.set_agent_work(&extra, Some("T-001"), Some("w-1")).await.unwrap();
    assert!(!s.retire_extra_agent(&extra).await.unwrap(), "a row naming a task never retires");
    s.set_agent_work(&extra, None, None).await.unwrap();

    // An idle extra that owns a sent-back task is pinned: retirement would leave that task's
    // owner stopped. Once the task moves on, retirement is allowed again.
    let task = crate::NewTask {
        key: "t".into(),
        cluster: "build".into(),
        title: "Sent back".into(),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: crate::TaskData { done_test: "t".into(), files: vec!["src/**".into()], ..crate::TaskData::default() },
    };
    s.add_tasks(run, vec![task]).await.unwrap().unwrap();
    s.set_task_state("T-001", crate::TaskState::SentBack, Some(Some(extra.as_str()))).await.unwrap();
    assert!(!s.retire_extra_agent(&extra).await.unwrap(), "the owner of a sent-back task never retires");
    s.set_task_state("T-001", crate::TaskState::Gate, None).await.unwrap();
    assert!(!s.retire_extra_agent(&extra).await.unwrap(), "nor the owner of a task the gate may still send back");
    s.set_task_state("T-001", crate::TaskState::Merged, None).await.unwrap();
    assert!(s.retire_extra_agent(&extra).await.unwrap(), "a merged task no longer pins its former owner");
    // Put the row back where a later session would find it: retire again is refused, and the
    // open-session guard below is tested on a fresh extra.
    let extra = s.create_extra_agent(run, "build", "builder", "builder", 5).await.unwrap().unwrap();

    let session = s.start_agent_session(&extra, "task", Some("T-001"), "packet").await.unwrap();
    assert!(!s.retire_extra_agent(&extra).await.unwrap(), "an open latest session blocks retirement");
    s.put_message(&extra, session, 1, "m1", Some("qwen")).await.unwrap();
    s.put_checkpoint(&extra, session, 1, "summary").await.unwrap();
    s.end_agent_session(&extra, session, "finished").await.unwrap();

    assert!(s.retire_extra_agent(&extra).await.unwrap());
    let row = s.agent(&extra).await.unwrap().unwrap();
    assert_eq!(
        (row.state, row.paused_reason.as_str(), row.worker_id.as_deref(), row.origin),
        (AgentState::Stopped, POOL_RETIRED_REASON, None, AgentOrigin::Extra)
    );
    assert!(row.is_retired());
    assert_eq!(row.session, 1);
    let kept = s.agent_session(&extra, session).await.unwrap().unwrap();
    assert_eq!(
        (kept.messages.len(), kept.checkpoint, kept.ended.as_str()),
        (2, Some((1, "summary".into())), "finished"),
        "sessions, messages and checkpoints stay on the retired row"
    );
    assert!(!s.retire_extra_agent(&extra).await.unwrap(), "a retired row refuses a second retirement");
}

#[tokio::test]
async fn reactivate_extra_agent_clears_the_retired_hold_and_workspaces_and_can_change_cluster() {
    let (_d, s, run) = with_agent().await;
    let extra = s.create_extra_agent(run, "build", "builder", "builder", 5).await.unwrap().unwrap();
    s.set_agent_data(&extra, "workspaces", &serde_json::json!({"T-001": "/w/agents/builder-02/T-001"})).await.unwrap();
    s.add_agent_turn(&extra).await.unwrap();
    s.add_agent_turn(&extra).await.unwrap();
    let session = s.start_agent_session(&extra, "task", None, "packet").await.unwrap();
    s.end_agent_session(&extra, session, "finished").await.unwrap();
    assert!(s.retire_extra_agent(&extra).await.unwrap());

    assert!(s.reactivate_extra_agent(&extra, "research", "researcher").await.unwrap());
    let row = s.agent(&extra).await.unwrap().unwrap();
    assert_eq!(
        (row.cluster.as_str(), row.role.as_str(), row.state, row.paused_reason.as_str()),
        ("research", "researcher", AgentState::Idle, "")
    );
    assert_eq!((row.worker_id.as_deref(), row.task_id.as_deref(), row.session, row.turns), (None, None, 1, 2));
    assert!(row.data.get("workspaces").is_none(), "stale checkout paths are cleared");
    assert!(!row.is_retired());

    assert!(
        !s.reactivate_extra_agent(&extra, "build", "builder").await.unwrap(),
        "an active extra is not re-activated"
    );
    assert!(
        !s.reactivate_extra_agent("builder-01", "build", "builder").await.unwrap(),
        "configured rows are not re-activated"
    );
    let owner = s.create_owner_agent(run, "build", "builder", "builder").await.unwrap();
    assert!(!s.reactivate_extra_agent(&owner, "build", "builder").await.unwrap(), "owner rows are not re-activated");
}
