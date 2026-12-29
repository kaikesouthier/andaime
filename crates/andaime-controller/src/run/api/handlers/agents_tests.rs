use super::*;
use andaime_store::AgentRow as StoredAgent;
use serde_json::json;

#[test]
fn only_a_pause_or_stop_from_the_panel_is_the_owners_hold() {
    let agent = |state, reason: &str| StoredAgent {
        id: "builder-01".into(),
        run_id: 1,
        cluster: "store".into(),
        role: "builder".into(),
        state,
        updated_at: 0,
        worker_id: None,
        task_id: None,
        doing: String::new(),
        turns: 0,
        session: 0,
        paused_reason: reason.into(),
        data: json!({}),
        origin: andaime_store::AgentOrigin::Configured,
    };
    assert!(held_by_owner(&agent(AgentState::Stopped, OWNER_STOPPED)));
    assert!(held_by_owner(&agent(AgentState::Paused, OWNER_PAUSED)));
    assert!(held_by_owner(&agent(AgentState::Paused, CLUSTER_PAUSED)));
    assert!(!held_by_owner(&agent(AgentState::Paused, "overseer: loops")));
    assert!(!held_by_owner(&agent(AgentState::Paused, "watchdogs: stuck")));
    assert!(!held_by_owner(&agent(AgentState::Idle, "")));
}
