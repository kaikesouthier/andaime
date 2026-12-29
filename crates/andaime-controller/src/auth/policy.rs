//! The permission catalogue, the role grant matrix, and the HTTP route policy table.
//!
//! Deny by default: a permission not granted to a role is false. The matrix is one table: the
//! HTTP extractors, the WebSocket RPC/subscription checks, and the unit tests all go through
//! [`global_role_grants`] and [`project_role_grants`].

mod routes;

pub use routes::{ROUTE_POLICY, RoutePolicy};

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
#[path = "policy_tests.rs"]
mod tests;
