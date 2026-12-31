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

use crate::panel::{ApiRoutes, PanelState};
use axum::Router;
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
    api_routes().into_router()
}

/// The run's panel routes, with the `(method, path)` pairs they register.
pub(crate) fn api_routes() -> ApiRoutes<PanelState> {
    ApiRoutes::new()
        .get("/api/agents", agents)
        .post("/api/agents", new_agent)
        .get("/api/agents/{id}", agent)
        .post("/api/agents/{id}/pause", pause_agent)
        .post("/api/agents/{id}/resume", resume_agent)
        .post("/api/agents/{id}/stop", stop_agent)
        .post("/api/agents/{id}/restart", restart_agent)
        .post("/api/agents/{id}/message", message_agent)
        .post("/api/clusters/{id}/pause", pause_cluster)
        .post("/api/decisions/{id}", decide)
        .get("/api/tasks", tasks)
        .post("/api/tasks", add_task)
        .get("/api/tasks/{id}", task)
        .post("/api/tasks/{id}/priority", set_priority)
        .post("/api/tasks/{id}/reassign", reassign)
        .post("/api/tasks/{id}/retire", retire)
        .post("/api/tasks/{id}/split", split)
        .post("/api/tasks/{id}/lease/narrow", narrow_lease)
        .post("/api/tasks/{id}/lease/release", release_lease)
        .get("/api/brief", read_brief)
        .post("/api/brief", replace_brief)
        .post("/api/brief/agree", agree)
        .get("/api/wave", read_wave)
        .post("/api/wave", begin_wave)
        .get("/api/outcomes", outcomes)
        .post("/api/outcomes/{id}", put_outcome)
        .post("/api/outcomes/{id}/state", outcome_state)
        .post("/api/outcomes/{id}/answer", answer_outcome)
        .get("/api/progress", progress)
        .get("/api/findings", findings)
        .get("/api/specialists", specialists)
        .post("/api/recipe", put_recipe)
        .post("/api/run/prove", prove_now)
        .get("/api/notes", notes)
        .get("/api/status", status)
        // Project-scoped aliases for the same run endpoints.
        .get("/api/projects/{project}/agents", agents)
        .post("/api/projects/{project}/agents", new_agent)
        .get("/api/projects/{project}/agents/{id}", agent)
        .post("/api/projects/{project}/agents/{id}/pause", pause_agent)
        .post("/api/projects/{project}/agents/{id}/resume", resume_agent)
        .post("/api/projects/{project}/agents/{id}/stop", stop_agent)
        .post("/api/projects/{project}/agents/{id}/restart", restart_agent)
        .post("/api/projects/{project}/agents/{id}/message", message_agent)
        .post("/api/projects/{project}/clusters/{id}/pause", pause_cluster)
        .post("/api/projects/{project}/decisions/{id}", decide)
        .get("/api/projects/{project}/tasks", tasks)
        .post("/api/projects/{project}/tasks", add_task)
        .get("/api/projects/{project}/tasks/{id}", task)
        .post("/api/projects/{project}/tasks/{id}/priority", set_priority)
        .post("/api/projects/{project}/tasks/{id}/reassign", reassign)
        .post("/api/projects/{project}/tasks/{id}/retire", retire)
        .post("/api/projects/{project}/tasks/{id}/split", split)
        .post("/api/projects/{project}/tasks/{id}/lease/narrow", narrow_lease)
        .post("/api/projects/{project}/tasks/{id}/lease/release", release_lease)
        .get("/api/projects/{project}/brief", read_brief)
        .post("/api/projects/{project}/brief", replace_brief)
        .post("/api/projects/{project}/brief/agree", agree)
        .get("/api/projects/{project}/reading", read_record)
        .get("/api/projects/{project}/reading/requests", read_requests)
        .post("/api/projects/{project}/reading/release", release_site)
        .get("/api/projects/{project}/wave", read_wave)
        .post("/api/projects/{project}/wave", begin_wave)
        .get("/api/projects/{project}/outcomes", outcomes)
        .post("/api/projects/{project}/outcomes/{id}", put_outcome)
        .post("/api/projects/{project}/outcomes/{id}/state", outcome_state)
        .post("/api/projects/{project}/outcomes/{id}/answer", answer_outcome)
        .get("/api/projects/{project}/progress", progress)
        .get("/api/projects/{project}/findings", findings)
        .get("/api/projects/{project}/specialists", specialists)
        .post("/api/projects/{project}/recipe", put_recipe)
        .post("/api/projects/{project}/run/prove", prove_now)
        .get("/api/projects/{project}/notes", notes)
        .get("/api/projects/{project}/status", status)
}
