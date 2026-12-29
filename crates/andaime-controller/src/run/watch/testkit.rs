//! A vote and a flagged agent, for the tests of this folder.

use super::rules::{Flag, Rule};
use crate::run::plan::testkit::call_answer;
use andaime_store::{AgentRow, AgentState};
use serde_json::json;

pub(super) fn vote(decision: &str) -> crate::run::plan::testkit::Answer {
    call_answer(&[("v", "vote", json!({"decision": decision, "reason": format!("it should {decision}")}))])
}

pub(super) fn flagged() -> (AgentRow, Flag) {
    let agent = AgentRow {
        id: "builder-01".into(),
        run_id: 1,
        cluster: "core".into(),
        role: "builder".into(),
        state: AgentState::Thinking,
        updated_at: 0,
        worker_id: None,
        task_id: Some("T-001".into()),
        doing: "pytest".into(),
        turns: 9,
        session: 1,
        paused_reason: String::new(),
        data: json!({}),
        origin: andaime_store::AgentOrigin::Configured,
    };
    (agent, Flag { rule: Rule::RepeatedError, detail: "`read` failed 3 times".into() })
}
