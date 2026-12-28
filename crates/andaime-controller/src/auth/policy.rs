//! The permission catalogue, the role grant matrix, and the HTTP route policy table.
//!
//! Deny by default: a permission not granted to a role is false. The matrix is one table: the
//! HTTP extractors, the WebSocket RPC/subscription checks, and the unit tests all go through
//! [`global_role_grants`] and [`project_role_grants`].

use andaime_store::{GlobalRole, ProjectRole};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Where a permission applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    Global,
    Project,
}

macro_rules! permissions {
    ($($variant:ident => ($text:literal, $scope:ident)),+ $(,)?) => {
        /// A closed permission catalogue. Names are stable once shown by the API/UI.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Permission {
            $($variant,)+
        }

        impl Permission {
            /// Every permission in the catalogue.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// The stable wire name (`system.users.read`, `agent.pause`, …).
            #[must_use]
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }

            /// Where this permission applies.
            #[must_use]
            pub fn scope(self) -> Scope {
                match self {
                    $(Self::$variant => Scope::$scope,)+
                }
            }
        }

        impl fmt::Display for Permission {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl Serialize for Permission {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for Permission {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let text = String::deserialize(d)?;
                text.parse().map_err(serde::de::Error::custom)
            }
        }

        impl FromStr for Permission {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, String> {
                match s {
                    $($text => Ok(Self::$variant),)+
                    other => Err(format!("unknown permission `{other}`")),
                }
            }
        }
    };
}

permissions! {
    // Global permissions.
    SystemUsersRead => ("system.users.read", Global),
    SystemUsersManage => ("system.users.manage", Global),
    SystemRolesRead => ("system.roles.read", Global),
    SystemRolesManage => ("system.roles.manage", Global),
    SystemSessionsManage => ("system.sessions.manage", Global),
    SystemInvitationsManage => ("system.invitations.manage", Global),
    SystemAuditRead => ("system.audit.read", Global),
    SystemProjectsCreate => ("system.projects.create", Global),
    SystemFleetRead => ("system.fleet.read", Global),
    SystemFleetManage => ("system.fleet.manage", Global),
    SystemTokensRead => ("system.tokens.read", Global),
    SystemTokensManage => ("system.tokens.manage", Global),
    SystemProvidersRead => ("system.providers.read", Global),
    SystemProvidersManage => ("system.providers.manage", Global),
    SystemSettingsRead => ("system.settings.read", Global),
    SystemSettingsManage => ("system.settings.manage", Global),
    SystemBudgetRead => ("system.budget.read", Global),
    SystemBudgetManage => ("system.budget.manage", Global),
    SystemPlaybooksRead => ("system.playbooks.read", Global),
    SystemPlaybooksManage => ("system.playbooks.manage", Global),
    SystemEventsRead => ("system.events.read", Global),

    // Project-scoped permissions.
    ProjectRead => ("project.read", Project),
    ProjectConfigure => ("project.configure", Project),
    ProjectImport => ("project.import", Project),
    ProjectLifecycleStart => ("project.lifecycle.start", Project),
    ProjectLifecyclePause => ("project.lifecycle.pause", Project),
    ProjectLifecycleArchive => ("project.lifecycle.archive", Project),
    ProjectLifecycleUnarchive => ("project.lifecycle.unarchive", Project),
    ProjectLifecycleDelete => ("project.lifecycle.delete", Project),
    ProjectMembersRead => ("project.members.read", Project),
    ProjectMembersManage => ("project.members.manage", Project),
    ProjectMembersInvite => ("project.members.invite", Project),
    ProjectAuditRead => ("project.audit.read", Project),
    ProjectUsageRead => ("project.usage.read", Project),
    ProjectSpendApprove => ("project.spend.approve", Project),
    RunRead => ("run.read", Project),
    RunPause => ("run.pause", Project),
    RunResume => ("run.resume", Project),
    RunPhase => ("run.phase", Project),
    RunNew => ("run.new", Project),
    ClusterPause => ("cluster.pause", Project),
    AgentRead => ("agent.read", Project),
    AgentCreate => ("agent.create", Project),
    AgentMessage => ("agent.message", Project),
    AgentPause => ("agent.pause", Project),
    AgentResume => ("agent.resume", Project),
    AgentStop => ("agent.stop", Project),
    AgentRestart => ("agent.restart", Project),
    TaskRead => ("task.read", Project),
    TaskAdd => ("task.add", Project),
    TaskPriority => ("task.priority", Project),
    TaskReassign => ("task.reassign", Project),
    TaskRetire => ("task.retire", Project),
    TaskSplit => ("task.split", Project),
    TaskLease => ("task.lease", Project),
    GateRead => ("gate.read", Project),
    GateDecide => ("gate.decide", Project),
    DeskRead => ("desk.read", Project),
    DeskAnswer => ("desk.answer", Project),
    NoteRead => ("note.read", Project),
    NoteAdd => ("note.add", Project),
}

