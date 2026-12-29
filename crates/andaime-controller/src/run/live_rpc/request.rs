//! One-off reads: a request, what it needs to be allowed, and its answer.

use super::{RpcError, encode};
use crate::auth::{Permission, Principal, authorize};
use crate::pages::Page;
use crate::panel::{ApiError, PanelState};
use crate::run::api::{agent_data, agents_data, notes_data, status_data, task_data, tasks_data};
use crate::run::window::{agent_messages_data, worker_agents_data};
use serde_json::{Map, Value, json};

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

#[cfg(test)]
#[path = "request_tests.rs"]
mod tests;
