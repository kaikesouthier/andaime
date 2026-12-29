//! New tasks: a batch is checked, numbered and written as one.

mod batch;

use super::NewTask;
use super::admit::AdmissionPolicy;
use super::halt::answer;
use crate::lease::LeasePolicy;
use crate::{Store, StoreError};
use batch::Batch;

/// What a batch does besides adding its tasks, in the same transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchOptions {
    /// The task the batch replaces (a split): it becomes [`TaskState::Replaced`], and the tasks
    /// that waited on it wait on every task of the batch instead.
    pub replaces: Option<String>,
    /// A `meta` key set to the new ids (a JSON array) with the tasks, so a call repeated after
    /// a restart finds it and adds nothing twice.
    pub marker: Option<String>,
}

/// A task batch that cannot be added.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TaskProblem {
    #[error("task {0:?} depends on {1:?}, which is neither a task of this run nor in this batch")]
    UnknownDep(String, String),
    #[error("task {0:?} depends on {1:?}, which was replaced by other tasks; depend on those")]
    ReplacedDep(String, String),
    #[error("the dependencies form a cycle through {0:?}")]
    Cycle(String),
    #[error("{0} cannot be replaced: {1}")]
    NotReplaceable(String, String),
    #[error("task {0:?} depends on {1:?}, which is the task this batch replaces or waits on it")]
    WaitsOnReplaced(String, String),
    #[error("the run is done; it takes no new tasks")]
    RunDone,
    #[error("{0}")]
    Helper(String),
    #[error("task {0:?} has open helper tasks ({1}); close them before finishing or replacing it")]
    ChildrenOpen(String, String),
    /// The batch was refused by the flow/WIP or lease admission rules.
    #[error("{0}")]
    Admission(String),
}

impl Store {
    /// Adds a batch of tasks, numbered `T-001` on, with their dependencies, which are tasks of
    /// the run or of the batch. Tasks with nothing to wait for start ready. Returns the new
    /// ids, in order.
    ///
    /// # Errors
    /// A dependency is unknown or forms a cycle, or the run is done (nothing is added), or the
    /// write failed.
    pub async fn add_tasks(
        &self,
        run_id: i64,
        tasks: Vec<NewTask>,
    ) -> Result<Result<Vec<String>, TaskProblem>, StoreError> {
        self.add_tasks_with(run_id, tasks, BatchOptions::default()).await
    }

    /// Adds a batch of tasks as [`Store::add_tasks`] does and, in the same transaction, does
    /// what `options` asks: retires the task the batch replaces, sets the batch's marker.
    ///
    /// # Errors
    /// As [`Store::add_tasks`]; also when the task cannot be replaced or the batch waits on it
    /// (nothing is added).
    pub async fn add_tasks_with(
        &self,
        run_id: i64,
        tasks: Vec<NewTask>,
        options: BatchOptions,
    ) -> Result<Result<Vec<String>, TaskProblem>, StoreError> {
        let replaces = merge_replacements(&options, &[]);
        self.add_tasks_inner(run_id, tasks, options, replaces, None).await
    }

    /// Adds a batch like [`Store::add_tasks_with`], and inside the same write transaction checks
    /// the delta/lane-aware admission rules in [`AdmissionPolicy`]. Refusals add nothing.
    #[allow(clippy::too_many_arguments)]
    pub async fn add_tasks_checked(
        &self,
        run_id: i64,
        tasks: Vec<NewTask>,
        options: BatchOptions,
        lease_policy: LeasePolicy,
        gate_wip_limit: u32,
        ready_headroom: u32,
        cluster_wip_per_agent: u32,
        cluster_agents: &[(String, u32)],
        reject_born_blocked: bool,
    ) -> Result<Result<Vec<String>, TaskProblem>, StoreError> {
        let admission = AdmissionPolicy {
            gate_wip_limit,
            ready_headroom,
            repair_headroom: 0,
            cluster_wip_per_agent,
            cluster_agents: cluster_agents.to_vec(),
            lease_policy,
            reject_born_blocked,
        };
        let replaces = merge_replacements(&options, &[]);
        self.add_tasks_inner(run_id, tasks, options, replaces, Some(admission)).await
    }

    /// Adds a batch that may replace several tasks (a split/reissue/repair) with one shared
    /// admission policy. `replaces` names every task retired in the same transaction; the tasks
    /// that waited on any of them wait on all new tasks instead, and replacement lineage
    /// (`TaskData::replaces`, `replaced_by`, `lineage_root`, `reissue_depth`) is recorded.
    ///
    /// # Errors
    /// As [`Store::add_tasks_with`]; an admission refusal is `Ok(Err(TaskProblem::Admission(_)))`.
    pub async fn add_tasks_with_admission(
        &self,
        run_id: i64,
        tasks: Vec<NewTask>,
        options: BatchOptions,
        replaces: Vec<String>,
        admission: AdmissionPolicy,
    ) -> Result<Result<Vec<String>, TaskProblem>, StoreError> {
        let replaces = merge_replacements(&options, &replaces);
        self.add_tasks_inner(run_id, tasks, options, replaces, Some(admission)).await
    }

    async fn add_tasks_inner(
        &self,
        run_id: i64,
        tasks: Vec<NewTask>,
        options: BatchOptions,
        replaces: Vec<String>,
        admission: Option<AdmissionPolicy>,
    ) -> Result<Result<Vec<String>, TaskProblem>, StoreError> {
        let batch = Batch { run_id, tasks, options, replaces, admission };
        self.db.write(move |c| answer(batch.add(c))).await
    }
}

/// Merges `options.replaces` with extra replacement targets, trimming and de-duplicating while
/// preserving order.
fn merge_replacements(options: &BatchOptions, replaces: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(old) = &options.replaces {
        let old = old.trim();
        if !old.is_empty() {
            out.push(old.to_owned());
        }
    }
    for old in replaces {
        let old = old.trim();
        if !old.is_empty() && !out.iter().any(|existing| existing == old) {
            out.push(old.to_owned());
        }
    }
    out
}

#[cfg(test)]
#[path = "add_tests.rs"]
mod tests;