impl Permission {
    /// Read-only project permissions: granted to the global Auditor and the project Auditor.
    #[must_use]
    pub fn is_project_read(self) -> bool {
        matches!(
            self,
            Self::ProjectRead
                | Self::ProjectMembersRead
                | Self::ProjectAuditRead
                | Self::ProjectUsageRead
                | Self::RunRead
                | Self::AgentRead
                | Self::TaskRead
                | Self::GateRead
                | Self::DeskRead
                | Self::NoteRead
        )
    }

    /// Read-only global permissions: granted to the global Auditor.
    #[must_use]
    pub fn is_global_read(self) -> bool {
        matches!(
            self,
            Self::SystemUsersRead
                | Self::SystemRolesRead
                | Self::SystemAuditRead
                | Self::SystemFleetRead
                | Self::SystemTokensRead
                | Self::SystemProvidersRead
                | Self::SystemSettingsRead
                | Self::SystemBudgetRead
                | Self::SystemPlaybooksRead
                | Self::SystemEventsRead
        )
    }
}

/// Whether `role` grants `perm` at controller scope. Admin is an explicit total grant; Auditor
/// gets read-only grants only; Member has no global grants.
#[must_use]
pub fn global_role_grants(role: GlobalRole, perm: Permission) -> bool {
    match role {
        GlobalRole::Admin => true,
        GlobalRole::Auditor => match perm.scope() {
            Scope::Global => perm.is_global_read(),
            Scope::Project => perm.is_project_read(),
        },
        GlobalRole::Member => false,
    }
}

/// Whether a project role grants `perm` inside its project. Global permissions are never granted
/// by a project role.
#[must_use]
pub fn project_role_grants(role: ProjectRole, perm: Permission) -> bool {
    if perm.scope() != Scope::Project {
        return false;
    }
    let view = matches!(
        perm,
        Permission::ProjectRead
            | Permission::ProjectMembersRead
            | Permission::RunRead
            | Permission::AgentRead
            | Permission::TaskRead
            | Permission::GateRead
            | Permission::DeskRead
            | Permission::NoteRead
    );
    let developer = view
        || matches!(
            perm,
            Permission::AgentMessage
                | Permission::TaskAdd
                | Permission::TaskPriority
                | Permission::TaskReassign
                | Permission::TaskRetire
                | Permission::TaskSplit
                | Permission::TaskLease
                | Permission::NoteAdd
        );
    let operator = developer
        || matches!(
            perm,
            Permission::ProjectLifecycleStart
                | Permission::ProjectLifecyclePause
                | Permission::ProjectUsageRead
                | Permission::RunPause
                | Permission::RunResume
                | Permission::RunPhase
                | Permission::RunNew
                | Permission::ClusterPause
                | Permission::AgentCreate
                | Permission::AgentPause
                | Permission::AgentResume
                | Permission::AgentStop
                | Permission::AgentRestart
                | Permission::GateDecide
                | Permission::DeskAnswer
        );
    let owner = operator
        || matches!(
            perm,
            Permission::ProjectConfigure
                | Permission::ProjectLifecycleArchive
                | Permission::ProjectLifecycleUnarchive
                | Permission::ProjectLifecycleDelete
                | Permission::ProjectMembersManage
                | Permission::ProjectMembersInvite
                | Permission::ProjectAuditRead
                | Permission::ProjectSpendApprove
        );
    let auditor = perm.is_project_read();
    match role {
        ProjectRole::Owner => owner,
        ProjectRole::Operator => operator,
        ProjectRole::Developer => developer,
        ProjectRole::Viewer => view,
        ProjectRole::Auditor => auditor,
    }
}

