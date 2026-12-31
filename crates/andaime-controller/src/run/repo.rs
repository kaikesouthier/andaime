//! Shared worker repository and workspace operations: branch and exec-id names, repo
//! action inputs and timeouts, and the checkout, sync and `pwd` calls the supervisor, the
//! masters' read tools and the merge gate all send to a worker.

mod answers;
mod inputs;
mod names;

pub use answers::{first_line, gist, pwd_path, repo_answer, sync_conflicts, try_sync_conflicts};
pub use inputs::{
    checkout_commit_input, checkout_exec, checkout_input, checkout_status_input, clean_gate_input, commit_exec,
    commit_input, diff_input, doctor_input, merge_input, normalized_timeout, pwd_exec, pwd_input, readonly_sync_exec,
    recover_checkout_input, repair_workspace_input, repo_exec, shell_input, sync_exec, sync_input, sync_readonly_input,
    task_checkouts_input, tidy_checkouts_input, verify_checkout_input,
};
pub use names::{
    attempt_dir, audit_dir, batch_branch_prefix, batch_dir, batch_exec_id, batch_exec_prefix, batch_plan_fingerprint,
    batch_step_branch, check_step, env_suffix, fingerprint, gate_audit_prefix, gate_branch, gate_dir, gate_exec_id,
    gate_exec_prefix, master_read_dir, new_ulid, plan_fingerprint, preflight_dir, project_test_dir, project_test_step,
    read_exec_id, settle_dir, settle_dirs, settle_exec_prefix, short_commit, task_branch,
};

use super::host::{LinkError, WorkerLink};
use crate::hub::{Fault, typed_fault};
use andaime_core::ToolOutput;
use andaime_proto::Sandbox;
use andaime_store::NewExec;
use serde_json::Value;
use std::fmt;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How long a checkout, sync or other workspace setup may take on the worker, in seconds.
pub const CHECKOUT_TIMEOUT_SECS: u32 = 600;
/// How long a `pwd` probe may take, in seconds.
pub const PWD_TIMEOUT_SECS: u32 = 60;
/// A repo action (clone, fetch, merge, push, diff) gets this long.
pub const REPO_TIMEOUT: Duration = Duration::from_secs(1800);
/// The task's and the project's done-tests get this long, in seconds.
pub const DONE_TEST_TIMEOUT_SECS: u32 = 1800;
/// The worker's shell stops a command after at most this long.
pub const MAX_SHELL_SECS: u32 = 3600;

/// Why a workspace or repo call could not finish on the worker.
#[derive(Debug)]
pub enum RepoRunError {
    /// The call was cancelled: the controller or the session is stopping.
    Cancelled,
    /// The worker link failed before it answered.
    Link(LinkError),
    /// The worker answered with an error output, with the typed fault metadata when the worker
    /// sent it (older workers send none: see [`fault`](Self::fault)).
    Output { content: String, code: Option<String>, worker_fault: Option<bool> },
}

impl RepoRunError {
    /// The worker's error text, for an error answer.
    #[must_use]
    pub fn content(&self) -> Option<&str> {
        match self {
            Self::Output { content, .. } => Some(content),
            _ => None,
        }
    }

    /// The typed fault of an error answer: the worker's metadata, or the compatibility text
    /// classifier for what it left out.
    #[must_use]
    pub fn fault(&self) -> Option<Fault> {
        match self {
            Self::Output { content, code, worker_fault } => Some(typed_fault(content, code.as_deref(), *worker_fault)),
            _ => None,
        }
    }

    /// The typed code of [`fault`](Self::fault).
    #[must_use]
    pub fn fault_code(&self) -> Option<String> {
        self.fault().map(|f| f.code.to_owned())
    }

    /// Whether an error answer says the worker's disk is full.
    #[must_use]
    pub fn is_disk_full(&self) -> bool {
        self.fault().is_some_and(|f| f.code == crate::hub::FS_FULL)
    }

    /// Whether the fault points at the worker (corruption, unreadable git data, disk,
    /// permissions) rather than at the network, the task or the model.
    #[must_use]
    pub fn is_worker_fault(&self) -> bool {
        self.fault().is_some_and(|f| f.worker_fault)
    }
}

impl fmt::Display for RepoRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::Link(e) => write!(f, "{e}"),
            Self::Output { content, .. } => f.write_str(content),
        }
    }
}

impl std::error::Error for RepoRunError {}

/// Runs one workspace exec on `link`, mapping cancellation, link failures and error outputs.
///
/// # Errors
/// The call was cancelled, the link failed, or the worker answered with an error.
pub async fn run(
    link: &dyn WorkerLink,
    exec: NewExec,
    sandbox: Option<Sandbox>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, RepoRunError> {
    match link.run(exec, sandbox, cancel).await {
        Ok(out) if out.is_error => {
            let code = out.metadata.get("code").and_then(Value::as_str).map(str::to_owned);
            let worker_fault = out.metadata.get("worker_fault").and_then(Value::as_bool);
            Err(RepoRunError::Output { content: out.content, code, worker_fault })
        }
        Ok(out) => Ok(out),
        Err(LinkError::Cancelled) => Err(RepoRunError::Cancelled),
        Err(e) => Err(RepoRunError::Link(e)),
    }
}

#[cfg(test)]
#[path = "repo_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "repo_naming_tests.rs"]
mod gate_naming_tests;
