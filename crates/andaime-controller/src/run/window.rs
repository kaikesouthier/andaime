//! The panel's floating windows: what one agent is doing, read along from its current session,
//! and which agents a worker holds. Both are polled while their window is open, so they read
//! little: the transcript only the messages after the reader's last (`?after=`), the worker its
//! own agents.
//!
//! The system prompt is not stored with a session (layers 1 to 3 are the same for every agent
//! of a role and cluster), so the transcript rebuilds it from the role card and the cluster's
//! current playbook. Reasoning is stored with each assistant message when the provider sent
//! any, and shown as it is.
//!
//! The pictures a tool returned come with its result by name, for `GET /api/pictures/{file}`.
//!
//! While the agent's model answers, the transcript also carries the turn in flight (`live`): the
//! reasoning, the text and the tool calls streamed so far, from memory (`super::live`), until
//! the turn is stored and comes as an entry instead.

use super::api::{cluster_of, parse_role, role_label, state_rank};
use super::live::LiveTurn;
use super::skills;
use crate::auth::{AgentRead, Auth, ResolvedProject, SystemFleetRead};
use crate::panel::{ApiError, ApiRoutes, DemoQuery, PanelState};
use andaime_agent::{Role, system_prompt};
use andaime_core::{ChatMessage, ContentPart, Picture};
use andaime_proto::Capabilities;
use andaime_store::{AgentState, SessionTail, StoreError};
use axum::extract::{Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;

/// Bytes of one text field an answer holds at most; a longer one keeps its start and its end.
pub const FIELD_CAP: usize = 16 * 1024;
/// Entries one transcript answer holds at most: the newest.
pub const MAX_ENTRIES: u32 = 500;

/// The panel's sample answers, `{ "transcript": ..., "workers": { "<id>": ... } }`
/// (`panel/demo/windows.json`), served for `?demo=1`.
const DEMO_WINDOWS: &str = include_str!("../../../../panel/demo/windows.json");

/// The windows' routes, merged into the run's.
pub fn routes() -> Router<PanelState> {
    api_routes().into_router()
}

/// The windows' routes, with the `(method, path)` pairs they register.
pub(crate) fn api_routes() -> ApiRoutes<PanelState> {
    ApiRoutes::new()
        .get("/api/agents/{id}/messages", agent_messages)
        .get("/api/projects/{project}/agents/{id}/messages", agent_messages)
        .get("/api/pictures/{file}", picture)
        .get("/api/workers/{id}/agents", worker_agents)
}

// ---- an agent's transcript ---------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryRole {
    System,
    User,
    Assistant,
    Tool,
}

/// A tool call an assistant message made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CallEntry {
    pub id: String,
    pub name: String,
    /// As the model wrote them, capped.
    pub arguments: String,
}

/// A picture a tool returned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PictureEntry {
    /// Its name in `/api/pictures/{file}`. It may be gone by the time it is asked for.
    pub file: String,
    pub label: String,
}

/// One entry of the transcript.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Entry {
    /// The message's seq; -1 for the system prompt, which is not stored, and the seq the live
    /// turns start at for the checkpoint.
    pub seq: i64,
    /// When it was stored; `None` for the system prompt and the checkpoint.
    pub at: Option<i64>,
    pub role: EntryRole,
    /// `System prompt`, `Task packet`, `Checkpoint` or `Unreadable message`; empty for the
    /// conversation's own messages.
    pub title: String,
    /// Shown folded at first.
    pub folded: bool,
    pub text: String,
    /// The model's reasoning, when the provider sent any.
    pub reasoning: Option<String>,
    pub calls: Vec<CallEntry>,
    /// The call a tool result answers.
    pub call_id: Option<String>,
    /// The tool of that call, when the call is known.
    pub tool: Option<String>,
    /// The pictures a tool result came with.
    pub pictures: Vec<PictureEntry>,
}