/// One row of the central HTTP route policy table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoutePolicy {
    pub method: &'static str,
    pub path: &'static str,
    /// `None` for public endpoints (`/api/login`, `/api/health`) and self-service endpoints that
    /// need only an authenticated principal (`/api/auth/me`, `/api/auth/password`, logout).
    pub permission: Option<Permission>,
}

/// The HTTP API routes and the permission each requires. The extractors in the handlers enforce
/// the same permissions; this table is the single readable matrix (and the audit test checks it
/// stays complete).
pub const ROUTE_POLICY: &[RoutePolicy] = &[
    RoutePolicy { method: "GET", path: "/api/health", permission: None },
    RoutePolicy { method: "POST", path: "/api/login", permission: None },
    RoutePolicy { method: "POST", path: "/api/logout", permission: None },
    RoutePolicy { method: "GET", path: "/api/overview", permission: Some(Permission::ProjectRead) },
    RoutePolicy { method: "GET", path: "/api/live", permission: Some(Permission::ProjectRead) },
    RoutePolicy { method: "GET", path: "/api/workers", permission: Some(Permission::SystemFleetRead) },
    RoutePolicy { method: "POST", path: "/api/workers/{id}/exec", permission: Some(Permission::SystemFleetManage) },
    RoutePolicy { method: "POST", path: "/api/workers/{id}/drain", permission: Some(Permission::SystemFleetManage) },
    RoutePolicy { method: "POST", path: "/api/workers/{id}/doctor", permission: Some(Permission::SystemFleetManage) },
    RoutePolicy { method: "POST", path: "/api/workers/{id}/repair", permission: Some(Permission::SystemFleetManage) },
    RoutePolicy { method: "POST", path: "/api/workers/{id}/undrain", permission: Some(Permission::SystemFleetManage) },
    RoutePolicy { method: "GET", path: "/api/workers/{id}/operations", permission: Some(Permission::SystemFleetRead) },
    RoutePolicy { method: "POST", path: "/api/workers/{id}/revoke", permission: Some(Permission::SystemFleetManage) },
    RoutePolicy { method: "POST", path: "/api/workers/{id}/rekey", permission: Some(Permission::SystemFleetManage) },
    RoutePolicy { method: "GET", path: "/api/workers/{id}/agents", permission: Some(Permission::SystemFleetRead) },
    RoutePolicy { method: "GET", path: "/api/execs", permission: Some(Permission::SystemFleetRead) },
    RoutePolicy { method: "GET", path: "/api/execs/{id}", permission: Some(Permission::SystemFleetRead) },
    RoutePolicy { method: "GET", path: "/api/updates", permission: Some(Permission::SystemFleetRead) },
    RoutePolicy { method: "POST", path: "/api/updates", permission: Some(Permission::SystemFleetManage) },
    RoutePolicy { method: "POST", path: "/api/updates/stop", permission: Some(Permission::SystemFleetManage) },
    RoutePolicy { method: "GET", path: "/api/tokens", permission: Some(Permission::SystemTokensRead) },
    RoutePolicy { method: "POST", path: "/api/tokens", permission: Some(Permission::SystemTokensManage) },
    RoutePolicy { method: "DELETE", path: "/api/tokens/{id}", permission: Some(Permission::SystemTokensManage) },
    RoutePolicy { method: "GET", path: "/api/events", permission: Some(Permission::SystemEventsRead) },
    RoutePolicy { method: "POST", path: "/api/run/pause", permission: Some(Permission::RunPause) },
    RoutePolicy { method: "POST", path: "/api/repo/import", permission: Some(Permission::ProjectImport) },
    RoutePolicy { method: "GET", path: "/api/providers", permission: Some(Permission::SystemProvidersRead) },
    RoutePolicy { method: "GET", path: "/api/network", permission: Some(Permission::SystemSettingsRead) },
    RoutePolicy { method: "GET", path: "/api/improve", permission: Some(Permission::SystemPlaybooksRead) },
    RoutePolicy {
        method: "GET",
        path: "/api/playbooks/{name}/{hash}",
        permission: Some(Permission::SystemPlaybooksRead),
    },
    RoutePolicy { method: "GET", path: "/api/settings", permission: Some(Permission::SystemSettingsRead) },
    RoutePolicy { method: "GET", path: "/api/skills", permission: Some(Permission::TaskRead) },
    RoutePolicy { method: "GET", path: "/api/skills/{name}", permission: Some(Permission::TaskRead) },
    RoutePolicy { method: "GET", path: "/api/agents", permission: Some(Permission::AgentRead) },
    RoutePolicy { method: "POST", path: "/api/agents", permission: Some(Permission::AgentCreate) },
    RoutePolicy { method: "GET", path: "/api/agents/{id}", permission: Some(Permission::AgentRead) },
    RoutePolicy { method: "GET", path: "/api/agents/{id}/messages", permission: Some(Permission::AgentRead) },
    RoutePolicy { method: "GET", path: "/api/pictures/{file}", permission: Some(Permission::AgentRead) },
    RoutePolicy { method: "POST", path: "/api/agents/{id}/pause", permission: Some(Permission::AgentPause) },
    RoutePolicy { method: "POST", path: "/api/agents/{id}/resume", permission: Some(Permission::AgentResume) },
    RoutePolicy { method: "POST", path: "/api/agents/{id}/stop", permission: Some(Permission::AgentStop) },
    RoutePolicy { method: "POST", path: "/api/agents/{id}/restart", permission: Some(Permission::AgentRestart) },
    RoutePolicy { method: "POST", path: "/api/agents/{id}/message", permission: Some(Permission::AgentMessage) },
    RoutePolicy { method: "POST", path: "/api/clusters/{id}/pause", permission: Some(Permission::ClusterPause) },
    RoutePolicy { method: "POST", path: "/api/decisions/{id}", permission: Some(Permission::DeskAnswer) },
    RoutePolicy { method: "GET", path: "/api/tasks", permission: Some(Permission::TaskRead) },
    RoutePolicy { method: "POST", path: "/api/tasks", permission: Some(Permission::TaskAdd) },
    RoutePolicy { method: "GET", path: "/api/tasks/{id}", permission: Some(Permission::TaskRead) },
    RoutePolicy { method: "POST", path: "/api/tasks/{id}/priority", permission: Some(Permission::TaskPriority) },
    RoutePolicy { method: "POST", path: "/api/tasks/{id}/reassign", permission: Some(Permission::TaskReassign) },
    RoutePolicy { method: "POST", path: "/api/tasks/{id}/retire", permission: Some(Permission::TaskRetire) },
    RoutePolicy { method: "POST", path: "/api/tasks/{id}/split", permission: Some(Permission::TaskSplit) },
    RoutePolicy { method: "POST", path: "/api/tasks/{id}/lease/narrow", permission: Some(Permission::TaskLease) },
    RoutePolicy { method: "POST", path: "/api/tasks/{id}/lease/release", permission: Some(Permission::TaskLease) },
    RoutePolicy { method: "GET", path: "/api/brief", permission: Some(Permission::ProjectRead) },
    RoutePolicy { method: "POST", path: "/api/brief", permission: Some(Permission::ProjectConfigure) },
    RoutePolicy { method: "POST", path: "/api/brief/agree", permission: Some(Permission::ProjectConfigure) },
    RoutePolicy { method: "GET", path: "/api/outcomes", permission: Some(Permission::RunRead) },
    RoutePolicy { method: "POST", path: "/api/outcomes/{id}", permission: Some(Permission::ProjectConfigure) },
    RoutePolicy { method: "POST", path: "/api/outcomes/{id}/state", permission: Some(Permission::ProjectConfigure) },
    RoutePolicy { method: "POST", path: "/api/outcomes/{id}/answer", permission: Some(Permission::DeskAnswer) },
    RoutePolicy { method: "POST", path: "/api/recipe", permission: Some(Permission::ProjectConfigure) },
    RoutePolicy { method: "POST", path: "/api/run/prove", permission: Some(Permission::ProjectConfigure) },
    RoutePolicy { method: "GET", path: "/api/notes", permission: Some(Permission::NoteRead) },
    RoutePolicy { method: "GET", path: "/api/status", permission: Some(Permission::RunRead) },
    RoutePolicy { method: "GET", path: "/api/auth/me", permission: None },
    RoutePolicy { method: "POST", path: "/api/auth/password", permission: None },
    RoutePolicy { method: "GET", path: "/api/users", permission: Some(Permission::SystemUsersRead) },
    RoutePolicy { method: "POST", path: "/api/users", permission: Some(Permission::SystemUsersManage) },
    RoutePolicy { method: "PATCH", path: "/api/users/{id}", permission: Some(Permission::SystemUsersManage) },
    RoutePolicy { method: "POST", path: "/api/users/{id}/disable", permission: Some(Permission::SystemUsersManage) },
    RoutePolicy { method: "POST", path: "/api/users/{id}/enable", permission: Some(Permission::SystemUsersManage) },
    RoutePolicy {
        method: "POST",
        path: "/api/users/{id}/reset-password",
        permission: Some(Permission::SystemUsersManage),
    },
    RoutePolicy { method: "GET", path: "/api/users/{id}/sessions", permission: Some(Permission::SystemUsersRead) },
    RoutePolicy {
        method: "DELETE",
        path: "/api/users/{id}/sessions",
        permission: Some(Permission::SystemSessionsManage),
    },
    RoutePolicy {
        method: "GET",
        path: "/api/users/invitations",
        permission: Some(Permission::SystemInvitationsManage),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/users/invitations",
        permission: Some(Permission::SystemInvitationsManage),
    },
    RoutePolicy { method: "GET", path: "/api/audit", permission: Some(Permission::SystemAuditRead) },
    RoutePolicy {
        method: "GET",
        path: "/api/projects/{project}/members",
        permission: Some(Permission::ProjectMembersRead),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/members",
        permission: Some(Permission::ProjectMembersManage),
    },
    RoutePolicy {
        method: "PATCH",
        path: "/api/projects/{project}/members/{user}",
        permission: Some(Permission::ProjectMembersManage),
    },
    RoutePolicy {
        method: "DELETE",
        path: "/api/projects/{project}/members/{user}",
        permission: Some(Permission::ProjectMembersManage),
    },
    RoutePolicy {
        method: "GET",
        path: "/api/projects/{project}/invitations",
        permission: Some(Permission::ProjectMembersRead),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/invitations",
        permission: Some(Permission::ProjectMembersInvite),
    },
    RoutePolicy {
        method: "GET",
        path: "/api/projects/{project}/audit",
        permission: Some(Permission::ProjectAuditRead),
    },
    RoutePolicy { method: "DELETE", path: "/api/invitations/{id}", permission: Some(Permission::ProjectMembersInvite) },
    RoutePolicy { method: "POST", path: "/api/invitations/accept", permission: None },
    // Project registry, configuration and lifecycle.
    RoutePolicy { method: "GET", path: "/api/projects", permission: None },
    RoutePolicy { method: "POST", path: "/api/projects", permission: Some(Permission::SystemProjectsCreate) },
    RoutePolicy { method: "GET", path: "/api/projects/{project}", permission: Some(Permission::ProjectRead) },
    RoutePolicy { method: "PATCH", path: "/api/projects/{project}", permission: Some(Permission::ProjectConfigure) },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/start",
        permission: Some(Permission::ProjectLifecycleStart),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/pause",
        permission: Some(Permission::ProjectLifecyclePause),
    },
    RoutePolicy { method: "POST", path: "/api/projects/{project}/run/new", permission: Some(Permission::RunNew) },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/archive",
        permission: Some(Permission::ProjectLifecycleArchive),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/unarchive",
        permission: Some(Permission::ProjectLifecycleUnarchive),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/delete",
        permission: Some(Permission::ProjectLifecycleDelete),
    },
    RoutePolicy { method: "POST", path: "/api/projects/{project}/import", permission: Some(Permission::ProjectImport) },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/repo/import",
        permission: Some(Permission::ProjectImport),
    },
    RoutePolicy { method: "GET", path: "/api/projects/{project}/overview", permission: Some(Permission::ProjectRead) },
    RoutePolicy { method: "POST", path: "/api/projects/{project}/run/pause", permission: Some(Permission::RunPause) },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/gate/parallel",
        permission: Some(Permission::RunPause),
    },
    // Project-scoped aliases of the run endpoints.
    RoutePolicy { method: "GET", path: "/api/projects/{project}/agents", permission: Some(Permission::AgentRead) },
    RoutePolicy { method: "POST", path: "/api/projects/{project}/agents", permission: Some(Permission::AgentCreate) },
    RoutePolicy { method: "GET", path: "/api/projects/{project}/agents/{id}", permission: Some(Permission::AgentRead) },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/agents/{id}/pause",
        permission: Some(Permission::AgentPause),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/agents/{id}/resume",
        permission: Some(Permission::AgentResume),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/agents/{id}/stop",
        permission: Some(Permission::AgentStop),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/agents/{id}/restart",
        permission: Some(Permission::AgentRestart),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/agents/{id}/message",
        permission: Some(Permission::AgentMessage),
    },
    RoutePolicy {
        method: "GET",
        path: "/api/projects/{project}/agents/{id}/messages",
        permission: Some(Permission::AgentRead),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/clusters/{id}/pause",
        permission: Some(Permission::ClusterPause),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/decisions/{id}",
        permission: Some(Permission::DeskAnswer),
    },
    RoutePolicy { method: "GET", path: "/api/projects/{project}/tasks", permission: Some(Permission::TaskRead) },
    RoutePolicy { method: "POST", path: "/api/projects/{project}/tasks", permission: Some(Permission::TaskAdd) },
    RoutePolicy { method: "GET", path: "/api/projects/{project}/tasks/{id}", permission: Some(Permission::TaskRead) },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/tasks/{id}/priority",
        permission: Some(Permission::TaskPriority),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/tasks/{id}/reassign",
        permission: Some(Permission::TaskReassign),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/tasks/{id}/retire",
        permission: Some(Permission::TaskRetire),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/tasks/{id}/split",
        permission: Some(Permission::TaskSplit),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/tasks/{id}/lease/narrow",
        permission: Some(Permission::TaskLease),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/tasks/{id}/lease/release",
        permission: Some(Permission::TaskLease),
    },
    RoutePolicy { method: "GET", path: "/api/projects/{project}/brief", permission: Some(Permission::ProjectRead) },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/brief",
        permission: Some(Permission::ProjectConfigure),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/brief/agree",
        permission: Some(Permission::ProjectConfigure),
    },
    RoutePolicy { method: "GET", path: "/api/projects/{project}/reading", permission: Some(Permission::ProjectRead) },
    RoutePolicy {
        method: "GET",
        path: "/api/projects/{project}/reading/requests",
        permission: Some(Permission::ProjectRead),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/reading/release",
        permission: Some(Permission::ProjectConfigure),
    },
    RoutePolicy { method: "GET", path: "/api/projects/{project}/outcomes", permission: Some(Permission::RunRead) },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/outcomes/{id}",
        permission: Some(Permission::ProjectConfigure),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/outcomes/{id}/state",
        permission: Some(Permission::ProjectConfigure),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/outcomes/{id}/answer",
        permission: Some(Permission::DeskAnswer),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/recipe",
        permission: Some(Permission::ProjectConfigure),
    },
    RoutePolicy {
        method: "POST",
        path: "/api/projects/{project}/run/prove",
        permission: Some(Permission::ProjectConfigure),
    },
    RoutePolicy { method: "GET", path: "/api/projects/{project}/notes", permission: Some(Permission::NoteRead) },
    RoutePolicy { method: "GET", path: "/api/projects/{project}/status", permission: Some(Permission::RunRead) },
];

