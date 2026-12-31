//! The planner pool: reads the repository and turns the project goal into the task graph, at
//! the start of a run and again when the overseer or feeder asks for a re-plan or the overseer
//! splits a task.
//!
//! Planners are [`Session`]s like any agent's, with [`Role::Planner`], the read-only worker tools
//! and two controller tools: [`AddTasks`] and `finish`. The base planner is [`PLANNER`]
//! (`master-plan`); when more than one plan request is in flight the pool brings up
//! `master-plan-2`, `master-plan-3` (at most [`MAX_PLANNERS`] at once), each with its own agent
//! row and session. Every session is stored like every other, so a plan cut short by a restart
//! is resumed, not started over.
//!
//! What the control agents share (the controller host, the control session loop with its
//! owner holds, and the packet helpers) lives in [`super::control`]; their sessions are kept
//! by the supervisor's [`StoreJournal`], like every agent's. The pool is kept at work in [`master`]. What waits for a
//! planner and what runs is in [`queue`], the tool that closes an obsolete task in [`retire`]. Test doubles shared
//! by the control agents' tests live in `super::testkit`.

mod add;
mod amend;
mod args;
pub(crate) mod as_written;
mod commands;
mod master;
mod packet;
mod queue;
mod request;
mod retire;
mod session;
mod titles;

pub use super::control::{CONTROL_CLUSTER, control_priority};
pub(crate) use super::control::{
    ControllerHost, MAX_TITLE_CHARS, ended_label, held, quote, run_control_session, task_line, written_aside,
};
pub use super::names::PLANNER;
#[cfg(test)]
pub(crate) use super::testkit;
pub use add::AddTasks;
pub use amend::AmendTask;
pub(crate) use args::TaskArg;
pub use master::run_plan_master;
#[cfg(test)]
pub(crate) use packet::packet;
pub use queue::PlanAsk;
pub(crate) use queue::{Queued, queued_plans};
pub use request::{PlanKind, PlanRequest};
pub(crate) use retire::RetireTask;
pub use session::plan;
pub(crate) use titles::normalize_title;

use super::Unavailable;
use andaime_agent::{HostResult, JournalError, ToolHost};
use andaime_core::ToolSpec;
use andaime_store::StoreError;
use std::sync::Arc;

/// Most planners that may run at once in the pool.
pub const MAX_PLANNERS: usize = 3;

/// A task's priorities, most urgent first: on the critical path, normal, improvement work.
pub const TASK_PRIORITIES: &[&str] = &["path", "normal", "improve"];

/// Re-plan requests that may wait at once in the channel.
pub const REPLAN_QUEUE: usize = 8;

/// Why a plan could not run.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Unavailable(#[from] Unavailable),
    #[error("the plan session could not be resumed: {0}")]
    Resume(String),
    #[error("the plan session broke off: {0}")]
    BrokeOff(String),
    #[error("the planner packet cannot fit: {0}")]
    Packet(String),
    #[error(transparent)]
    Journal(#[from] JournalError),
}

/// The read-only worker tools (read, grep, glob, list) a master reads the repository with.
#[derive(Clone)]
pub struct ReadTools {
    pub specs: Vec<ToolSpec>,
    /// Runs those tools for the master, on a worker that has the repository checked out.
    pub host: Arc<dyn ToolHost>,
    /// The checkout's absolute path on the worker.
    pub workspace: Option<String>,
}

pub(crate) fn store_failed(e: &StoreError) -> HostResult {
    tracing::error!(error = %e, "a controller tool's store call failed");
    HostResult::error("Error: the controller could not store this; try the call again.")
}

#[cfg(test)]
mod tests;
