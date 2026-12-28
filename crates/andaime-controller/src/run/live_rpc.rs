//! The live socket's data plane: client-frame parsing, read-only RPC requests and
//! floating-window subscriptions.
//!
//! Everything here is multiplexed on the panel's existing `/api/live` WebSocket. Every client
//! frame is parsed here under one size cap: a client can watch a page, choose the page it shows
//! with `watch`, or use:
//!
//! - `{"type":"request","id":"...","op":"...","args":{...}}` for one-off reads, answered with
//!   `{"type":"response","id":"...","ok":true,"data":...}` or
//!   `{"type":"response","id":"...","ok":false,"error":"...","status":404}`;
//! - `{"type":"subscribe","id":"...","what":"agent","agent":"..."}` and
//!   `{"type":"subscribe","id":"...","what":"worker","worker":"..."}` for floating windows,
//!   answered at once and then whenever the window changes with
//!   `{"type":"transcript","id":"...","data":...}` or
//!   `{"type":"worker_window","id":"...","data":...}`, or
//!   `{"type":"subscription_error","id":"...","error":"...","status":404}` when the target
//!   cannot be read;
//! - `{"type":"unsubscribe","id":"..."}` to stop a window subscription;
//! - `{"type":"visible","on":false}` when nobody sees the panel any more, and `true` when somebody
//!   does: a hidden one is sent little, and what changed as soon as it is seen again;
//! - `{"type":"ping"}`, answered with `{"type":"pong"}`: is the socket still there?
//!
//! Agent subscriptions keep their own session and sequence cursor, so later pushes carry only
//! entries after the last one sent; a new session starts over with a full transcript. The socket
//! loop calls [`Subscriptions::refresh_due`] at a bounded cadence (4 times a second), which is
//! also the throttle for a thinking agent's live turn and the 2-second worker-window poll.

use crate::auth::{Permission, Principal, authorize};
use crate::pages::Page;
use crate::panel::{ApiError, PanelState};
use crate::run::RunEvent;
use crate::run::api::{agent_data, agents_data, notes_data, status_data, task_data, tasks_data};
use crate::run::window::{agent_messages_data, worker_agents_data};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::Instant;

/// The longest client text frame accepted on the live socket, by every frame kind; longer ones
/// are ignored. One cap for watch, subscribe, unsubscribe and request keeps the socket's memory
/// bounded no matter which consumer reads the frame.
pub const MAX_CLIENT_MESSAGE: usize = 64 * 1024;
/// Concurrent window subscriptions one socket may hold.
pub const MAX_SUBSCRIPTIONS: usize = 32;
/// Worker windows are rebuilt at least this often for relative times and state.
const WORKER_POLL: Duration = Duration::from_secs(2);
/// How often an agent's window follows the turn it is thinking: the text grows many times a
/// second and each push carries all of it. What an event announces goes out at once.
const THINKING_POLL: Duration = Duration::from_secs(1);
/// The first wait after a window's read failed; each failure in a row doubles it.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// A client message the live socket understands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientMsg {
    /// A `watch` frame: the page name and the selected detail. Page names that are not one of
    /// the five pages still arrive here; the Agents, Tasks and Overview pages are checked by the
    /// run's watcher, and the five pages by the pages watcher.
    Watch {
        project: Option<String>,
        page: String,
        detail: Option<String>,
    },
    Subscribe {
        project: Option<String>,
        id: String,
        what: String,
        target: Option<String>,
    },
    Unsubscribe {
        project: Option<String>,
        id: String,
    },
    Request {
        project: Option<String>,
        id: String,
        op: String,
        args: Value,
    },
    /// Whether somebody sees the panel: its tab is in front and no window covers it.
    Visible {
        on: bool,
    },
    Ping,
}

/// Reads one client message; malformed, oversized and unknown messages are ignored.
#[must_use]
pub fn parse_client(text: &str) -> Option<ClientMsg> {
    if text.len() > MAX_CLIENT_MESSAGE {
        return None;
    }
    let value: Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;
    let project = match obj.get("project") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return None,
    };
    match obj.get("type")?.as_str()? {
        "watch" => {
            let page = match obj.get("page") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(_) => return None,
            };
            let detail = match obj.get("detail") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return None,
            };
            Some(ClientMsg::Watch { project, page, detail })
        }
        "subscribe" => {
            let id = obj.get("id")?.as_str()?.to_owned();
            let what = obj.get("what")?.as_str()?.to_owned();
            let target = match what.as_str() {
                "agent" => obj.get("agent").and_then(Value::as_str).map(str::to_owned),
                "worker" => obj.get("worker").and_then(Value::as_str).map(str::to_owned),
                _ => None,
            };
            Some(ClientMsg::Subscribe { project, id, what, target })
        }
        "unsubscribe" => Some(ClientMsg::Unsubscribe { project, id: obj.get("id")?.as_str()?.to_owned() }),
        "request" => {
            let id = obj.get("id")?.as_str()?.to_owned();
            let op = obj.get("op").and_then(Value::as_str).unwrap_or_default().to_owned();
            let args = match obj.get("args") {
                None | Some(Value::Null) => json!({}),
                Some(v) => v.clone(),
            };
            Some(ClientMsg::Request { project, id, op, args })
        }
        "visible" => Some(ClientMsg::Visible { on: obj.get("on")?.as_bool()? }),
        "ping" => Some(ClientMsg::Ping),
        _ => None,
    }
}

/// A failed read, as the response or subscription error carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcError {
    pub status: u16,
    pub error: String,
}

impl RpcError {
    fn new(status: u16, error: impl Into<String>) -> Self {
        Self { status, error: error.into() }
    }

    fn bad(error: impl Into<String>) -> Self {
        Self::new(400, error)
    }
}

impl From<ApiError> for RpcError {
    fn from(e: ApiError) -> Self {
        let (status, error) = e.parts();
        Self::new(status.as_u16(), error)
    }
}

fn encode(value: &Value) -> String {
    match serde_json::to_string(value) {
        Ok(text) => text,
        Err(e) => {
            tracing::error!(error = %e, "could not encode a live message");
            r#"{"type":"response","id":"","ok":false,"error":"could not encode the response","status":500}"#.to_owned()
        }
    }
}

fn transcript_frame(id: &str, project: &str, data: &Value) -> String {
    encode(&json!({"type": "transcript", "id": id, "project": project, "data": data}))
}

fn worker_frame(id: &str, project: &str, data: &Value) -> String {
    encode(&json!({"type": "worker_window", "id": id, "project": project, "data": data}))
}

fn subscription_error_frame(id: &str, project: &str, error: &str, status: u16) -> String {
    encode(&json!({"type": "subscription_error", "id": id, "project": project, "error": error, "status": status}))
}

/// The response frame for one read request on the default project.
pub async fn request_frame(
    st: &PanelState,
    demo: bool,
    principal: &Principal,
    id: &str,
    op: &str,
    args: &Value,
) -> String {
    let project = crate::panel::default_project(st);
    request_frame_for(st, demo, principal, &project, id, op, args).await
}

/// The response frame for one read request on `project`.
pub async fn request_frame_for(
    st: &PanelState,
    demo: bool,
    principal: &Principal,
    project: &str,
    id: &str,
    op: &str,
    args: &Value,
) -> String {
    let result = match RpcRequest::parse(op, args) {
        Ok(request) => {
            let check = request.check(st, principal, project);
            match check {
                Ok(_) => request.read(st, project, demo, principal).await,
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    };
    match result {
        Ok(data) => encode(&json!({"type": "response", "id": id, "project": project, "ok": true, "data": data})),
        Err(e) => encode(&json!({
            "type": "response", "id": id, "project": project, "ok": false, "error": e.error, "status": e.status
        })),
    }
}

fn args_object(args: &Value) -> Result<&Map<String, Value>, RpcError> {
    args.as_object().ok_or_else(|| RpcError::bad("args must be an object"))
}

fn required_str(args: &Map<String, Value>, key: &str) -> Result<String, RpcError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| RpcError::bad(format!("missing or invalid `{key}`")))
}

fn optional_u64(args: &Map<String, Value>, key: &str) -> Result<Option<u64>, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| RpcError::bad(format!("invalid `{key}`"))),
    }
}

fn optional_u32(args: &Map<String, Value>, key: &str) -> Result<Option<u32>, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| RpcError::bad(format!("invalid `{key}`"))),
    }
}

fn optional_i64(args: &Map<String, Value>, key: &str) -> Result<Option<i64>, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_i64().map(Some).ok_or_else(|| RpcError::bad(format!("invalid `{key}`"))),
    }
}

fn string_or_empty(args: &Map<String, Value>, key: &str) -> Result<String, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(RpcError::bad(format!("invalid `{key}`"))),
    }
}