macro_rules! permission_markers {
    ($($name:ident),+ $(,)?) => {
        $(
            /// Typed marker for an extractor requiring this permission.
            pub struct $name;
            impl crate::auth::PermissionMarker for $name {
                const PERMISSION: Permission = Permission::$name;
            }
        )+
    };
}

permission_markers! {
    SystemUsersRead,
    SystemUsersManage,
    SystemRolesRead,
    SystemRolesManage,
    SystemSessionsManage,
    SystemInvitationsManage,
    SystemAuditRead,
    SystemProjectsCreate,
    SystemFleetRead,
    SystemFleetManage,
    SystemTokensRead,
    SystemTokensManage,
    SystemProvidersRead,
    SystemProvidersManage,
    SystemSettingsRead,
    SystemSettingsManage,
    SystemBudgetRead,
    SystemBudgetManage,
    SystemPlaybooksRead,
    SystemPlaybooksManage,
    SystemEventsRead,
    ProjectRead,
    ProjectConfigure,
    ProjectImport,
    ProjectLifecycleStart,
    ProjectLifecyclePause,
    ProjectLifecycleArchive,
    ProjectLifecycleUnarchive,
    ProjectLifecycleDelete,
    ProjectMembersRead,
    ProjectMembersManage,
    ProjectMembersInvite,
    ProjectAuditRead,
    ProjectUsageRead,
    ProjectSpendApprove,
    RunRead,
    RunPause,
    RunResume,
    RunPhase,
    RunNew,
    ClusterPause,
    AgentRead,
    AgentCreate,
    AgentMessage,
    AgentPause,
    AgentResume,
    AgentStop,
    AgentRestart,
    TaskRead,
    TaskAdd,
    TaskPriority,
    TaskReassign,
    TaskRetire,
    TaskSplit,
    TaskLease,
    GateRead,
    GateDecide,
    DeskRead,
    DeskAnswer,
    NoteRead,
    NoteAdd,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_project(perm: Permission) -> bool {
        matches!(
            perm,
            Permission::ProjectRead
                | Permission::ProjectMembersRead
                | Permission::ProjectAuditRead
                | Permission::ProjectUsageRead
                | Permission::RunRead
                | Permission::AgentRead
                | Permission::TaskRead
                | Permission::GateRead
                | Permission::DeskRead
                | Permission::NoteRead
        )
    }

    #[test]
    fn the_catalogue_round_trips_and_rejects_unknown_names() {
        for perm in Permission::ALL {
            assert_eq!(perm.as_str().parse::<Permission>().unwrap(), *perm);
            let json = serde_json::to_string(perm).unwrap();
            assert_eq!(serde_json::from_str::<Permission>(&json).unwrap(), *perm);
            assert!(!perm.as_str().is_empty());
        }
        assert!("system.nope".parse::<Permission>().is_err());
        assert!(serde_json::from_str::<Permission>("\"nope\"").is_err());
        assert!("superuser".parse::<GlobalRole>().is_err());
        assert!("maintainer".parse::<ProjectRole>().is_err());
    }

    #[test]
    fn every_permission_has_a_scope_and_no_duplicate_names() {
        for (i, perm) in Permission::ALL.iter().enumerate() {
            assert!(!Permission::ALL[..i].iter().any(|p| p.as_str() == perm.as_str()));
        }
        for perm in Permission::ALL {
            match perm.scope() {
                Scope::Global => assert!(perm.as_str().starts_with("system."), "{perm}"),
                Scope::Project => {
                    assert!(
                        ["project.", "run.", "cluster.", "agent.", "task.", "gate.", "desk.", "note."]
                            .iter()
                            .any(|p| perm.as_str().starts_with(p)),
                        "{perm}"
                    );
                }
            }
        }
    }

    #[test]
    fn admin_has_every_permission_and_member_has_no_global_or_project_grants() {
        for perm in Permission::ALL {
            assert!(global_role_grants(GlobalRole::Admin, *perm), "admin: {perm}");
            assert!(!global_role_grants(GlobalRole::Member, *perm), "member: {perm}");
            assert!(
                !global_role_grants(GlobalRole::Auditor, *perm) || {
                    match perm.scope() {
                        Scope::Global => perm.is_global_read(),
                        Scope::Project => read_project(*perm),
                    }
                }
            );
            for role in ProjectRole::ALL {
                if perm.scope() == Scope::Global {
                    assert!(!project_role_grants(role, *perm), "{role} must not grant global {perm}");
                }
            }
        }
    }

    #[test]
    fn auditor_grants_are_read_only() {
        for perm in Permission::ALL {
            let granted = global_role_grants(GlobalRole::Auditor, *perm);
            match perm.scope() {
                Scope::Global => {
                    assert_eq!(granted, perm.is_global_read(), "{perm}");
                    assert_eq!(
                        granted,
                        !perm.as_str().ends_with(".manage") && !matches!(perm, Permission::SystemProjectsCreate),
                        "{perm}"
                    );
                }
                Scope::Project => assert_eq!(granted, read_project(*perm), "{perm}"),
            }
            assert!(!granted || !perm.as_str().ends_with(".manage"));
        }
        for perm in Permission::ALL {
            if perm.scope() == Scope::Project {
                assert_eq!(project_role_grants(ProjectRole::Auditor, *perm), read_project(*perm), "{perm}");
                assert!(!project_role_grants(ProjectRole::Auditor, *perm) || perm.is_project_read());
            }
        }
    }

    #[test]
    fn project_roles_are_nested_and_match_the_documented_matrix() {
        for perm in Permission::ALL {
            if perm.scope() != Scope::Project {
                continue;
            }
            let v = project_role_grants(ProjectRole::Viewer, *perm);
            let d = project_role_grants(ProjectRole::Developer, *perm);
            let o = project_role_grants(ProjectRole::Operator, *perm);
            let owner = project_role_grants(ProjectRole::Owner, *perm);
            assert!(!v || d, "viewer is included in developer: {perm}");
            assert!(!d || o, "developer is included in operator: {perm}");
            assert!(!o || owner, "operator is included in owner: {perm}");
        }
        let p = |x: Permission| project_role_grants(ProjectRole::Viewer, x);
        assert!(
            p(Permission::ProjectRead)
                && p(Permission::AgentRead)
                && p(Permission::TaskRead)
                && p(Permission::DeskRead)
                && p(Permission::NoteRead)
        );
        assert!(!p(Permission::AgentPause) && !p(Permission::TaskAdd) && !p(Permission::DeskAnswer));
        assert!(project_role_grants(ProjectRole::Developer, Permission::TaskAdd));
        assert!(project_role_grants(ProjectRole::Developer, Permission::AgentMessage));
        assert!(!project_role_grants(ProjectRole::Developer, Permission::AgentPause));
        assert!(project_role_grants(ProjectRole::Operator, Permission::AgentPause));
        assert!(project_role_grants(ProjectRole::Operator, Permission::DeskAnswer));
        assert!(!project_role_grants(ProjectRole::Operator, Permission::ProjectSpendApprove));
        assert!(project_role_grants(ProjectRole::Owner, Permission::ProjectSpendApprove));
        assert!(project_role_grants(ProjectRole::Owner, Permission::ProjectConfigure));
        assert!(
            !project_role_grants(ProjectRole::Owner, Permission::ProjectImport),
            "import stays admin-only in the MVP"
        );
        assert!(project_role_grants(ProjectRole::Owner, Permission::ProjectLifecycleArchive));
        // Lease edits follow the task-write roles: developer and above, never read-only roles.
        assert!(project_role_grants(ProjectRole::Developer, Permission::TaskLease));
        assert!(project_role_grants(ProjectRole::Operator, Permission::TaskLease));
        assert!(project_role_grants(ProjectRole::Owner, Permission::TaskLease));
        assert!(!project_role_grants(ProjectRole::Viewer, Permission::TaskLease));
        assert!(!project_role_grants(ProjectRole::Auditor, Permission::TaskLease));
        assert_eq!(Permission::TaskLease.as_str(), "task.lease");
        // Retiring follows reassigning: developer and above, never read-only roles.
        assert!(project_role_grants(ProjectRole::Developer, Permission::TaskRetire));
        assert!(project_role_grants(ProjectRole::Operator, Permission::TaskRetire));
        assert!(project_role_grants(ProjectRole::Owner, Permission::TaskRetire));
        assert!(!project_role_grants(ProjectRole::Viewer, Permission::TaskRetire));
        assert!(!project_role_grants(ProjectRole::Auditor, Permission::TaskRetire));
        assert_eq!(Permission::TaskRetire.as_str(), "task.retire");
        assert_eq!(Permission::TaskRetire.scope(), Scope::Project);
        assert!(ROUTE_POLICY.iter().any(|r| r.method == "POST"
            && r.path == "/api/tasks/{id}/retire"
            && r.permission == Some(Permission::TaskRetire)));
        assert!(ROUTE_POLICY.iter().any(|r| r.method == "POST"
            && r.path == "/api/projects/{project}/tasks/{id}/retire"
            && r.permission == Some(Permission::TaskRetire)));
    }

    #[test]
    fn the_route_policy_table_is_consistent() {
        for (i, row) in ROUTE_POLICY.iter().enumerate() {
            assert!(
                !ROUTE_POLICY[..i].iter().any(|r| r.method == row.method && r.path == row.path),
                "duplicate policy {} {}",
                row.method,
                row.path
            );
            assert!(["GET", "POST", "PUT", "PATCH", "DELETE"].contains(&row.method), "{} {}", row.method, row.path);
            if let Some(permission) = row.permission {
                assert!(Permission::ALL.contains(&permission), "{}", row.path);
                assert!(global_role_grants(GlobalRole::Admin, permission), "admin reaches {}", row.path);
            }
        }
    }
}
