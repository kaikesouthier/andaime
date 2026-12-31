//! The words the rows keep for a state, a role or an origin, each as a type of its own.

use crate::UnknownValue;

text_enum! {
    /// Where a worker stands, as the controller last saw it.
    pub enum WorkerState {
        Online = "online",
        Offline = "offline",
        /// Finishing what it runs, taking nothing new.
        Draining = "draining",
        /// Drained: nothing runs and it takes nothing new.
        Drained = "drained",
    }
}

text_enum! {
    /// An exec's progress. `Queued` and `Sent` are open: the controller re-sends them after
    /// the worker reconnects.
    pub enum ExecState {
        Queued = "queued",
        Sent = "sent",
        Done = "done",
        /// Finished with an error output.
        Failed = "failed",
    }
}

text_enum! {
    /// What an agent is doing, as the panel shows it.
    pub enum AgentState {
        /// Has no work.
        Idle = "idle",
        /// Waiting for an API stream.
        Queued = "queued",
        /// A model is answering it.
        Thinking = "thinking",
        /// Its tool call is running.
        Tool = "tool",
        /// Paused by the owner, the watchdogs, the overseer, or the recovery ladder.
        Paused = "paused",
        /// Stopped by the owner: it takes no work until resumed.
        Stopped = "stopped",
    }
}

text_enum! {
    /// Who may retire an agent row. `Configured` is the configured floor (and every row from
    /// before the column existed), `Extra` is created or re-activated by the dynamic pool and
    /// may be retired when idle, `Owner` is created from the panel and never retired by the pool.
    pub enum AgentOrigin {
        Configured = "configured",
        Extra = "extra",
        Owner = "owner",
    }
}

text_enum! {
    /// Where a task stands in the graph.
    pub enum TaskState {
        /// A task it depends on is not merged yet.
        Waiting = "waiting",
        Ready = "ready",
        Running = "running",
        /// Finished by its owner and in the merge gate.
        Gate = "gate",
        /// The gate refused it; it goes back to its owner.
        SentBack = "sent_back",
        /// Held by the owner or the overseer.
        Paused = "paused",
        Merged = "merged",
        /// Split: the tasks a re-plan added in its place do its work, and its dependents wait
        /// on them. Nothing waits on it and nobody takes it.
        Replaced = "replaced",
    }
}

impl TaskState {
    /// Whether the task is still open work: anything but merged (a research task's notes end it
    /// merged too) or replaced by the tasks a split added. Held, paused, sent-back and gate
    /// tasks are open. A run is done only when no task is open.
    #[must_use]
    pub fn is_open(self) -> bool {
        !matches!(self, Self::Merged | Self::Replaced)
    }
}

text_enum! {
    /// A merge gate entry's progress.
    pub enum GateState {
        Queued = "queued",
        Checking = "checking",
        Merged = "merged",
        SentBack = "sent_back",
    }
}

text_enum! {
    /// How much an event matters, from the panel's point of view.
    pub enum Level {
        Info = "info",
        Note = "note",
        Warn = "warn",
        Bad = "bad",
    }
}

text_enum! {
    /// A registered project's lifecycle state.
    pub enum ProjectState {
        Active = "active",
        Paused = "paused",
        Archived = "archived",
    }
}

text_enum! {
    /// A user's controller-wide role.
    pub enum GlobalRole {
        Admin = "admin",
        Auditor = "auditor",
        Member = "member",
    }
}

text_enum! {
    /// A user account's status.
    pub enum UserStatus {
        Active = "active",
        Invited = "invited",
        Disabled = "disabled",
    }
}

text_enum! {
    /// A user's role inside one project.
    pub enum ProjectRole {
        Owner = "owner",
        Operator = "operator",
        Developer = "developer",
        Viewer = "viewer",
        Auditor = "auditor",
    }
}

text_enum! {
    /// What kind of principal performed an audited action.
    pub enum AuditActorKind {
        User = "user",
        System = "system",
        Anonymous = "anonymous",
    }
}

text_enum! {
    /// How an audited action ended.
    pub enum AuditOutcome {
        Ok = "ok",
        Denied = "denied",
        Failed = "failed",
    }
}

impl GlobalRole {
    pub const ALL: [Self; 3] = [Self::Admin, Self::Auditor, Self::Member];
}

impl ProjectRole {
    pub const ALL: [Self; 5] = [Self::Owner, Self::Operator, Self::Developer, Self::Viewer, Self::Auditor];

    /// Whether this role grants at least everything `other` grants in a project, so moving a
    /// member to it never lowers what they may do. Owner covers every role; Viewer, Developer and
    /// Operator form a chain; Auditor covers only itself and Viewer, since it grants the project's
    /// audit log (which neither Developer nor Operator does) and Developer also lacks the usage
    /// read that Operator has.
    #[must_use]
    pub fn covers(self, other: Self) -> bool {
        match self {
            Self::Owner => true,
            Self::Operator => !matches!(other, Self::Owner | Self::Auditor),
            Self::Developer => matches!(other, Self::Developer | Self::Viewer),
            Self::Auditor => matches!(other, Self::Auditor | Self::Viewer),
            Self::Viewer => matches!(other, Self::Viewer),
        }
    }
}

#[allow(clippy::derivable_impls)]
impl Default for AuditActorKind {
    fn default() -> Self {
        Self::System
    }
}

#[allow(clippy::derivable_impls)]
impl Default for AuditOutcome {
    fn default() -> Self {
        Self::Ok
    }
}