fn optional_str(args: &Map<String, Value>, key: &str) -> Result<Option<String>, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(RpcError::bad(format!("invalid `{key}`"))),
    }
}

/// One read request's operation, parsed once from its wire `op` and `args`.
enum RpcRequest {
    Overview,
    Agents,
    Agent { id: String },
    Tasks { offset: usize, limit: Option<usize> },
    Task { id: String },
    Fleet,
    Providers,
    Network,
    Improve,
    Settings,
    PlaybookText { name: String, hash: String },
    AgentMessages { id: String, session: Option<u32>, after: Option<i64> },
    WorkerAgents { id: String },
    Status,
    Notes { q: String },
    Projects,
    Me,
    ProjectMembers,
    ProjectInvitations,
    Users,
    Audit { project: Option<String>, actor: Option<String>, action: Option<String>, before: Option<i64>, limit: u32 },
}

impl RpcRequest {
    fn parse(op: &str, args: &Value) -> Result<Self, RpcError> {
        let args = args_object(args)?;
        Ok(match op {
            "overview" => Self::Overview,
            "agents" => Self::Agents,
            "agent" => Self::Agent { id: required_str(args, "id")? },
            "tasks" => {
                let offset = usize::try_from(optional_u64(args, "offset")?.unwrap_or(0))
                    .map_err(|_| RpcError::bad("invalid `offset`"))?;
                let limit = optional_u64(args, "limit")?
                    .map(|n| usize::try_from(n).map_err(|_| RpcError::bad("invalid `limit`")))
                    .transpose()?;
                Self::Tasks { offset, limit }
            }
            "task" => Self::Task { id: required_str(args, "id")? },
            "fleet" => Self::Fleet,
            "providers" => Self::Providers,
            "network" => Self::Network,
            "improve" => Self::Improve,
            "settings" => Self::Settings,
            "playbook_text" => {
                Self::PlaybookText { name: required_str(args, "name")?, hash: required_str(args, "hash")? }
            }
            "agent_messages" => Self::AgentMessages {
                id: required_str(args, "id")?,
                session: optional_u32(args, "session")?,
                after: optional_i64(args, "after")?,
            },
            "worker_agents" => Self::WorkerAgents { id: required_str(args, "id")? },
            "status" => Self::Status,
            "notes" => Self::Notes { q: string_or_empty(args, "q")? },
            "projects" => Self::Projects,
            "me" => Self::Me,
            "project_members" | "members" => Self::ProjectMembers,
            "project_invitations" | "invitations" => Self::ProjectInvitations,
            "users" => Self::Users,
            "audit" => Self::Audit {
                project: optional_str(args, "project")?,
                actor: optional_str(args, "actor")?,
                action: optional_str(args, "action")?,
                before: optional_i64(args, "before")?,
                limit: optional_u32(args, "limit")?.unwrap_or(0),
            },
            _ => return Err(RpcError::bad(format!("unknown op `{op}`"))),
        })
    }

    fn permission(&self) -> Option<Permission> {
        Some(match self {
            Self::Overview => Permission::ProjectRead,
            Self::Agents | Self::Agent { .. } | Self::AgentMessages { .. } => Permission::AgentRead,
            Self::Tasks { .. } | Self::Task { .. } => Permission::TaskRead,
            Self::Fleet | Self::WorkerAgents { .. } => Permission::SystemFleetRead,
            Self::Providers => Permission::SystemProvidersRead,
            Self::Network | Self::Settings => Permission::SystemSettingsRead,
            Self::Improve | Self::PlaybookText { .. } => Permission::SystemPlaybooksRead,
            Self::Status => Permission::RunRead,
            Self::Notes { .. } => Permission::NoteRead,
            Self::ProjectMembers | Self::ProjectInvitations => Permission::ProjectMembersRead,
            Self::Users => Permission::SystemUsersRead,
            Self::Audit { project: Some(_), .. } => Permission::ProjectAuditRead,
            Self::Audit { project: None, .. } => Permission::SystemAuditRead,
            Self::Projects | Self::Me => return None,
        })
    }

    fn check(&self, st: &PanelState, principal: &Principal, frame_project: &str) -> Result<(), RpcError> {
        if matches!(self, Self::Projects | Self::Me) {
            return Ok(());
        }
        let Some(permission) = self.permission() else { return Ok(()) };
        let target = match self {
            Self::Audit { project: Some(p), .. } => Some(p.as_str()),
            Self::Audit { project: None, .. } | Self::Users => None,
            other => match permission.scope() {
                crate::auth::Scope::Global => {
                    let _ = other;
                    None
                }
                crate::auth::Scope::Project => Some(frame_project),
            },
        };
        if let Some(project) = target
            && !st.projects.contains(project)
        {
            return Err(RpcError::new(404, "no such project"));
        }
        authorize(principal, permission, target).map_err(RpcError::from)
    }

    async fn read(self, st: &PanelState, project: &str, demo: bool, principal: &Principal) -> Result<Value, RpcError> {
        match self {
            Self::Overview => {
                let overview =
                    crate::panel::overview_for(st, project, demo, principal).await.map_err(RpcError::from)?;
                Ok(json!(overview))
            }
            Self::Agents => agents_data(st, project, demo).await.map_err(RpcError::from),
            Self::Agent { id } => agent_data(st, project, demo, &id).await.map_err(RpcError::from),
            Self::Tasks { offset, limit } => tasks_data(st, project, demo, offset, limit).await.map_err(RpcError::from),
            Self::Task { id } => task_data(st, project, demo, &id).await.map_err(RpcError::from),
            Self::Fleet => page_data(st, project, Page::Fleet, demo).await,
            Self::Providers => page_data(st, project, Page::Providers, demo).await,
            Self::Network => page_data(st, project, Page::Network, demo).await,
            Self::Improve => page_data(st, project, Page::Improve, demo).await,
            Self::Settings => page_data(st, project, Page::Settings, demo).await,
            Self::PlaybookText { name, hash } => {
                crate::pages::playbook_text(st, project, demo, &name, &hash).map_err(RpcError::from)
            }
            Self::AgentMessages { id, session, after } => {
                agent_messages_data(st, project, demo, &id, session, after).await.map_err(RpcError::from)
            }
            Self::WorkerAgents { id } => worker_agents_data(st, project, demo, &id).await.map_err(RpcError::from),
            Self::Status => {
                // The HTTP status endpoint has no demo mode.
                status_data(st, project).await.map_err(RpcError::from)
            }
            Self::Notes { q } => {
                // The HTTP notes endpoint has no demo mode.
                notes_data(st, project, &q).await.map_err(RpcError::from)
            }
            Self::Projects => crate::panel::projects_data(st, principal).await.map_err(RpcError::from),
            Self::Me => crate::panel::me_data(st, principal).await.map_err(RpcError::from),
            Self::ProjectMembers => crate::panel::project_members_data(st, project).await.map_err(RpcError::from),
            Self::ProjectInvitations => {
                let rows =
                    st.store.list_invitations(Some(project)).await.map_err(|e| RpcError::from(ApiError::from(e)))?;
                Ok(json!(rows))
            }
            Self::Users => {
                let users = st.store.list_users().await.map_err(|e| RpcError::from(ApiError::from(e)))?;
                Ok(json!(users.iter().map(crate::panel::user_json).collect::<Vec<_>>()))
            }
            Self::Audit { project: filter_project, actor, action, before, limit } => {
                let rows = st
                    .store
                    .audit_filtered(andaime_store::AuditFilter {
                        project_id: filter_project.as_deref(),
                        actor_user_id: actor.as_deref(),
                        action: action.as_deref(),
                        before_id: before,
                        limit,
                    })
                    .await
                    .map_err(|e| RpcError::from(ApiError::from(e)))?;
                Ok(json!(rows))
            }
        }
    }
}

async fn page_data(st: &PanelState, project: &str, page: Page, demo: bool) -> Result<Value, RpcError> {
    crate::pages::build(st, page, demo, project).await.map_err(ApiError::from).map_err(RpcError::from)
}

fn session_of(data: &Value) -> u32 {
    data.get("session").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0)
}

fn cursor_of(data: &Value) -> Option<i64> {
    data.get("entries").and_then(Value::as_array).and_then(|entries| {
        entries.iter().filter_map(|e| e.get("seq").and_then(Value::as_i64)).filter(|seq| *seq >= 0).max()
    })
}

fn extend_cursor(old: Option<i64>, new: Option<i64>) -> Option<i64> {
    match (old, new) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (None, b) => b,
        (a, None) => a,
    }
}

fn is_thinking(data: &Value) -> bool {
    data.get("state").and_then(Value::as_str) == Some("thinking")
}

/// The transcript without its entries, to notice changes other than newly stored entries.
fn transcript_meta(data: &Value) -> String {
    let mut meta = data.clone();
    if let Some(obj) = meta.as_object_mut() {
        obj.insert("entries".into(), json!([]));
    }
    encode(&meta)
}

