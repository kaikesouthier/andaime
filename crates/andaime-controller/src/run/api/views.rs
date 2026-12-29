//! The panel's views: the JSON shapes the panel reads and the builders that fill them.

mod agents;
mod gate;
mod status;
mod tasks;

pub(crate) use self::agents::bad_turns;
pub use self::agents::{
    AgentCounts, AgentDetail, AgentRow, AgentsPage, BadKindCount, BadTurns, LastCall, Layer, StatusBlock, Streams,
    agent_detail, agents_page,
};
pub use self::gate::{CheckState, GateRow, GateView};
pub use self::status::{GateLine, RunStatus, Status, status_now};
pub use self::tasks::{
    HistoryLine, Rate, TaskCounts, TaskDetail, TaskKind, TaskPage, TaskRow, TasksPage, task_detail, tasks_page,
    tasks_page_at,
};
pub(super) use self::tasks::{TaskList, task_detail_of, tasks_page_of};
use super::super::RunCtx;
use super::super::plan::CONTROL_CLUSTER;
use crate::panel::PanelState;
use andaime_agent::{Role, SchedulerSnapshot};
use andaime_store::AgentState;
use serde_json::Value;

/// `store-front` as `Store front`.
fn title_case(id: &str) -> String {
    let spaced = id.replace(['-', '_'], " ");
    let mut chars = spaced.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

pub(super) fn cluster_name(id: &str) -> String {
    if id == CONTROL_CLUSTER { "Center".to_owned() } else { title_case(id) }
}

pub(crate) fn parse_role(role: &str) -> Option<Role> {
    serde_json::from_value(Value::String(role.to_owned())).ok()
}

pub(crate) fn role_label(role: &str) -> String {
    parse_role(role).map_or_else(|| title_case(role), |r| r.label().to_owned())
}

/// Busiest first: the order of the Agents list.
pub(crate) fn state_rank(state: AgentState) -> u8 {
    match state {
        AgentState::Thinking => 0,
        AgentState::Tool => 1,
        AgentState::Queued => 2,
        AgentState::Paused => 3,
        AgentState::Idle => 4,
        AgentState::Stopped => 5,
    }
}

/// The scheduler's pools, one per provider account. Without the run's providers (in tests)
/// the queue is empty and the streams count the agents a model is answering.
fn pools(st: &PanelState, project: &str) -> Vec<SchedulerSnapshot> {
    st.projects.models(project).map(|m| m.schedulers()).unwrap_or_default()
}

pub(crate) fn cluster_of<'a>(ctx: &'a RunCtx, id: &str) -> Option<&'a super::super::Cluster> {
    ctx.settings.clusters.iter().find(|c| c.id == id)
}

#[cfg(test)]
#[path = "views_tests.rs"]
mod tests;
