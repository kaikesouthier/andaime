//! The panel's endpoints and live messages for a run: the Agents page, the Tasks and merge gate
//! page, the shared notes, and what `andaime status` prints. The JSON shapes are the panel's
//! contract: snake_case fields, times in Unix milliseconds.
//!
//! With no run configured (`PanelState::run` is `None`) every read answers empty, so the pages
//! show their empty states, and every change is refused.
//!
//! Changes record an event and tell the run's other parts through [`RunEvent`](super::RunEvent)s.
//! The owner's agent actions go through the run's [supervisor](super::supervisor::Supervisor), so
//! they reach live sessions: a pause stops a session at its next turn boundary, a stop or a
//! reassign stops it at once, a resume carries on the agent's task in a new session (refused
//! with 409 while another task holds an overlapping file lease at that moment) and a message
//! lands in the session's inbox. Without a supervisor (the API tested alone) they change the
//! store only.

mod brief;
mod demo;
mod handlers;
mod live;
mod outcomes;
mod read;
mod reading;
mod results;
mod views;
mod wave;

pub(crate) use handlers::{CLUSTER_PAUSED, held_by_owner, owner_hold_reason};
pub use live::{Watch, WatchPage, next_event, parse_watch, watch_messages};
pub(crate) use read::{agent_data, agents_data, notes_data, status_data, task_data, tasks_data};
pub(crate) use views::bad_turns;
pub use views::{
    AgentCounts, AgentDetail, AgentRow, AgentsPage, BadKindCount, BadTurns, CheckState, GateLine, GateRow, GateView,
    HistoryLine, LastCall, Layer, Rate, RunStatus, Status, StatusBlock, Streams, TaskCounts, TaskDetail, TaskKind,
    TaskPage, TaskRow, TasksPage, agent_detail, agents_page, status_now, task_detail, tasks_page, tasks_page_at,
};
pub(super) use views::{cluster_of, parse_role, role_label, state_rank};

use crate::panel::PanelState;
use axum::Router;
use axum::routing::{get, post};
use brief::{agree, read_brief, replace_brief};
use handlers::{
    add_task, decide, message_agent, narrow_lease, new_agent, pause_agent, pause_cluster, reassign, release_lease,
    restart_agent, resume_agent, retire, set_priority, split, stop_agent,
};
use outcomes::{answer_outcome, outcome_state, outcomes, prove_now, put_outcome, put_recipe, specialists};
use read::{agent, agents, notes, status, task, tasks};
use reading::{read_record, read_requests, release_site};
use results::{findings, progress};
use wave::{begin_wave, read_wave};

/// Gate rows the Tasks page lists, newest first.
const GATE_ROWS: u32 = 20;
/// Tasks one page of the Tasks page lists, at most: the first page unless the client asks for
/// another with `?offset=`.
const TASK_PAGE: usize = 500;
/// History lines a task's detail shows.
const HISTORY: u32 = 50;
/// Notes one search returns.
const NOTES: u32 = 50;
/// Lines of a tool call's output the agent's detail shows.
const OUTPUT_LINES: usize = 12;
/// The longest owner's message to an agent, in characters.
const MAX_MESSAGE_CHARS: usize = 4000;

/// The run's panel routes.
pub fn routes() -> Router<PanelState> {
    Router::new()
        .route("/api/agents", get(agents).post(new_agent))
        .route("/api/agents/{id}", get(agent))
        .route("/api/agents/{id}/pause", post(pause_agent))
        .route("/api/agents/{id}/resume", post(resume_agent))
        .route("/api/agents/{id}/stop", post(stop_agent))
        .route("/api/agents/{id}/restart", post(restart_agent))
        .route("/api/agents/{id}/message", post(message_agent))
        .route("/api/clusters/{id}/pause", post(pause_cluster))
        .route("/api/decisions/{id}", post(decide))
        .route("/api/tasks", get(tasks).post(add_task))
        .route("/api/tasks/{id}", get(task))
        .route("/api/tasks/{id}/priority", post(set_priority))
        .route("/api/tasks/{id}/reassign", post(reassign))
        .route("/api/tasks/{id}/retire", post(retire))
        .route("/api/tasks/{id}/split", post(split))
        .route("/api/tasks/{id}/lease/narrow", post(narrow_lease))
        .route("/api/tasks/{id}/lease/release", post(release_lease))
        .route("/api/brief", get(read_brief).post(replace_brief))
        .route("/api/brief/agree", post(agree))
        .route("/api/wave", get(read_wave).post(begin_wave))
        .route("/api/outcomes", get(outcomes))
        .route("/api/outcomes/{id}", post(put_outcome))
        .route("/api/outcomes/{id}/state", post(outcome_state))
        .route("/api/outcomes/{id}/answer", post(answer_outcome))
        .route("/api/progress", get(progress))
        .route("/api/findings", get(findings))
        .route("/api/specialists", get(specialists))
        .route("/api/recipe", post(put_recipe))
        .route("/api/run/prove", post(prove_now))
        .route("/api/notes", get(notes))
        .route("/api/status", get(status))
        // Project-scoped aliases for the same run endpoints.
        .route("/api/projects/{project}/agents", get(agents).post(new_agent))
        .route("/api/projects/{project}/agents/{id}", get(agent))
        .route("/api/projects/{project}/agents/{id}/pause", post(pause_agent))
        .route("/api/projects/{project}/agents/{id}/resume", post(resume_agent))
        .route("/api/projects/{project}/agents/{id}/stop", post(stop_agent))
        .route("/api/projects/{project}/agents/{id}/restart", post(restart_agent))
        .route("/api/projects/{project}/agents/{id}/message", post(message_agent))
        .route("/api/projects/{project}/clusters/{id}/pause", post(pause_cluster))
        .route("/api/projects/{project}/decisions/{id}", post(decide))
        .route("/api/projects/{project}/tasks", get(tasks).post(add_task))
        .route("/api/projects/{project}/tasks/{id}", get(task))
        .route("/api/projects/{project}/tasks/{id}/priority", post(set_priority))
        .route("/api/projects/{project}/tasks/{id}/reassign", post(reassign))
        .route("/api/projects/{project}/tasks/{id}/retire", post(retire))
        .route("/api/projects/{project}/tasks/{id}/split", post(split))
        .route("/api/projects/{project}/tasks/{id}/lease/narrow", post(narrow_lease))
        .route("/api/projects/{project}/tasks/{id}/lease/release", post(release_lease))
        .route("/api/projects/{project}/brief", get(read_brief).post(replace_brief))
        .route("/api/projects/{project}/brief/agree", post(agree))
        .route("/api/projects/{project}/reading", get(read_record))
        .route("/api/projects/{project}/reading/requests", get(read_requests))
        .route("/api/projects/{project}/reading/release", post(release_site))
        .route("/api/projects/{project}/wave", get(read_wave).post(begin_wave))
        .route("/api/projects/{project}/outcomes", get(outcomes))
        .route("/api/projects/{project}/outcomes/{id}", post(put_outcome))
        .route("/api/projects/{project}/outcomes/{id}/state", post(outcome_state))
        .route("/api/projects/{project}/outcomes/{id}/answer", post(answer_outcome))
        .route("/api/projects/{project}/progress", get(progress))
        .route("/api/projects/{project}/findings", get(findings))
        .route("/api/projects/{project}/specialists", get(specialists))
        .route("/api/projects/{project}/recipe", post(put_recipe))
        .route("/api/projects/{project}/run/prove", post(prove_now))
        .route("/api/projects/{project}/notes", get(notes))
        .route("/api/projects/{project}/status", get(status))
}