fn has_entries(data: &Value) -> bool {
    data.get("entries").and_then(Value::as_array).is_some_and(|entries| !entries.is_empty())
}

struct AgentSub {
    project: String,
    agent: String,
    session: u32,
    cursor: Option<i64>,
    thinking: bool,
    /// The data other than its entries, as last sent: a push with no new entries goes out only
    /// when this changes.
    last_meta: String,
    dirty: bool,
    last_build: Instant,
    retry: Retry,
}

struct WorkerSub {
    project: String,
    worker: String,
    last: String,
    dirty: bool,
    last_build: Instant,
    retry: Retry,
}

/// Whether a refused read is final: signed out, not allowed, or nothing by that name. Any other
/// failure, such as a busy store, can pass, so its window stays subscribed.
fn is_final(status: u16) -> bool {
    matches!(status, 401 | 403 | 404)
}

/// The waits of a window whose reads fail.
#[derive(Default)]
struct Retry {
    failures: u32,
    at: Option<Instant>,
}

impl Retry {
    fn waits(&self, now: Instant) -> bool {
        self.at.is_some_and(|at| now < at)
    }

    /// Notes a failed read. Returns whether it is the first in a row, the one the window is told.
    fn failed(&mut self, now: Instant) -> bool {
        let wait = RETRY_FIRST.saturating_mul(1 << self.failures.min(5)).min(RETRY_MAX);
        self.at = Some(now + wait);
        self.failures = self.failures.saturating_add(1);
        self.failures == 1
    }
}

enum Subscription {
    Agent(AgentSub),
    Worker(WorkerSub),
}

/// One socket's floating-window subscriptions, by the client's window key.
#[derive(Default)]
pub struct Subscriptions {
    subs: HashMap<String, Subscription>,
}