/// `GET /api/agents/{id}/messages`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Transcript {
    pub agent: String,
    /// `Builder`, `Overseer`, `Plan master`.
    pub role: String,
    /// The latest session; 0 before the first.
    pub session: u32,
    /// `task`, `plan`, `review`; empty before the first session.
    pub kind: String,
    pub task: Option<String>,
    pub state: AgentState,
    pub doing: String,
    /// A model is answering it or one of its tools runs.
    pub mid_turn: bool,
    /// How the session ended; empty while it is open.
    pub ended: String,
    pub started_at: Option<i64>,
    /// Entries after `after` the cap of [`MAX_ENTRIES`] left out: the oldest of them.
    pub skipped: u64,
    pub entries: Vec<Entry>,
    /// The turn the model is answering now, as far as it streamed; `None` between turns.
    pub live: Option<LiveTurn>,
}

/// Byte `i` of `text`, or the char boundary before it.
fn floor_boundary(text: &str, i: usize) -> usize {
    (0..=i.min(text.len())).rev().find(|&b| text.is_char_boundary(b)).unwrap_or(0)
}

/// `text` within about [`FIELD_CAP`] bytes: a longer one keeps its first three quarters and its
/// last quarter, and says how much was cut between them.
#[must_use]
pub fn cap(text: &str) -> String {
    if text.len() <= FIELD_CAP {
        return text.to_owned();
    }
    let head = floor_boundary(text, FIELD_CAP * 3 / 4);
    let tail = floor_boundary(text, text.len() - FIELD_CAP / 4);
    let cut = tail.saturating_sub(head);
    let (start, end) = (text.get(..head).unwrap_or_default(), text.get(tail..).unwrap_or_default());
    format!("{start}\n\n[… {} KB cut …]\n\n{end}", cut.div_ceil(1024))
}

fn user_text(content: &[ContentPart]) -> String {
    let parts: Vec<&str> = content
        .iter()
        .map(|p| match p {
            ContentPart::Text { text } => text.as_str(),
            ContentPart::Image { .. } | ContentPart::Picture(_) => "[image]",
        })
        .collect();
    cap(&parts.join("\n"))
}

fn entry(seq: i64, at: Option<i64>, role: EntryRole, title: &str, folded: bool, text: String) -> Entry {
    Entry {
        seq,
        at,
        role,
        title: title.to_owned(),
        folded,
        text,
        reasoning: None,
        calls: Vec::new(),
        call_id: None,
        tool: None,
        pictures: Vec::new(),
    }
}

/// The pictures of a result that have a file to show.
fn picture_entries(pictures: Vec<Picture>) -> Vec<PictureEntry> {
    pictures.into_iter().filter_map(|p| p.file.map(|file| PictureEntry { file, label: p.label })).collect()
}

/// The tools of the calls an assistant message made, by call id.
fn note_calls(message: &ChatMessage, names: &mut HashMap<String, String>) {
    if let ChatMessage::Assistant { tool_calls, .. } = message {
        for c in tool_calls {
            names.insert(c.id.clone(), c.name.clone());
        }
    }
}

/// A stored message as an entry. The packet (seq 0) may be stored as plain text; any other
/// message that is not a message shows as it is stored.
fn message_entry(seq: u64, at: i64, stored: &str, names: &mut HashMap<String, String>) -> Entry {
    let n = i64::try_from(seq).unwrap_or(i64::MAX);
    let Ok(message) = serde_json::from_str::<ChatMessage>(stored) else {
        return if seq == 0 {
            entry(n, Some(at), EntryRole::User, "Task packet", true, cap(stored))
        } else {
            entry(n, Some(at), EntryRole::System, "Unreadable message", true, cap(stored))
        };
    };
    note_calls(&message, names);
    match message {
        ChatMessage::User { content } => {
            let packet = seq == 0;
            entry(n, Some(at), EntryRole::User, if packet { "Task packet" } else { "" }, packet, user_text(&content))
        }
        ChatMessage::Assistant { reasoning, text, tool_calls } => Entry {
            reasoning: reasoning.filter(|r| !r.trim().is_empty()).map(|r| cap(&r)),
            calls: tool_calls
                .into_iter()
                .map(|c| CallEntry { id: c.id, name: c.name, arguments: cap(&c.arguments) })
                .collect(),
            ..entry(n, Some(at), EntryRole::Assistant, "", false, cap(text.as_deref().unwrap_or_default()))
        },
        ChatMessage::Tool { call_id, content, pictures } => Entry {
            tool: names.get(&call_id).cloned(),
            call_id: Some(call_id),
            pictures: picture_entries(pictures),
            ..entry(n, Some(at), EntryRole::Tool, "", false, cap(&content))
        },
    }
}

