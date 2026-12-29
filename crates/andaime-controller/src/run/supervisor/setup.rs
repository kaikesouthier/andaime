//! A session of an agent is got ready: its checkout, its first message, and what the agent may use.

mod begin;
mod checkout;
mod probe;
mod spec;
#[cfg(test)]
pub(in crate::run::supervisor) mod testkit;

use super::packet::workspace_of;
use super::{MOVED_ON, Mode, Supervisor, SupervisorError};
use crate::run::host::{AgentHost, Place};
use crate::run::journal::StoreJournal;
use crate::run::{Caller, ModelRole, RunEvent};
use andaime_agent::{Ctl, PathRules, Session};
use andaime_store::lease::Lease;
use andaime_store::{AgentState, TaskRow, TaskState};
use std::collections::HashSet;
use std::sync::Arc;

/// Refuses a session on a task that is not running under its agent.
fn still_running_under(agent: &str, task: &TaskRow) -> Result<(), SupervisorError> {
    if task.state == TaskState::Running && task.owner.as_deref() == Some(agent) {
        return Ok(());
    }
    Err(SupervisorError::NotReady {
        agent: agent.to_owned(),
        task: task.id.clone(),
        why: format!("it is {} and owned by {}", task.state, task.owner.as_deref().unwrap_or("nobody")),
    })
}

impl Supervisor {
    /// Everything a session needs, from the store and the worker.
    pub(super) async fn prepare(
        &self,
        agent: &str,
        task: &str,
        mode: Mode,
        ctl: &Ctl,
    ) -> Result<(Session, u32, HashSet<String>), SupervisorError> {
        let ctx = &self.inner.ctx;
        let row = ctx.store.agent(agent).await?.ok_or_else(|| SupervisorError::NoSuchAgent(agent.to_owned()))?;
        let task_row = ctx.store.task(task).await?.ok_or_else(|| SupervisorError::NoSuchTask(task.to_owned()))?;
        // A session only ever starts on a task still Running and owned by its agent. A split,
        // retirement, reassign or split-time pause between launch and prepare must never
        // resurrect a session on work that moved on.
        still_running_under(agent, &task_row)?;
        let worker = row.worker_id.clone().ok_or_else(|| SupervisorError::NoWorker(agent.to_owned()))?;
        let cluster = ctx
            .settings
            .clusters
            .iter()
            .find(|c| c.id == row.cluster)
            .ok_or_else(|| SupervisorError::NoCluster { agent: agent.to_owned(), cluster: row.cluster.clone() })?;
        let routes = ctx.models.routes(ModelRole::Worker)?;
        let sandbox = self.sandbox_on(agent, &row.cluster, &worker)?;
        let place = Place::new(worker, agent, task).in_sandbox(sandbox);

        let (number, saved, workspace, announced) = match mode {
            Mode::Resume(n) => {
                let mut workspace = None;
                if !self.still_runs_a_call(agent, &place.worker).await? {
                    workspace = self.ensure_checkout(&row, &task_row, &place, n, ctl).await?;
                    // A fresh id each time: the session may come back here with the branch moved again.
                    let id = format!("{agent}.{n}.sync.r{}", andaime_store::now_ms());
                    self.catch_up_branch(&row, &task_row, &place, id, ctl).await?;
                }
                let saved = self.load(agent, n).await?;
                let announced = self.history_announced(&task_row, &saved).await?;
                (n, saved, workspace.or_else(|| workspace_of(&row, task)), announced)
            }
            Mode::SentBack(from) => {
                let (number, saved, workspace) = self.go_back(&row, &task_row, &place, from, ctl).await?;
                let announced = self.history_announced(&task_row, &saved).await?;
                (number, saved, workspace, announced)
            }
            Mode::Fresh => self.begin(&row, &task_row, &place, ctl).await?,
        };

        let rules = PathRules::new(workspace, &Lease::of_task(&task_row, ctx.settings.lease_policy).enforced_globs())?;
        let caller =
            Caller { agent: agent.to_owned(), session: number, role: cluster.role, task: Some(task.to_owned()) };
        let host =
            AgentHost::new(ctx.clone(), Arc::clone(&self.inner.link), place, rules.clone(), caller, &self.inner.tools);
        let spec = self.spec(&row, cluster, &task_row, number, rules).await?;
        let journal = StoreJournal::new(ctx.clone(), agent, number);
        // The setup took a while: the task may have been taken off the agent meanwhile (the
        // agent's row says so first). Its session must not run then, nor go on later.
        let now = ctx.store.task(task).await?.ok_or_else(|| SupervisorError::NoSuchTask(task.to_owned()))?;
        let holds = ctx.store.agent(agent).await?.is_some_and(|a| a.task_id.as_deref() == Some(task));
        let taken = || SupervisorError::NotReady {
            agent: agent.to_owned(),
            task: task.to_owned(),
            why: "it was taken off the agent".into(),
        };
        if let Err(moved) = still_running_under(agent, &now).and_then(|()| holds.then_some(()).ok_or_else(taken)) {
            ctx.store.end_agent_session(agent, number, MOVED_ON).await?;
            return Err(moved);
        }
        ctx.store.set_agent_activity(agent, AgentState::Queued, "").await?;
        ctx.emit(RunEvent::Agent { id: agent.to_owned() });
        Ok((Session::new(spec, routes, Arc::new(host), Arc::new(journal), saved), number, announced))
    }
}

#[cfg(test)]
mod tests;