impl Subscriptions {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the socket has no window subscriptions left.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.subs.is_empty()
    }

    /// Removes a subscription; an unknown key is ignored.
    pub fn unsubscribe(&mut self, id: &str) {
        self.subs.remove(id);
    }

    /// A run event of `project` may change an agent's transcript or a worker window of that
    /// project.
    pub fn on_run_event(&mut self, project: &str, event: &RunEvent) {
        for sub in self.subs.values_mut() {
            match sub {
                Subscription::Agent(a) if a.project == project => match event {
                    RunEvent::Agent { id } | RunEvent::Escalation { agent: id, .. } if id == &a.agent => a.dirty = true,
                    _ => {}
                },
                Subscription::Worker(w) if w.project == project => w.dirty = true,
                _ => {}
            }
        }
    }

    /// Hub worker events may change any worker's window.
    pub fn workers_changed(&mut self) {
        for sub in self.subs.values_mut() {
            if let Subscription::Worker(w) = sub {
                w.dirty = true;
            }
        }
    }

    /// Re-checks every subscription against the current principal: any target the principal can
    /// no longer read is removed and answered with a `subscription_error` frame (403/404).
    pub fn revalidate(&mut self, st: &PanelState, principal: &Principal) -> Vec<String> {
        let ids: Vec<String> = self.subs.keys().cloned().collect();
        let mut out = Vec::new();
        for id in ids {
            let (permission, project) = match self.subs.get(&id) {
                Some(Subscription::Agent(a)) => (Permission::AgentRead, a.project.clone()),
                Some(Subscription::Worker(w)) => (Permission::SystemFleetRead, w.project.clone()),
                None => continue,
            };
            let scope = (permission.scope() == crate::auth::Scope::Project).then_some(project.as_str());
            let check = if permission.scope() == crate::auth::Scope::Project && !st.projects.contains(&project) {
                Err(ApiError::NotFound("no such project"))
            } else {
                authorize(principal, permission, scope)
            };
            if let Err(e) = check {
                let e = RpcError::from(e);
                self.subs.remove(&id);
                out.push(subscription_error_frame(&id, &project, &e.error, e.status));
            }
        }
        out
    }

    /// Marks everything dirty, for a lagged event stream that may have dropped events.
    pub fn mark_all_dirty(&mut self) {
        for sub in self.subs.values_mut() {
            match sub {
                Subscription::Agent(a) => a.dirty = true,
                Subscription::Worker(w) => w.dirty = true,
            }
        }
    }

    /// Adds or replaces one subscription and returns the frame to send now: the current window,
    /// or a `subscription_error`. A refused replacement leaves no subscription under `id`; one
    /// whose first read failed in passing (see [`is_final`]) stays, and is read again.
    #[allow(clippy::too_many_arguments)]
    pub async fn subscribe(
        &mut self,
        st: &PanelState,
        demo: bool,
        principal: &Principal,
        project: &str,
        id: String,
        what: &str,
        target: Option<String>,
    ) -> String {
        let replacing = self.subs.remove(&id).is_some();
        if !replacing && self.subs.len() >= MAX_SUBSCRIPTIONS {
            return subscription_error_frame(&id, project, "too many window subscriptions", 429);
        }
        if !st.projects.contains(project) {
            return subscription_error_frame(&id, project, "no such project", 404);
        }
        match what {
            "agent" => {
                if let Err(e) = authorize(principal, Permission::AgentRead, Some(project)) {
                    let e = RpcError::from(e);
                    return subscription_error_frame(&id, project, &e.error, e.status);
                }
                let Some(agent) = target.filter(|s| !s.is_empty()) else {
                    return subscription_error_frame(&id, project, "subscribe needs an agent id", 400);
                };
                let read = agent_messages_data(st, project, demo, &agent, None, None).await;
                let mut sub = AgentSub {
                    project: project.to_owned(),
                    agent,
                    session: 0,
                    cursor: None,
                    thinking: false,
                    last_meta: String::new(),
                    dirty: false,
                    last_build: Instant::now(),
                    retry: Retry::default(),
                };
                let frame = match read {
                    Ok(data) => {
                        // The run's events name it in full.
                        if let Some(full) = data.get("agent").and_then(Value::as_str) {
                            full.clone_into(&mut sub.agent);
                        }
                        sub.session = session_of(&data);
                        sub.cursor = cursor_of(&data);
                        sub.thinking = is_thinking(&data);
                        sub.last_meta = transcript_meta(&data);
                        transcript_frame(&id, project, &data)
                    }
                    Err(e) => {
                        let e = RpcError::from(e);
                        let frame = subscription_error_frame(&id, project, &e.error, e.status);
                        if is_final(e.status) {
                            return frame;
                        }
                        sub.dirty = true;
                        sub.retry.failed(Instant::now());
                        frame
                    }
                };
                self.subs.insert(id, Subscription::Agent(sub));
                frame
            }
            "worker" => {
                if let Err(e) = authorize(principal, Permission::SystemFleetRead, None) {
                    let e = RpcError::from(e);
                    return subscription_error_frame(&id, project, &e.error, e.status);
                }
                let Some(worker) = target.filter(|s| !s.is_empty()) else {
                    return subscription_error_frame(&id, project, "subscribe needs a worker id", 400);
                };
                let read = worker_agents_data(st, project, demo, &worker).await;
                let mut sub = WorkerSub {
                    project: project.to_owned(),
                    worker,
                    last: String::new(),
                    dirty: false,
                    last_build: Instant::now(),
                    retry: Retry::default(),
                };
                let frame = match read {
                    Ok(data) => {
                        sub.last = worker_frame(&id, project, &data);
                        sub.last.clone()
                    }
                    Err(e) => {
                        let e = RpcError::from(e);
                        let frame = subscription_error_frame(&id, project, &e.error, e.status);
                        if is_final(e.status) {
                            return frame;
                        }
                        sub.dirty = true;
                        sub.retry.failed(Instant::now());
                        frame
                    }
                };
                self.subs.insert(id, Subscription::Worker(sub));
                frame
            }
            other => subscription_error_frame(&id, project, &format!("unknown subscription kind `{other}`"), 400),
        }
    }

    /// Rebuilds the subscriptions due now: dirty agents, thinking agents once a second, dirty
    /// workers, and workers whose two-second poll has come round; one whose read failed, once its
    /// wait is over. Returns only frames that should be sent, in no particular order.
    pub async fn refresh_due(
        &mut self,
        st: &PanelState,
        demo: bool,
        principal: &Principal,
        now: Instant,
    ) -> Vec<String> {
        let ids: Vec<String> = self.subs.keys().cloned().collect();
        let mut out = Vec::new();
        for id in ids {
            enum Work {
                Agent { project: String, agent: String, session: u32, cursor: Option<i64> },
                Worker { project: String, worker: String },
            }
            let work = match self.subs.get(&id) {
                Some(Subscription::Agent(a))
                    if !a.retry.waits(now) && (a.dirty || (a.thinking && now >= a.last_build + THINKING_POLL)) =>
                {
                    Work::Agent {
                        project: a.project.clone(),
                        agent: a.agent.clone(),
                        session: a.session,
                        cursor: a.cursor,
                    }
                }
                Some(Subscription::Worker(w))
                    if !w.retry.waits(now) && (w.dirty || now >= w.last_build + WORKER_POLL) =>
                {
                    Work::Worker { project: w.project.clone(), worker: w.worker.clone() }
                }
                _ => continue,
            };
            match work {
                Work::Agent { project, agent, session, cursor } => {
                    let check = if st.projects.contains(&project) {
                        authorize(principal, Permission::AgentRead, Some(&project))
                    } else {
                        Err(ApiError::NotFound("no such project"))
                    };
                    if let Err(e) = check {
                        let e = RpcError::from(e);
                        self.subs.remove(&id);
                        out.push(subscription_error_frame(&id, &project, &e.error, e.status));
                        continue;
                    }
                    match agent_messages_data(st, &project, demo, &agent, Some(session), cursor).await {
                        Ok(data) => {
                            let new_session = session_of(&data);
                            let new_cursor = if new_session == session {
                                extend_cursor(cursor, cursor_of(&data))
                            } else {
                                cursor_of(&data)
                            };
                            let thinking = is_thinking(&data);
                            let new_entries = has_entries(&data);
                            let meta = transcript_meta(&data);
                            let frame = transcript_frame(&id, &project, &data);
                            if let Some(Subscription::Agent(a)) = self.subs.get_mut(&id) {
                                a.session = new_session;
                                a.cursor = new_cursor;
                                a.thinking = thinking;
                                a.dirty = false;
                                a.last_build = now;
                                a.retry = Retry::default();
                                if new_entries || a.last_meta != meta {
                                    a.last_meta = meta;
                                    out.push(frame);
                                }
                            }
                        }
                        Err(e) => {
                            let e = RpcError::from(e);
                            if self.failed(&id, e.status, now) {
                                out.push(subscription_error_frame(&id, &project, &e.error, e.status));
                            }
                        }
                    }
                }
                Work::Worker { project, worker } => {
                    if let Err(e) = authorize(principal, Permission::SystemFleetRead, None) {
                        let e = RpcError::from(e);
                        self.subs.remove(&id);
                        out.push(subscription_error_frame(&id, &project, &e.error, e.status));
                        continue;
                    }
                    match worker_agents_data(st, &project, demo, &worker).await {
                        Ok(data) => {
                            let frame = worker_frame(&id, &project, &data);
                            if let Some(Subscription::Worker(w)) = self.subs.get_mut(&id) {
                                w.last_build = now;
                                w.dirty = false;
                                w.retry = Retry::default();
                                if w.last != frame {
                                    w.last.clone_from(&frame);
                                    out.push(frame);
                                }
                            }
                        }
                        Err(e) => {
                            let e = RpcError::from(e);
                            if self.failed(&id, e.status, now) {
                                out.push(subscription_error_frame(&id, &project, &e.error, e.status));
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// Notes that a subscription could not be read. A final refusal ends it; any other failure
    /// keeps it, to be read again after a wait, and forgets what was last sent, so that the next
    /// good read goes out and clears the window's error. Returns whether to tell the window.
    fn failed(&mut self, id: &str, status: u16, now: Instant) -> bool {
        if is_final(status) {
            self.subs.remove(id);
            return true;
        }
        match self.subs.get_mut(id) {
            Some(Subscription::Agent(a)) => {
                a.dirty = true;
                a.last_meta.clear();
                a.retry.failed(now)
            }
            Some(Subscription::Worker(w)) => {
                w.dirty = true;
                w.last.clear();
                w.retry.failed(now)
            }
            None => false,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::auth::Via;
    use crate::config::Config;
    use crate::git::Repos;
    use crate::hub::Hub;
    use crate::overview::OverviewSource;
    use crate::run::budget::utc_day;
    use crate::run::window::{demo_transcript, demo_worker_window};
    use crate::run::{Check, Cluster, ModelRole, Models, RunCtx, RunSettings, Spend, SpendState, Unavailable};
    use crate::serve::{self, ServeLimits};
    use andaime_agent::{LadderConfig, Playbook, Role, Routes};
    use andaime_core::{ChatMessage, Usage, UsageRole};
    use andaime_store::{AgentState, GlobalRole, NewAgent, NewTask, NewUser, ProjectRole, Store, TaskData};
    use axum::http::{Extensions, HeaderMap, header};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    const TOKEN: &str = "test-owner-token-0123456789abcdef";

    struct TestModels;

    impl Models for TestModels {
        fn routes(&self, role: ModelRole) -> Result<Routes, Unavailable> {
            Err(Unavailable::NotConfigured(role))
        }
        fn usage(&self, _role: UsageRole, _provider: &str, _model: &str, _usage: &Usage) {}
        fn spend(&self) -> Vec<Spend> {
            vec![Spend {
                provider: "deepseek".into(),
                day: utc_day(0),
                dollars: 1.0,
                target: 2.0,
                cap: 3.0,
                balance: None,
                balance_shared: true,
                balance_floor: None,
                state: SpendState::Normal,
            }]
        }
    }

    fn settings() -> RunSettings {
        RunSettings {
            project: "demo".into(),
            goal: "a shop".into(),
            standards: None,
            pages: crate::run::pages::Pages::default(),
            done_test: None,
            checks: vec![Check {
                name: "Unit".into(),
                command: "cargo test".into(),
                timeout_secs: 600,
                ..Check::default()
            }],
            clusters: vec![Cluster {
                id: "store".into(),
                role: Role::Builder,
                agents: 1,
                playbook: Playbook { name: "build-web".into(), text: "Build it well.".into() },
                network_profile: "direct".into(),
            }],
            exclude_workers: vec![],
            max_send_backs: 3,
            lease_policy: andaime_store::LeasePolicy::Legacy,
            max_conflict_send_backs: 0,
            gate_parallelism: 1,
            gate_batch_size: 1,
            gate_per_worker: 1,
            gate: crate::run::GateSettings::default(),
            pool: crate::run::scale::PoolSettings::default(),
            helpers: andaime_store::HelperLimits::default(),
            review_every: Duration::from_secs(900),
            max_turns: 200,
            compact_at_pct: 60,
            ladder: LadderConfig::default(),
            sandbox: None,
            flow: crate::run::FlowSettings::default(),
        }
    }

    pub(crate) struct Rig {
        pub(crate) state: PanelState,
        store: Store,
        ctx: Option<RunCtx>,
        pub(crate) shutdown: CancellationToken,
        dir: tempfile::TempDir,
    }

    impl Rig {
        pub(crate) async fn start(with_run: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let shutdown = CancellationToken::new();
            let mut cfg = Config::default();
            cfg.controller.data_dir = dir.path().join("data");
            let cfg = Arc::new(cfg.validated().unwrap());
            let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
            let pki = dir.path().join("pki");
            andaime_pki::create_private_dir(&pki).unwrap();
            let ca = Arc::new(andaime_pki::Ca::load_or_create(&pki).unwrap());
            let hub = Hub::new(store.clone(), ca, Duration::from_secs(5), shutdown.clone());
            let repos = Arc::new(Repos::new(dir.path()).unwrap());
            let run_id = store.current_run(&cfg.project.name).await.unwrap().id;
            let (events, _) = broadcast::channel(256);
            let ctx = RunCtx {
                store: store.clone(),
                hub: Arc::clone(&hub),
                repos: Arc::clone(&repos),
                models: Arc::new(TestModels),
                settings: Arc::new(settings()),
                run_id,
                names: crate::run::names::Names::default(),
                events,
                shutdown: shutdown.clone(),
                live: Arc::default(),
                known: Arc::default(),
            };
            let projects = Arc::new(
                crate::project::ProjectRegistry::new(
                    Arc::clone(&cfg),
                    Arc::new(crate::config::Env::default()),
                    store.clone(),
                    Arc::clone(&hub),
                    Arc::clone(&repos),
                    crate::run::model_hub::ModelHub::in_memory(&cfg, &crate::config::Env::default()).unwrap(),
                    shutdown.clone(),
                )
                .unwrap(),
            );
            if with_run {
                projects.install_runtime(
                    &cfg.project.name,
                    crate::project::ProjectRuntime::new(
                        ctx.clone(),
                        Arc::new(crate::run::gate::GateControl::new()),
                        None,
                        None,
                        shutdown.clone(),
                        None,
                    ),
                );
            }
            let state = PanelState {
                store: store.clone(),
                hub: Arc::clone(&hub),
                overview: Arc::new(OverviewSource::new(Arc::clone(&cfg), store.clone(), hub, vec![])),
                repos,
                owner_token: Arc::from(TOKEN),
                ca_fingerprint: Arc::from("test"),
                secure_cookie: false,
                login_gate: Arc::default(),
                live_every: Duration::from_secs(3600),
                shutdown: shutdown.clone(),
                projects,
                pages: crate::pages::Pages::default(),
            };
            Self { state, store, ctx: with_run.then_some(ctx), shutdown, dir }
        }

        /// Breaks the store for good, as a failing disk does: every read fails from here on.
        /// ([`Store::close`] stops only the writes.)
        async fn break_store(&self) {
            for file in ["andaime.db", "andaime.db-wal"] {
                let path = self.dir.path().join(file);
                let len = usize::try_from(std::fs::metadata(&path).unwrap().len()).unwrap();
                let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                std::io::Write::write_all(&mut f, &vec![0xff; len]).unwrap();
            }
            // The readers go by what they hold in memory until something is written.
            let _ = self.store.set_meta("broken", "yes").await;
            assert!(self.store.user_by_id("owner").await.is_err());
        }

        async fn seed(&self) {
            let s = &self.store;
            let run = s.current_run("demo").await.unwrap().id;
            s.upsert_agent(NewAgent {
                id: "builder-01".into(),
                run_id: run,
                cluster: "store".into(),
                role: "builder".into(),
            })
            .await
            .unwrap();
            let task = |key: &str, title: &str, deps: &[&str]| NewTask {
                key: key.into(),
                cluster: "store".into(),
                title: title.into(),
                kind: "build".into(),
                priority: "normal".into(),
                deps: deps.iter().map(|d| (*d).to_owned()).collect(),
                data: TaskData { description: format!("{title}, well"), ..TaskData::default() },
            };
            s.add_tasks(run, vec![task("a", "Checkout page", &[]), task("b", "Receipts", &["a"])])
                .await
                .unwrap()
                .unwrap();
            s.set_agent_work("builder-01", Some("T-001"), Some("w-02")).await.unwrap();
            s.start_agent_session(
                "builder-01",
                "task",
                Some("T-001"),
                &serde_json::to_string(&ChatMessage::user_text("packet")).unwrap(),
            )
            .await
            .unwrap();
        }
    }

    /// A WebSocket client just big enough for the live socket: text frames only.
    struct LiveSocket {
        s: TcpStream,
    }

    impl LiveSocket {
        async fn connect(port: u16) -> Self {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let req = format!(
                "GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
                 Authorization: Bearer {TOKEN}\r\n\r\n"
            );
            s.write_all(req.as_bytes()).await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(s.read_u8().await.unwrap());
            }
            let head = String::from_utf8_lossy(&head);
            assert!(head.starts_with("HTTP/1.1 101"), "{head}");
            Self { s }
        }

        async fn connect_cookie(port: u16, cookie: &str) -> Self {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let req = format!(
                "GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\n\
                 Upgrade: websocket\r\nConnection: Upgrade\r\nCookie: andaime_session={cookie}\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            );
            s.write_all(req.as_bytes()).await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(s.read_u8().await.unwrap());
            }
            let head = String::from_utf8_lossy(&head);
            assert!(head.starts_with("HTTP/1.1 101"), "{head}");
            Self { s }
        }

        /// Reads frames until the server's close frame and returns its close code.
        async fn recv_close(&mut self) -> Option<u16> {
            loop {
                let op = self.s.read_u8().await.ok()? & 0x0f;
                let len = match self.s.read_u8().await.ok()? & 0x7f {
                    126 => u64::from(self.s.read_u16().await.ok()?),
                    127 => self.s.read_u64().await.ok()?,
                    n => u64::from(n),
                };
                let mut payload = vec![0u8; usize::try_from(len).ok()?];
                self.s.read_exact(&mut payload).await.ok()?;
                if op == 8 {
                    let hi = payload.first().copied().unwrap_or(0);
                    let lo = payload.get(1).copied().unwrap_or(0);
                    return Some(u16::from_be_bytes([hi, lo]));
                }
            }
        }

        async fn send(&mut self, text: &str) {
            let payload = text.as_bytes();
            let mask = [7u8, 1, 9, 3];
            let mut frame = vec![0x81];
            match u8::try_from(payload.len()) {
                Ok(n) if n < 126 => frame.push(0x80 | n),
                _ => {
                    frame.push(0x80 | 126);
                    frame.extend(u16::try_from(payload.len()).unwrap().to_be_bytes());
                }
            }
            frame.extend(mask);
            frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
            self.s.write_all(&frame).await.unwrap();
        }

        async fn recv(&mut self) -> Value {
            loop {
                let op = self.s.read_u8().await.unwrap() & 0x0f;
                let len = match self.s.read_u8().await.unwrap() & 0x7f {
                    126 => u64::from(self.s.read_u16().await.unwrap()),
                    127 => self.s.read_u64().await.unwrap(),
                    n => u64::from(n),
                };
                let mut payload = vec![0u8; usize::try_from(len).unwrap()];
                self.s.read_exact(&mut payload).await.unwrap();
                if op == 1 {
                    return serde_json::from_slice(&payload).unwrap();
                }
            }
        }

        async fn until(&mut self, ok: impl Fn(&Value) -> bool) -> Value {
            let wait = async {
                loop {
                    let msg = self.recv().await;
                    if ok(&msg) {
                        return msg;
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(30), wait).await.unwrap()
        }
    }

    async fn principal_with(state: &PanelState, via: Via) -> Principal {
        let mut headers = HeaderMap::new();
        match via {
            Via::Bearer => {
                headers.insert(header::AUTHORIZATION, format!("Bearer {TOKEN}").parse().unwrap());
            }
            Via::Cookie => {
                let cookie = format!("test-cookie-{}", ulid::Ulid::new());
                state.store.create_session(&cookie, Duration::from_secs(600), "token").await.unwrap();
                headers.insert(header::COOKIE, format!("andaime_session={cookie}").parse().unwrap());
            }
        }
        Principal::load(state, &headers, &Extensions::new()).await.unwrap()
    }

    async fn enroll(store: &Store, name: &str) {
        store
            .create_token(andaime_store::NewToken {
                id: "t1",
                secret: "s",
                label: "",
                max_uses: 1,
                ttl: Duration::from_secs(600),
            })
            .await
            .unwrap();
        let caps = json!({"os": "linux", "arch": "x86_64", "hostname": "vm", "cpus": 8, "memory_mb": 16_384,
                          "disk_free_mb": 1, "isolation": "vm", "tools": [], "labels": [], "slots": 1});
        let req = andaime_store::Enrollment {
            token_id: "t1".into(),
            secret: "s".into(),
            name: name.into(),
            capabilities: caps,
        };
        store.enroll_worker(req, |id| Ok((String::new(), format!("fp-{id}")))).await.unwrap();
    }

    fn frame(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    fn entry_seqs(frame: &Value) -> Vec<i64> {
        frame["data"]["entries"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect()
    }

    fn stored(m: &ChatMessage) -> String {
        serde_json::to_string(m).unwrap()
    }

    #[test]
    fn client_messages_are_parsed_and_bounded() {
        assert_eq!(
            parse_client(r#"{"type":"subscribe","id":"win-1","what":"agent","agent":"builder-01"}"#),
            Some(ClientMsg::Subscribe {
                project: None,
                id: "win-1".into(),
                what: "agent".into(),
                target: Some("builder-01".into())
            })
        );
        assert_eq!(
            parse_client(r#"{"type":"subscribe","id":"win-2","what":"worker","worker":"w-01"}"#),
            Some(ClientMsg::Subscribe {
                project: None,
                id: "win-2".into(),
                what: "worker".into(),
                target: Some("w-01".into())
            })
        );
        assert_eq!(
            parse_client(r#"{"type":"subscribe","id":"bad","what":"task","agent":"T-001"}"#),
            Some(ClientMsg::Subscribe { project: None, id: "bad".into(), what: "task".into(), target: None })
        );
        assert_eq!(
            parse_client(r#"{"type":"unsubscribe","id":"win-1"}"#),
            Some(ClientMsg::Unsubscribe { project: None, id: "win-1".into() })
        );
        assert_eq!(
            parse_client(r#"{"type":"request","id":"r1","op":"tasks","args":{"offset":2,"limit":5}}"#),
            Some(ClientMsg::Request {
                project: None,
                id: "r1".into(),
                op: "tasks".into(),
                args: json!({"offset": 2, "limit": 5})
            })
        );
        assert_eq!(
            parse_client(r#"{"type":"request","id":"r2","op":"status"}"#),
            Some(ClientMsg::Request { project: None, id: "r2".into(), op: "status".into(), args: json!({}) })
        );
        assert_eq!(parse_client("not json"), None);
        assert_eq!(
            parse_client(r#"{"type":"watch","page":"agents","detail":null}"#),
            Some(ClientMsg::Watch { project: None, page: "agents".into(), detail: None })
        );
        assert_eq!(
            parse_client(r#"{"type":"watch","page":"fleet","detail":"w-01"}"#),
            Some(ClientMsg::Watch { project: None, page: "fleet".into(), detail: Some("w-01".into()) })
        );
        assert_eq!(
            parse_client(r#"{"type":"watch"}"#),
            Some(ClientMsg::Watch { project: None, page: String::new(), detail: None })
        );
        assert_eq!(parse_client(r#"{"type":"visible","on":false}"#), Some(ClientMsg::Visible { on: false }));
        assert_eq!(parse_client(r#"{"type":"visible"}"#), None);
        assert_eq!(parse_client(r#"{"type":"ping"}"#), Some(ClientMsg::Ping));
        assert_eq!(parse_client(r#"{"type":"other"}"#), None);
        let long = format!(
            r#"{{"type":"request","id":"x","op":"notes","args":{{"q":"{}"}}}}"#,
            "x".repeat(MAX_CLIENT_MESSAGE)
        );
        assert_eq!(parse_client(&long), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_requests_answer_ok_error_and_demo_shapes() {
        let rig = Rig::start(true).await;
        rig.seed().await;
        let state = &rig.state;
        let owner = principal_with(state, Via::Bearer).await;
        let cookie_owner = principal_with(state, Via::Cookie).await;

        let agents = frame(&request_frame(state, false, &owner, "r1", "agents", &json!({})).await);
        assert_eq!(
            (agents["type"].as_str(), agents["id"].as_str(), agents["ok"].as_bool()),
            (Some("response"), Some("r1"), Some(true))
        );
        assert_eq!(agents["data"]["agents"][0]["id"], "builder-01");

        let detail = frame(&request_frame(state, false, &owner, "r2", "agent", &json!({"id": "builder-01"})).await);
        assert_eq!(detail["data"]["id"], "builder-01");
        assert_eq!(detail["data"]["layers"].as_array().unwrap().len(), 5);

        let tasks = frame(&request_frame(state, false, &owner, "r3", "tasks", &json!({"offset": 0, "limit": 1})).await);
        assert_eq!(tasks["data"]["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(tasks["data"]["counts"]["total"], 2);
        let task = frame(&request_frame(state, false, &owner, "r4", "task", &json!({"id": "T-001"})).await);
        assert_eq!(task["data"]["title"], "Checkout page");

        let messages = frame(
            &request_frame(state, false, &owner, "r5", "agent_messages", &json!({"id": "builder-01", "session": 1}))
                .await,
        );
        assert_eq!(messages["data"]["agent"], "builder-01");
        assert_eq!(entry_seqs(&messages), [-1, 0]);
        let messages_after = frame(
            &request_frame(
                state,
                false,
                &owner,
                "r5b",
                "agent_messages",
                &json!({"id": "builder-01", "session": 1, "after": 0}),
            )
            .await,
        );
        assert!(entry_seqs(&messages_after).is_empty());
        let window = frame(&request_frame(state, false, &owner, "r6", "worker_agents", &json!({"id": "w-99"})).await);
        assert_eq!((window["ok"].as_bool(), window["status"].as_u64()), (Some(false), Some(404)));

        let missing = frame(&request_frame(state, false, &owner, "e1", "agent", &json!({"id": "nobody"})).await);
        assert_eq!((missing["ok"].as_bool(), missing["status"].as_u64()), (Some(false), Some(404)));
        assert_eq!(missing["error"], "no such agent");
        let unknown = frame(&request_frame(state, false, &owner, "e2", "no_such_op", &json!({})).await);
        assert_eq!((unknown["ok"].as_bool(), unknown["status"].as_u64()), (Some(false), Some(400)));
        let bad_args = frame(&request_frame(state, false, &owner, "e3", "agent", &json!({})).await);
        assert_eq!((bad_args["ok"].as_bool(), bad_args["status"].as_u64()), (Some(false), Some(400)));

        let notes = frame(&request_frame(state, false, &owner, "r7", "notes", &json!({"q": "links"})).await);
        assert_eq!(notes["data"], json!({"notes": []}));
        let status = frame(&request_frame(state, false, &owner, "r8", "status", &json!({})).await);
        assert_eq!(
            (status["data"]["configured"].as_bool(), status["data"]["project"].as_str()),
            (Some(true), Some("demo"))
        );

        let demo_agents = frame(&request_frame(state, true, &owner, "d1", "agents", &json!({})).await);
        assert_eq!(demo_agents["data"]["agents"].as_array().unwrap().len(), 14);
        let demo_overview = frame(&request_frame(state, true, &cookie_owner, "d2", "overview", &json!({})).await);
        assert_eq!(demo_overview["data"]["demo"], true);
        let demo_worker =
            frame(&request_frame(state, true, &owner, "d3", "worker_agents", &json!({"id": "w-01"})).await);
        assert_eq!(demo_worker["data"]["name"], "metal-01");
        let demo_missing =
            frame(&request_frame(state, true, &owner, "d4", "worker_agents", &json!({"id": "w-99"})).await);
        assert_eq!(demo_missing["status"], 404);
        let demo_playbook = frame(
            &request_frame(
                state,
                true,
                &owner,
                "d5",
                "playbook_text",
                &json!({"name": "build-web", "hash": "00000000"}),
            )
            .await,
        );
        assert_eq!(demo_playbook["status"], 404);
        rig.shutdown.cancel();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_a_run_pages_stay_empty_and_details_are_missing() {
        let rig = Rig::start(false).await;
        let state = &rig.state;
        let owner = principal_with(state, Via::Bearer).await;
        let agents = frame(&request_frame(state, false, &owner, "r1", "agents", &json!({})).await);
        assert_eq!(agents["ok"], true);
        assert_eq!(agents["data"]["agents"], json!([]));
        let detail = frame(&request_frame(state, false, &owner, "r2", "agent", &json!({"id": "builder-01"})).await);
        assert_eq!((detail["ok"].as_bool(), detail["status"].as_u64()), (Some(false), Some(404)));
        let status = frame(&request_frame(state, false, &owner, "r3", "status", &json!({})).await);
        assert_eq!((status["data"]["configured"].as_bool(), status["data"]["run"].is_null()), (Some(false), true));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_agent_subscription_pushes_deltas_resets_on_a_new_session_and_unsubscribes() {
        let rig = Rig::start(true).await;
        rig.seed().await;
        let state = &rig.state;
        let owner = principal_with(state, Via::Bearer).await;
        let s = &rig.store;
        let mut subs = Subscriptions::new();

        let initial = frame(
            &subs.subscribe(state, false, &owner, "demo", "win-1".into(), "agent", Some("builder-01".into())).await,
        );
        assert_eq!(initial["type"], "transcript");
        assert_eq!(initial["id"], "win-1");
        assert_eq!(initial["data"]["agent"], "builder-01");
        assert_eq!(entry_seqs(&initial), [-1, 0], "the full transcript comes first");
        assert!(!subs.is_empty());

        s.put_message("builder-01", 1, 1, &stored(&ChatMessage::assistant_text("one")), Some("qwen")).await.unwrap();
        subs.on_run_event("demo", &RunEvent::Agent { id: "builder-01".into() });
        let delta = frame(&subs.refresh_due(state, false, &owner, Instant::now()).await[0]);
        assert_eq!(delta["type"], "transcript");
        assert_eq!(entry_seqs(&delta), [1], "only entries after the last seq");
        assert!(
            subs.refresh_due(state, false, &owner, Instant::now()).await.is_empty(),
            "an unchanged window is not sent"
        );

        s.put_message("builder-01", 1, 2, &stored(&ChatMessage::assistant_text("two")), Some("qwen")).await.unwrap();
        subs.on_run_event("demo", &RunEvent::Agent { id: "builder-01".into() });
        let delta = frame(&subs.refresh_due(state, false, &owner, Instant::now()).await[0]);
        assert_eq!(entry_seqs(&delta), [2]);

        let session = s
            .start_agent_session(
                "builder-01",
                "task",
                None,
                &serde_json::to_string(&ChatMessage::user_text("new packet")).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(session, 2);
        s.put_message("builder-01", session, 1, &stored(&ChatMessage::assistant_text("fresh")), Some("qwen"))
            .await
            .unwrap();
        subs.on_run_event("demo", &RunEvent::Agent { id: "builder-01".into() });
        let reset = frame(&subs.refresh_due(state, false, &owner, Instant::now()).await[0]);
        assert_eq!(reset["data"]["session"], 2);
        assert_eq!(entry_seqs(&reset), [-1, 0, 1], "a new session starts with the full transcript");

        s.put_message("builder-01", session, 2, &stored(&ChatMessage::assistant_text("fresh again")), Some("qwen"))
            .await
            .unwrap();
        subs.on_run_event("demo", &RunEvent::Agent { id: "builder-01".into() });
        let delta = frame(&subs.refresh_due(state, false, &owner, Instant::now()).await[0]);
        assert_eq!(entry_seqs(&delta), [2], "the cursor restarted with the new session");

        subs.unsubscribe("win-1");
        subs.unsubscribe("never-subscribed");
        assert!(subs.is_empty());
        subs.on_run_event("demo", &RunEvent::Agent { id: "builder-01".into() });
        assert!(subs.refresh_due(state, false, &owner, Instant::now()).await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_thinking_agent_pushes_live_turn_changes_without_an_event() {
        let rig = Rig::start(true).await;
        rig.seed().await;
        let state = &rig.state;
        let owner = principal_with(state, Via::Bearer).await;
        let s = &rig.store;
        s.set_agent_activity("builder-01", AgentState::Thinking, "qwen").await.unwrap();
        let mut subs = Subscriptions::new();
        let initial = frame(
            &subs.subscribe(state, false, &owner, "demo", "live".into(), "agent", Some("builder-01".into())).await,
        );
        assert_eq!(initial["data"]["state"], "thinking");
        assert_eq!(initial["data"]["live"], Value::Null);

        let slot = rig.ctx.as_ref().unwrap().live.slot("builder-01").unwrap();
        crate::run::live::start(&slot, 1, 1234);
        crate::run::live::apply(&slot, 1, &andaime_core::StreamEvent::TextDelta { text: "working".into() });
        let second = Duration::from_secs(1);
        let mut now = Instant::now() + second;
        let frames = subs.refresh_due(state, false, &owner, now).await;
        assert_eq!(frames.len(), 1);
        let live = frame(&frames[0]);
        assert_eq!(live["data"]["live"]["text"], "working");
        assert!(entry_seqs(&live).is_empty(), "no stored entries changed");
        now += second;
        assert!(subs.refresh_due(state, false, &owner, now).await.is_empty(), "an unchanged live turn is not repeated");

        crate::run::live::apply(&slot, 1, &andaime_core::StreamEvent::TextDelta { text: " more".into() });
        assert!(
            subs.refresh_due(state, false, &owner, now + second / 2).await.is_empty(),
            "the turn in flight goes out once a second, not with every word"
        );
        now += second;
        let frames = subs.refresh_due(state, false, &owner, now).await;
        assert_eq!(frames.len(), 1);
        assert_eq!(frame(&frames[0])["data"]["live"]["text"], "working more");

        s.put_message("builder-01", 1, 1, &stored(&ChatMessage::assistant_text("stored")), Some("qwen")).await.unwrap();
        now += second;
        let frames = subs.refresh_due(state, false, &owner, now).await;
        assert_eq!(frames.len(), 1);
        assert_eq!(entry_seqs(&frame(&frames[0])), [1]);
        now += second;
        assert!(
            subs.refresh_due(state, false, &owner, now).await.is_empty(),
            "a stored entry's delta is not followed by an empty push while still thinking"
        );
    }

    /// One failed read ended an agent's or a worker's window: it stood still until reopened. It
    /// stays subscribed, is told once, is read again after growing waits, and gets the first good
    /// read whether or not anything changed, which clears its error.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_window_outlives_failed_reads_and_gets_the_next_good_one() {
        let rig = Rig::start(true).await;
        rig.seed().await;
        enroll(&rig.store, "w-01").await;
        // The same project on a store that answers nothing.
        let failing = Rig::start(true).await;
        failing.break_store().await;
        let owner = principal_with(&rig.state, Via::Bearer).await;
        let (good, bad) = (&rig.state, &failing.state);
        let kinds = |frames: &[String]| {
            let mut kinds: Vec<String> = frames.iter().map(|f| frame(f)["type"].as_str().unwrap().to_owned()).collect();
            kinds.sort();
            kinds
        };

        let mut subs = Subscriptions::new();
        subs.subscribe(good, false, &owner, "demo", "a".into(), "agent", Some("builder-01".into())).await;
        subs.subscribe(good, false, &owner, "demo", "w".into(), "worker", Some("w-01".into())).await;
        subs.mark_all_dirty();
        let start = Instant::now();
        let ms = |n: u64| start + Duration::from_millis(n);
        let told = subs.refresh_due(bad, false, &owner, ms(0)).await;
        assert_eq!(kinds(&told), ["subscription_error", "subscription_error"]);
        assert!(told.iter().all(|f| frame(f)["status"] == 500), "{told:?}");
        assert!(subs.refresh_due(good, false, &owner, ms(900)).await.is_empty(), "it waits a second first");
        assert!(subs.refresh_due(bad, false, &owner, ms(1000)).await.is_empty(), "the window knows already");
        assert!(subs.refresh_due(good, false, &owner, ms(2900)).await.is_empty(), "then two");
        let back = subs.refresh_due(good, false, &owner, ms(3000)).await;
        assert_eq!(kinds(&back), ["transcript", "worker_window"], "unchanged, and sent all the same");

        // One opened while the store fails is filled as soon as it answers.
        let mut subs = Subscriptions::new();
        let refused =
            frame(&subs.subscribe(bad, false, &owner, "demo", "a".into(), "agent", Some("builder-01".into())).await);
        assert_eq!((refused["type"].as_str(), refused["status"].as_u64()), (Some("subscription_error"), Some(500)));
        let filled = subs.refresh_due(good, false, &owner, Instant::now() + RETRY_FIRST).await;
        assert_eq!(kinds(&filled), ["transcript"]);
        assert_eq!(entry_seqs(&frame(&filled[0])), [-1, 0], "from the start");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_subscriptions_push_on_events_and_demo_matches_http() {
        let rig = Rig::start(true).await;
        rig.seed().await;
        let state = &rig.state;
        let owner = principal_with(state, Via::Bearer).await;
        let mut subs = Subscriptions::new();
        let error =
            frame(&subs.subscribe(state, false, &owner, "demo", "bad".into(), "worker", Some("w-99".into())).await);
        assert_eq!((error["type"].as_str(), error["status"].as_u64()), (Some("subscription_error"), Some(404)));
        assert!(subs.is_empty(), "a failed subscribe is not kept");

        let initial = frame(
            &subs.subscribe(state, true, &owner, "demo", "demo-worker".into(), "worker", Some("w-01".into())).await,
        );
        assert_eq!(
            (initial["type"].as_str(), initial["data"]["name"].as_str()),
            (Some("worker_window"), Some("metal-01"))
        );
        let missing =
            frame(&subs.subscribe(state, true, &owner, "demo", "bad-demo".into(), "worker", Some("w-99".into())).await);
        assert_eq!((missing["type"].as_str(), missing["status"].as_u64()), (Some("subscription_error"), Some(404)));

        let demo_agent = frame(
            &subs.subscribe(state, true, &owner, "demo", "demo-agent".into(), "agent", Some("anyone".into())).await,
        );
        assert_eq!(demo_agent["type"], "transcript");
        assert_eq!(demo_agent["data"]["agent"], "anyone");
        assert_eq!(serde_json::to_value(demo_transcript("anyone", None).unwrap().0).unwrap()["agent"], "anyone");
        assert_eq!(serde_json::to_value(demo_worker_window("w-01").unwrap()).unwrap()["name"], "metal-01");

        enroll(&rig.store, "w-01").await;
        let mut live_subs = Subscriptions::new();
        let w = frame(
            &live_subs.subscribe(state, false, &owner, "demo", "worker".into(), "worker", Some("w-01".into())).await,
        );
        assert_eq!(w["type"], "worker_window");
        assert_eq!(w["data"]["agents"], json!([]));
        live_subs.workers_changed();
        assert!(
            live_subs.refresh_due(state, false, &owner, Instant::now()).await.is_empty(),
            "unchanged worker window is not repeated"
        );
        live_subs.unsubscribe("worker");
        assert!(live_subs.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscriptions_are_capped_per_socket() {
        let rig = Rig::start(false).await;
        let owner = principal_with(&rig.state, Via::Bearer).await;
        let mut subs = Subscriptions::new();
        for n in 0..MAX_SUBSCRIPTIONS {
            let frame = frame(
                &subs
                    .subscribe(&rig.state, true, &owner, "demo", format!("win-{n}"), "agent", Some("anyone".into()))
                    .await,
            );
            assert_eq!(frame["type"], "transcript", "subscription {n}");
        }
        let over = frame(
            &subs.subscribe(&rig.state, true, &owner, "demo", "over".into(), "agent", Some("anyone".into())).await,
        );
        assert_eq!((over["type"].as_str(), over["status"].as_u64()), (Some("subscription_error"), Some(429)));
        let replaced = frame(
            &subs.subscribe(&rig.state, true, &owner, "demo", "win-0".into(), "agent", Some("anyone".into())).await,
        );
        assert_eq!(replaced["type"], "transcript", "reusing a key does not need another slot");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_one_live_socket_multiplexes_watch_subscriptions_and_requests() {
        let rig = Rig::start(true).await;
        rig.seed().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve::serve(
            listener,
            None,
            crate::panel::router(rig.state.clone()),
            ServeLimits::default(),
            rig.shutdown.clone(),
        ));
        let mut live = LiveSocket::connect(port).await;

        live.send(r#"{"type":"request","id":"r1","op":"status","args":{}}"#).await;
        let response = live.until(|m| m["type"] == "response" && m["id"] == "r1").await;
        assert_eq!((response["ok"].as_bool(), response["data"]["project"].as_str()), (Some(true), Some("demo")));

        live.send(r#"{"type":"subscribe","id":"agent:builder-01","what":"agent","agent":"builder-01"}"#).await;
        let initial = live.until(|m| m["type"] == "transcript" && m["id"] == "agent:builder-01").await;
        assert_eq!(initial["data"]["agent"], "builder-01");

        live.send(r#"{"type":"watch","page":"agents","detail":"builder-01"}"#).await;
        let _ = live.until(|m| m["type"] == "agents").await;
        rig.store
            .put_message("builder-01", 1, 1, &stored(&ChatMessage::assistant_text("over the socket")), Some("qwen"))
            .await
            .unwrap();
        rig.ctx.as_ref().unwrap().emit(RunEvent::Agent { id: "builder-01".into() });
        let delta = live.until(|m| m["type"] == "transcript" && m["id"] == "agent:builder-01").await;
        assert_eq!(entry_seqs(&delta), [1]);

        // Switching the watched page leaves the floating window's subscription alone.
        live.send(r#"{"type":"watch","page":"fleet","detail":null}"#).await;
        let _ = live.until(|m| m["type"] == "fleet").await;
        rig.store
            .put_message("builder-01", 1, 2, &stored(&ChatMessage::assistant_text("still subscribed")), Some("qwen"))
            .await
            .unwrap();
        rig.ctx.as_ref().unwrap().emit(RunEvent::Agent { id: "builder-01".into() });
        let delta = live.until(|m| m["type"] == "transcript" && m["id"] == "agent:builder-01").await;
        assert_eq!(entry_seqs(&delta), [2]);

        live.send(r#"{"type":"unsubscribe","id":"agent:builder-01"}"#).await;
        live.send(r#"{"type":"request","id":"r2","op":"agents","args":{}}"#).await;
        let after = live.until(|m| m["type"] == "response" && m["id"] == "r2").await;
        assert_eq!(after["ok"], true);

        rig.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(30), server).await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_live_socket_enforces_permissions_revalidates_and_closes_on_revocation() {
        let rig = Rig::start(true).await;
        rig.seed().await;
        let s = &rig.store;
        s.create_user(NewUser {
            id: "u-viewer",
            username: "viewer",
            display_name: "Viewer",
            email: None,
            global_role: GlobalRole::Member,
            metadata: "{}",
        })
        .await
        .unwrap();
        s.set_member("demo", "u-viewer", ProjectRole::Viewer, "owner").await.unwrap();
        s.create_session_for_user("u-viewer", "viewer-cookie", Duration::from_secs(600), "password", "password")
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve::serve(
            listener,
            None,
            crate::panel::router(rig.state.clone()),
            ServeLimits::default(),
            rig.shutdown.clone(),
        ));
        let mut live = LiveSocket::connect_cookie(port, "viewer-cookie").await;

        // A viewer reads project pages.
        live.send(r#"{"type":"request","id":"r1","op":"agents","args":{}}"#).await;
        let ok = live.until(|m| m["type"] == "response" && m["id"] == "r1").await;
        assert_eq!(ok["ok"], true);

        // Global pages and worker subscriptions are denied.
        live.send(r#"{"type":"request","id":"r2","op":"fleet","args":{}}"#).await;
        let denied = live.until(|m| m["type"] == "response" && m["id"] == "r2").await;
        assert_eq!((denied["ok"].as_bool(), denied["status"].as_u64()), (Some(false), Some(403)));
        live.send(r#"{"type":"subscribe","id":"w","what":"worker","worker":"w-02"}"#).await;
        let refused_worker = live.until(|m| m["type"] == "subscription_error" && m["id"] == "w").await;
        assert_eq!(refused_worker["status"], 403);

        // An agent subscription is allowed while the membership stands.
        live.send(r#"{"type":"subscribe","id":"a1","what":"agent","agent":"builder-01"}"#).await;
        let transcript = live.until(|m| m["type"] == "transcript" && m["id"] == "a1").await;
        assert_eq!(transcript["data"]["agent"], "builder-01");

        // Removing the membership takes effect on the next tick (dropping the subscription) and
        // on the next frame.
        s.remove_member("demo", "u-viewer").await.unwrap();
        let dropped = live.until(|m| m["type"] == "subscription_error" && m["id"] == "a1").await;
        assert!(dropped["status"].as_u64().is_some_and(|status| status == 404 || status == 403), "{dropped}");
        live.send(r#"{"type":"request","id":"r3","op":"agents","args":{}}"#).await;
        let no_member = live.until(|m| m["type"] == "response" && m["id"] == "r3").await;
        assert_eq!((no_member["ok"].as_bool(), no_member["status"].as_u64()), (Some(false), Some(404)));

        // Revoking the session closes the socket with the auth close code within the five seconds
        // between two checks, though its client says nothing.
        s.revoke_session("viewer-cookie").await.unwrap();
        let code = tokio::time::timeout(Duration::from_secs(10), live.recv_close()).await.unwrap();
        assert_eq!(code, Some(crate::auth::WS_AUTH_CLOSE));

        rig.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(30), server).await.unwrap().unwrap();
    }

    /// A store that fails is not a sign-in that ended, and not an empty panel: the socket stays,
    /// the watched page and the Overview say what is wrong, and no empty list goes out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failing_store_shows_on_the_page_and_signs_nobody_out() {
        let rig = Rig::start(true).await;
        rig.seed().await;
        rig.store.create_session("owner-cookie", Duration::from_secs(600), "token").await.unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve::serve(
            listener,
            None,
            crate::panel::router(rig.state.clone()),
            ServeLimits::default(),
            rig.shutdown.clone(),
        ));
        let mut live = LiveSocket::connect_cookie(port, "owner-cookie").await;
        live.until(|m| m["type"] == "projects").await;
        live.until(|m| m["type"] == "overview").await;
        live.send(r#"{"type":"watch","page":"tasks","detail":"T-001"}"#).await;
        live.until(|m| m["type"] == "task").await;

        rig.break_store().await;
        let ctx = rig.ctx.clone().unwrap();
        // The projects changed too: their list is due.
        rig.state.projects.install_runtime(
            "demo",
            crate::project::ProjectRuntime::new(
                ctx.clone(),
                Arc::new(crate::run::gate::GateControl::new()),
                None,
                None,
                rig.shutdown.clone(),
                None,
            ),
        );
        ctx.emit(RunEvent::Run);
        let mut failed = std::collections::BTreeSet::new();
        // Past a check of the sign-in: `recv` fails on a closed socket.
        let end = Instant::now() + Duration::from_secs(7);
        while let Ok(m) = tokio::time::timeout_at(end, live.recv()).await {
            assert_eq!(m["type"], "page_error", "{m}");
            assert_eq!((m["project"].as_str(), m["status"].as_u64()), (Some("demo"), Some(500)), "{m}");
            failed.insert(m["page"].as_str().unwrap().to_owned());
        }
        assert_eq!(failed.into_iter().collect::<Vec<_>>(), ["overview", "tasks"]);

        rig.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(30), server).await.unwrap().unwrap();
    }

    /// The Tasks page is large and changes all the time in a busy run: it goes out at most every
    /// two seconds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_tasks_page_is_pushed_at_most_every_two_seconds() {
        let rig = Rig::start(true).await;
        rig.seed().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve::serve(
            listener,
            None,
            crate::panel::router(rig.state.clone()),
            ServeLimits::default(),
            rig.shutdown.clone(),
        ));
        let mut live = LiveSocket::connect(port).await;
        live.send(r#"{"type":"watch","page":"tasks","detail":null}"#).await;
        live.until(|m| m["type"] == "tasks").await;
        let first = Instant::now();
        rig.store.set_task_state("T-001", andaime_store::TaskState::Paused, None).await.unwrap();
        rig.ctx.as_ref().unwrap().emit(RunEvent::Task { id: "T-001".into() });
        let next = live.until(|m| m["type"] == "tasks").await;
        assert_eq!(next["data"]["tasks"][0]["state"], "paused");
        // Less what the first one took to get here.
        assert!(first.elapsed() > Duration::from_millis(1500), "{:?}", first.elapsed());

        rig.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(30), server).await.unwrap().unwrap();
    }
}