/// A session's tail as entries: the system prompt first when given, the checkpoint before the
/// turns it summarizes when the reader has not passed it.
#[must_use]
pub fn entries(tail: &SessionTail, after: Option<u64>, system: Option<&str>) -> Vec<Entry> {
    let mut names = HashMap::new();
    if let Some(m) = tail.asked.as_deref().and_then(|m| serde_json::from_str::<ChatMessage>(m).ok()) {
        note_calls(&m, &mut names);
    }
    let mut out = Vec::with_capacity(tail.messages.len() + 2);
    if let Some(s) = system {
        out.push(entry(-1, None, EntryRole::System, "System prompt", true, cap(s)));
    }
    let mut checkpoint = tail.checkpoint.as_ref().filter(|(seq, _)| after.is_none_or(|a| *seq > a));
    for (seq, at, stored) in &tail.messages {
        if let Some((cp, text)) = checkpoint.filter(|(cp, _)| seq >= cp && *seq > 0) {
            out.push(entry(
                i64::try_from(*cp).unwrap_or(i64::MAX),
                None,
                EntryRole::System,
                "Checkpoint",
                true,
                cap(text),
            ));
            checkpoint = None;
        }
        out.push(message_entry(*seq, *at, stored, &mut names));
    }
    if let Some((cp, text)) = checkpoint.filter(|_| !tail.messages.is_empty()) {
        out.push(entry(i64::try_from(*cp).unwrap_or(i64::MAX), None, EntryRole::System, "Checkpoint", true, cap(text)));
    }
    out
}

/// What `agent` is doing now, read along after `after` in session `session`; `None` if the run
/// has no such agent. In a session other than the agent's latest one the reader starts over.
///
/// # Errors
/// The store failed.
pub async fn transcript(
    st: &PanelState,
    project: &str,
    id: &str,
    session: Option<u32>,
    after: Option<i64>,
) -> Result<Option<Transcript>, StoreError> {
    let Some(ctx) = st.projects.run_ctx(project) else { return Ok(None) };
    let Some(a) = ctx.agent_called(id).await? else { return Ok(None) };
    let after = after.filter(|_| session.is_none_or(|s| s == a.session)).and_then(|n| u64::try_from(n).ok());
    // Room for the system prompt and the checkpoint.
    let tail =
        if a.session == 0 { None } else { ctx.store.session_tail(&a.id, a.session, after, MAX_ENTRIES - 2).await? };
    let system = match (&tail, parse_role(&a.role)) {
        (Some(_), Some(role)) if after.is_none() => {
            let task = match &tail.as_ref().and_then(|t| t.task_id.clone()) {
                Some(id) => ctx.store.task(id).await?,
                None => None,
            };
            let standards = match &task {
                Some(task) => skills::standards_of(&ctx, task, &[]).await,
                None => ctx.settings.standards.clone().filter(|_| role == Role::Planner),
            };
            let playbook = cluster_of(&ctx, &a.cluster).map(|c| &c.playbook);
            let both = playbook.map(|p| skills::with_standards(p, standards.as_ref())).or(standards);
            Some(system_prompt(role, both.as_ref()))
        }
        _ => None,
    };
    Ok(Some(Transcript {
        role: role_label(&a.role),
        session: a.session,
        kind: tail.as_ref().map(|t| t.kind.clone()).unwrap_or_default(),
        task: tail.as_ref().and_then(|t| t.task_id.clone()),
        mid_turn: matches!(a.state, AgentState::Thinking | AgentState::Tool),
        state: a.state,
        doing: a.doing,
        ended: tail.as_ref().map(|t| t.ended.clone()).unwrap_or_default(),
        started_at: tail.as_ref().map(|t| t.started_at),
        skipped: tail.as_ref().map_or(0, |t| t.skipped),
        entries: tail.as_ref().map(|t| entries(t, after, system.as_deref())).unwrap_or_default(),
        // Only while it thinks: a turn left behind by a session that died is not in flight.
        live: (a.state == AgentState::Thinking).then(|| ctx.live.get(&a.id, a.session)).flatten(),
        agent: a.id,
    }))
}

