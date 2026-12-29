//! An agent changes its state, its worker and its cluster only when it may.

use super::*;
use crate::AgentOrigin;
use crate::agents::testkit::with_agent;
use crate::agents::{AgentRow, NewAgent};
use crate::testing::store;

/// The agent does not wait for the disk, and who listens hears of it only once it is there.
#[tokio::test]
async fn what_an_agent_does_is_told_when_it_is_stored() {
    let (_dir, s) = store().await;
    let run = s.current_run("p").await.unwrap().id;
    let new = NewAgent { id: "builder-01".into(), run_id: run, cluster: "build".into(), role: "builder".into() };
    s.upsert_agent(new).await.unwrap();
    for n in 0..20 {
        let (tell, told) = tokio::sync::oneshot::channel();
        let doing = format!("shell: {n}");
        s.note_agent_activity("builder-01", AgentState::Tool, &doing, move |noted| {
            let _ = tell.send(noted.is_ok());
        })
        .await
        .unwrap();
        assert!(told.await.unwrap());
        let a = s.agent("builder-01").await.unwrap().unwrap();
        assert_eq!((a.state, a.doing), (AgentState::Tool, doing));
    }
}

#[tokio::test]
async fn an_agent_is_created_idle_and_changes_state() {
    let (_d, s, run) = with_agent().await;
    let a = s.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((a.state, a.run_id, a.session, a.origin), (AgentState::Idle, run, 0, AgentOrigin::Configured));
    s.set_agent_activity("builder-01", AgentState::Tool, "shell: pytest").await.unwrap();
    s.set_agent_work("builder-01", Some("T-001"), Some("w-02")).await.unwrap();
    // Not waited for, but there before what is written next.
    s.add_agent_turn("builder-01").await.unwrap();
    s.set_agent_data("builder-01", "status", &serde_json::json!({"done": "x"})).await.unwrap();
    let a = s.agent("builder-01").await.unwrap().unwrap();
    assert_eq!(
        (a.state, a.doing.as_str(), a.task_id.as_deref(), a.worker_id.as_deref()),
        (AgentState::Tool, "shell: pytest", Some("T-001"), Some("w-02"))
    );
    assert_eq!(a.data["status"]["done"], "x");
    assert_eq!(a.turns, 1);
    assert_eq!(s.agents(run).await.unwrap().len(), 1);
    let short = AgentRow { doing: String::new(), data: Value::Null, ..a };
    assert_eq!(s.agents_in_short(run).await.unwrap(), [(short, String::new())], "its task is not there");
}

#[tokio::test]
async fn what_an_agent_told_of_a_task_does_not_stand_beside_its_next_one() {
    let (_d, s, _) = with_agent().await;
    let told = async || s.agent("builder-01").await.unwrap().unwrap().data.get("status").cloned();
    let status = serde_json::json!({"done": "the login works", "task": "T-001"});
    s.set_agent_work("builder-01", Some("T-001"), None).await.unwrap();
    s.set_agent_data("builder-01", "status", &status).await.unwrap();
    s.set_agent_data("builder-01", "layers", &serde_json::json!({"role": 7})).await.unwrap();
    s.set_agent_work("builder-01", None, None).await.unwrap();
    s.set_agent_work("builder-01", Some("T-001"), None).await.unwrap();
    assert_eq!(told().await, Some(status), "it came back to the same task");
    s.set_agent_work("builder-01", Some("T-002"), None).await.unwrap();
    assert_eq!(told().await, None);
    assert_eq!(s.agent("builder-01").await.unwrap().unwrap().data["layers"]["role"], 7, "the rest stays");
    s.set_agent_data("builder-01", "status", &serde_json::json!("text of old times")).await.unwrap();
    s.set_agent_work("builder-01", Some("T-003"), None).await.unwrap();
    assert_eq!(told().await, None, "whose that is nobody knows");
}

#[tokio::test]
async fn only_an_agent_without_a_task_is_taken_off_its_worker() {
    let (_d, s, _) = with_agent().await;
    assert!(!s.unplace_agent("builder-01").await.unwrap(), "it has no worker yet");
    s.set_agent_work("builder-01", Some("T-001"), Some("w-02")).await.unwrap();
    assert!(!s.unplace_agent("builder-01").await.unwrap(), "its checkout is on that worker");
    s.set_agent_work("builder-01", None, None).await.unwrap();
    assert!(s.unplace_agent("builder-01").await.unwrap());
    assert_eq!(s.agent("builder-01").await.unwrap().unwrap().worker_id, None);
}

#[tokio::test]
async fn only_an_idle_agent_without_a_task_moves_to_another_cluster() {
    let (_d, s, _) = with_agent().await;
    s.set_agent_data("builder-01", "workspaces", &serde_json::json!({"T-001": "/w/agents/builder-01/T-001"}))
        .await
        .unwrap();
    assert!(s.reassign_idle_agent("builder-01", "research", "researcher").await.unwrap());
    let a = s.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((a.cluster.as_str(), a.role.as_str()), ("research", "researcher"));
    assert!(a.data.get("workspaces").is_none(), "stale checkout paths are cleared");

    // A paused agent and one that still names a task never move.
    s.set_agent_hold("builder-01", AgentState::Paused, "owner").await.unwrap();
    assert!(!s.reassign_idle_agent("builder-01", "build", "builder").await.unwrap());
    s.set_agent_hold("builder-01", AgentState::Idle, "").await.unwrap();
    s.set_agent_work("builder-01", Some("T-001"), Some("w-1")).await.unwrap();
    assert!(!s.reassign_idle_agent("builder-01", "build", "builder").await.unwrap());
    assert_eq!(s.agent("builder-01").await.unwrap().unwrap().cluster, "research");
}

/// Two agents stayed paused for over an hour instead of 45 minutes: three restarts had begun the time anew.
#[tokio::test]
async fn a_pause_knows_since_when_it_is() {
    let (_d, s, _) = with_agent().await;
    let since = async || s.agent("builder-01").await.unwrap().unwrap().paused_at();
    assert_eq!(since().await, None);
    s.set_agent_hold("builder-01", AgentState::Paused, "overseer: stuck").await.unwrap();
    let began = since().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    // The same again, as after a restart, changes nothing, nor does what else happens to it.
    s.set_agent_hold("builder-01", AgentState::Paused, "overseer: stuck").await.unwrap();
    s.set_agent_work("builder-01", None, Some("w-2")).await.unwrap();
    assert_eq!(since().await, Some(began));
    s.set_agent_hold("builder-01", AgentState::Paused, "Paused by the owner.").await.unwrap();
    assert!(since().await.unwrap() > began, "another reason is another pause");
    s.set_agent_hold("builder-01", AgentState::Idle, "").await.unwrap();
    assert_eq!(since().await, None);
}

#[tokio::test]
async fn a_hold_outlasts_the_activity_of_a_session_winding_down() {
    let (_d, s, _) = with_agent().await;
    s.set_agent_hold("builder-01", AgentState::Paused, "Paused by the owner.").await.unwrap();
    s.set_agent_activity("builder-01", AgentState::Tool, "shell: pytest").await.unwrap();
    let a = s.agent("builder-01").await.unwrap().unwrap();
    assert_eq!((a.state, a.paused_reason.as_str()), (AgentState::Paused, "Paused by the owner."));
    s.set_agent_hold("builder-01", AgentState::Idle, "").await.unwrap();
    s.set_agent_activity("builder-01", AgentState::Thinking, "qwen").await.unwrap();
    assert_eq!(s.agent("builder-01").await.unwrap().unwrap().state, AgentState::Thinking);
}