// ---- a worker's agents -------------------------------------------------------------------------

/// An agent placed on a worker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WorkerAgent {
    pub id: String,
    pub role: String,
    pub state: AgentState,
    pub doing: String,
    pub task: Option<String>,
    /// The task's title; empty without a task.
    pub task_title: String,
    /// When its current session began: how long it has been on its task.
    pub since: Option<i64>,
}

/// `GET /api/workers/{id}/agents`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WorkerWindow {
    pub id: String,
    pub name: String,
    /// `online`, `draining`, `offline` or `revoked`.
    pub state: &'static str,
    /// `linux x86_64`, `8 CPUs`, `16 GB`, `4 slots`, `sandboxes`, its labels.
    pub facts: Vec<String>,
    /// Tool calls running now, from its last heartbeat.
    pub running: u32,
    pub slots: u32,
    /// Busiest first.
    pub agents: Vec<WorkerAgent>,
}

fn facts(c: &Capabilities) -> Vec<String> {
    let mut out = vec![
        format!("{} {}", c.os, c.arch),
        format!("{} CPUs", c.cpus),
        format!("{} GB", c.memory_mb.div_ceil(1024)),
        format!("{} slots", c.slots),
        c.isolation.as_str().to_owned(),
    ];
    if c.sandbox.ready {
        out.push("sandboxes".to_owned());
    }
    out.extend(c.labels.iter().cloned());
    out
}

/// A worker and the run's agents on it; `None` if no such worker ever enrolled.
///
/// # Errors
/// The store failed.
pub async fn worker_window(st: &PanelState, project: &str, id: &str) -> Result<Option<WorkerWindow>, StoreError> {
    let live = st.hub.live_workers().into_iter().find(|w| w.id == id);
    let enrolled = st.store.worker(id).await?;
    let (name, state, caps, running) = match (&live, &enrolled) {
        (Some(w), _) => {
            let state = if w.draining { "draining" } else { "online" };
            (w.name.clone(), state, Some(w.capabilities.clone()), w.load.running)
        }
        (None, Some(w)) => {
            let state = if w.revoked { "revoked" } else { "offline" };
            (w.name.clone(), state, serde_json::from_value::<Capabilities>(w.capabilities.clone()).ok(), 0)
        }
        (None, None) => return Ok(None),
    };
    let mut agents = Vec::new();
    if let Some(ctx) = st.projects.run_ctx(project) {
        let rows = ctx.store.agents_on_worker(ctx.run_id, id).await?;
        let ids: Vec<String> = rows.iter().filter_map(|(a, _)| a.task_id.clone()).collect();
        let titles: HashMap<String, String> =
            if ids.is_empty() { HashMap::new() } else { ctx.store.task_titles(&ids).await? };
        for (a, since) in rows {
            let task_title = a.task_id.as_ref().and_then(|t| titles.get(t)).cloned().unwrap_or_default();
            agents.push(WorkerAgent {
                role: role_label(&a.role),
                state: a.state,
                doing: a.doing,
                since: since.filter(|_| a.task_id.is_some()),
                task: a.task_id,
                task_title,
                id: a.id,
            });
        }
    }
    agents.sort_by(|a, b| (state_rank(a.state), &a.id).cmp(&(state_rank(b.state), &b.id)));
    Ok(Some(WorkerWindow {
        id: id.to_owned(),
        name,
        state,
        facts: caps.as_ref().map(facts).unwrap_or_default(),
        running,
        slots: caps.as_ref().map_or(0, |c| c.slots),
        agents,
    }))
}

// ---- demo data and handlers --------------------------------------------------------------------

#[derive(Default, Deserialize)]
#[serde(default)]
struct DemoWindows {
    transcript: Value,
    workers: HashMap<String, Value>,
}

fn demo_windows() -> DemoWindows {
    serde_json::from_str(DEMO_WINDOWS).unwrap_or_else(|e| {
        tracing::error!(error = %e, "the embedded demo windows are not valid");
        DemoWindows::default()
    })
}

/// The sample transcript as `id`'s, after `after`.
pub(crate) fn demo_transcript(id: &str, after: Option<i64>) -> Result<Json<Value>, ApiError> {
    let mut t = demo_windows().transcript;
    let Some(obj) = t.as_object_mut() else { return Err(ApiError::NotFound("no such agent")) };
    obj.insert("agent".into(), json!(id));
    obj.entry("live").or_insert(Value::Null);
    if let (Some(after), Some(Value::Array(entries))) = (after, obj.get_mut("entries")) {
        entries.retain(|e| e.get("seq").and_then(Value::as_i64).is_some_and(|s| s > after));
    }
    Ok(Json(t))
}

/// The sample worker window for `id`.
pub(crate) fn demo_worker_window(id: &str) -> Result<Value, ApiError> {
    demo_windows().workers.remove(id).ok_or(ApiError::NotFound("no such worker"))
}

/// One agent's transcript as JSON, demo or real.
pub(crate) async fn agent_messages_data(
    st: &PanelState,
    project: &str,
    demo: bool,
    id: &str,
    session: Option<u32>,
    after: Option<i64>,
) -> Result<Value, ApiError> {
    if demo {
        return Ok(demo_transcript(id, after)?.0);
    }
    let t = transcript(st, project, id, session, after).await?.ok_or(ApiError::NotFound("no such agent"))?;
    Ok(json!(t))
}

/// One worker's window as JSON, demo or real.
pub(crate) async fn worker_agents_data(
    st: &PanelState,
    project: &str,
    demo: bool,
    id: &str,
) -> Result<Value, ApiError> {
    if demo {
        return demo_worker_window(id);
    }
    let w = worker_window(st, project, id).await?.ok_or(ApiError::NotFound("no such worker"))?;
    Ok(json!(w))
}

#[derive(Deserialize)]
struct MessagesQuery {
    demo: Option<String>,
    after: Option<i64>,
    session: Option<u32>,
}

async fn agent_messages(
    State(st): State<PanelState>,
    auth: Auth<AgentRead>,
    Path(params): Path<HashMap<String, String>>,
    Query(q): Query<MessagesQuery>,
) -> Result<Json<Value>, ApiError> {
    let id = params.get("id").cloned().ok_or(ApiError::NotFound("no such agent"))?;
    let project = auth.project.as_deref().ok_or(ApiError::Internal)?;
    Ok(Json(agent_messages_data(&st, project, q.demo.is_some(), &id, q.session, q.after).await?))
}

/// `GET /api/pictures/{file}`: a picture a tool returned. Its name is the hash of what is in it,
/// so it never changes and its reader's browser may keep it, and nobody learns it but from a
/// transcript they may read.
async fn picture(
    State(st): State<PanelState>,
    _: Auth<AgentRead>,
    Path(file): Path<String>,
) -> Result<Response, ApiError> {
    let kept = match st.hub.pictures() {
        Some(pictures) => pictures.read(&file).await,
        None => None,
    };
    let kept = kept.ok_or(ApiError::NotFound("this picture is no longer kept"))?;
    let headers = [(CONTENT_TYPE, kept.mime), (CACHE_CONTROL, "private, max-age=86400, immutable")];
    Ok((headers, kept.bytes).into_response())
}

async fn worker_agents(
    State(st): State<PanelState>,
    _: Auth<SystemFleetRead>,
    ResolvedProject(project): ResolvedProject,
    Path(id): Path<String>,
    Query(q): Query<DemoQuery>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(worker_agents_data(&st, &project, q.demo.is_some(), &id).await?))
}

#[cfg(test)]
#[path = "window_tests.rs"]
mod tests;
