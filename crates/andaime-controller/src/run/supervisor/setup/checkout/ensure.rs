//! A session goes on in the checkout it left: found again, moved back or repaired, and made anew only once it is gone.

use super::checkout_head;
use crate::run::host::Place;
use crate::run::prove::ahead;
use crate::run::repo;
use crate::run::supervisor::back::REASONS_READ;
use crate::run::supervisor::setup::probe::Probe;
use crate::run::supervisor::{Supervisor, SupervisorError};
use andaime_agent::Ctl;
use andaime_store::{AgentRow, TaskRow};
use serde_json::Value;

/// What an agent is told whose checkout had to be made again in the middle of its work, such as on
/// another worker while its own is updated: its history says that it installed what is gone now.
const REMADE: &str = "Your checkout was made again from your pushed branch, probably on another worker. Your work in \
                      it came along, but nothing that git ignores and nothing outside it did: installed packages \
                      (`node_modules`, a virtual environment), build results, files in `/tmp`, servers you started. A \
                      program or module that is missing now is no fault of the project: install it again first.";

/// The checkout that is asked for.
struct Asked<'a> {
    agent: &'a AgentRow,
    task: &'a TaskRow,
    place: &'a Place,
    ctl: &'a Ctl,
    /// What the ids of its calls begin with: a new one each time, so a failed check never answers a later one.
    attempt: String,
}

impl Asked<'_> {
    fn id(&self, step: &str) -> String {
        format!("{}.{step}", self.attempt)
    }

    fn unusable(&self, reason: String) -> SupervisorError {
        SupervisorError::Checkout { branch: repo::task_branch(self.task), reason }
    }
}

impl Supervisor {
    /// Makes sure the agent's checkout of `task` is on its worker before a session carries on
    /// (resume, or work the gate sent back): probes the workspace, and only when the worker says
    /// the checkout is truly gone (and no held copy can be moved back) checks the task's branch
    /// out again. Returns the workspace path when the worker gave one. A transient probe failure
    /// or a held checkout never turns into a destructive checkout over it.
    pub(in crate::run::supervisor::setup) async fn ensure_checkout(
        &self,
        agent: &AgentRow,
        task: &TaskRow,
        place: &Place,
        session: u32,
        ctl: &Ctl,
    ) -> Result<Option<String>, SupervisorError> {
        let attempt =
            format!("{}.{}.c{}.s{}.r{}", agent.id, task.id, task.data.claims, session, andaime_store::now_ms());
        let asked = Asked { agent, task, place, ctl, attempt };
        let mut found = self.probe_asked(&asked, "probe").await?;
        // Ask the worker before re-checking out: a held or stranded checkout is recovered, never
        // covered over by a fresh checkout (which could refuse and wedge the agent).
        if found == Probe::Missing
            && let Some(status) = self.status_once_repaired(&asked).await?
        {
            found = self.recovered(&asked, &status).await?;
        }
        match found {
            Probe::Found(workspace) => Ok(Some(workspace)),
            Probe::Transient(why) => {
                tracing::warn!(
                    agent = %agent.id, task = %task.id, why = %repo::first_line(&why),
                    "the checkout probe got no usable answer; leaving the checkout as it is"
                );
                Ok(None)
            }
            Probe::Missing => self.check_out_again(&asked).await,
        }
    }

    async fn probe_asked(&self, asked: &Asked<'_>, step: &str) -> Result<Probe, SupervisorError> {
        self.probe_workspace(asked.agent, asked.place, &asked.id(step), asked.ctl).await
    }

    /// The state of the checkout as the worker has it, if it can say so. A corrupt
    /// git directory is a worker fault: report it, repair the workspace (corrupt checkouts
    /// are quarantined, never deleted) and re-probe before falling back to a fresh checkout.
    async fn status_once_repaired(&self, asked: &Asked<'_>) -> Result<Option<Value>, SupervisorError> {
        let Asked { agent, place, ctl, .. } = *asked;
        let problem_of = |status: &Value| status.get("problem").and_then(Value::as_str).map(str::to_owned);
        let Some(status) = self.checkout_status(agent, place, &asked.id("status"), ctl).await? else {
            return Ok(None);
        };
        let Some(problem) = problem_of(&status) else { return Ok(Some(status)) };
        let code = crate::hub::classify_text(&problem).0;
        self.inner.ctx.hub.record_worker_fault(&place.worker, code, true, &agent.id, &problem).await;
        tracing::warn!(
            agent = %agent.id, worker = %place.worker, %problem,
            "the checkout's git directory is corrupt; repairing the worker workspace"
        );
        self.repair_workspace(asked).await?;
        let status = self.checkout_status(agent, place, &asked.id("status2"), ctl).await?.unwrap_or(status);
        match problem_of(&status) {
            Some(still) => Err(asked.unusable(format!("the checkout is unusable on worker {}: {still}", place.worker))),
            None => Ok(Some(status)),
        }
    }

    async fn repair_workspace(&self, asked: &Asked<'_>) -> Result<(), SupervisorError> {
        let Asked { agent, place, ctl, .. } = *asked;
        let repair = repo::repo_exec(
            asked.id("repair"),
            &place.worker,
            repo::repair_workspace_input(),
            repo::CHECKOUT_TIMEOUT_SECS,
            &agent.id,
        );
        match repo::run(self.inner.link.as_ref(), repair, place.sandbox.clone(), &ctl.abort).await {
            Ok(_) => {}
            Err(repo::RepoRunError::Cancelled) => return Err(SupervisorError::Stopped),
            Err(e) => {
                tracing::warn!(agent = %agent.id, error = %e, "the worker workspace repair failed");
            }
        }
        Ok(())
    }

    /// Looks for a checkout that was not found once more, now that its worker says in `status` what it has of it, and
    /// has it moved back if it is held.
    async fn recovered(&self, asked: &Asked<'_>, status: &Value) -> Result<Probe, SupervisorError> {
        let Asked { agent, task, .. } = *asked;
        let exists = status.get("exists").and_then(Value::as_bool) == Some(true);
        let git_dir = status.get("git_dir").and_then(Value::as_bool);
        if exists && git_dir != Some(false) {
            let found = self.probe_asked(asked, "probe2").await?;
            if let Probe::Found(workspace) = &found {
                self.remember_workspace(agent, &task.id, workspace).await?;
            }
            if found != Probe::Missing {
                return Ok(found);
            }
        } else if exists {
            tracing::warn!(
                agent = %agent.id, task = %task.id,
                "the checkout has no git directory; restoring it while keeping its files"
            );
        }
        if status.get("held").and_then(Value::as_bool) == Some(true) {
            return self.moved_back(asked).await.map(Probe::Found);
        }
        Ok(Probe::Missing)
    }

    /// Has the worker move a held checkout back to its place.
    async fn moved_back(&self, asked: &Asked<'_>) -> Result<String, SupervisorError> {
        let Asked { agent, task, place, ctl, .. } = *asked;
        let recovered = self.recover_checkout(agent, place, &asked.id("recover"), ctl).await?;
        if let Probe::Found(workspace) = self.probe_asked(asked, "probe3").await? {
            self.remember_workspace(agent, &task.id, &workspace).await?;
            return Ok(workspace);
        }
        let restored =
            recovered.as_ref().and_then(|v| v.get("restored")).map_or_else(|| "no answer".to_owned(), Value::to_string);
        Err(asked.unusable(format!(
            "the checkout {} is held on worker {} and could not be moved back (restored {restored}): free \
             its place on the worker or reassign the task",
            place.dir, place.worker
        )))
    }

    /// Makes the checkout from the task's branch, puts beside it what its packet names, and tells the agent.
    async fn check_out_again(&self, asked: &Asked<'_>) -> Result<Option<String>, SupervisorError> {
        let Asked { agent, task, place, ctl, .. } = *asked;
        let ctx = &self.inner.ctx;
        tracing::warn!(agent = %agent.id, task = %task.id, "the checkout is missing on its worker; checking it out again");
        let checkout = repo::checkout_exec(
            asked.id("checkout"),
            (&ctx.settings.project, &place.worker, &place.dir),
            (&repo::task_branch(task), &ahead::starts_from(ctx, task).await?),
            &agent.id,
        );
        let out = match repo::run(self.inner.link.as_ref(), checkout, place.sandbox.clone(), &ctl.abort).await {
            Ok(out) => out,
            Err(repo::RepoRunError::Cancelled) => return Err(SupervisorError::Stopped),
            Err(e) => {
                let disk_full = e.is_disk_full();
                self.record_repo_fault(&place.worker, &agent.id, &e).await;
                let quarantined = self.inner.ctx.hub.worker_quarantined(&place.worker).await;
                if disk_full || quarantined {
                    let code = e.fault_code().unwrap_or_else(|| "worker_quarantined".into());
                    return Err(SupervisorError::WorkerUnavailable {
                        worker: place.worker.clone(),
                        code,
                        reason: repo::first_line(&e.to_string()),
                    });
                }
                return Err(asked.unusable(e.to_string()));
            }
        };
        if task.data.base_sha.is_empty()
            && let Some(head) = checkout_head(&out.content)
        {
            ctx.store.set_task_base_sha(&task.id, &head).await?;
        }
        let workspace = match self.probe_asked(asked, "path").await? {
            Probe::Found(workspace) => Some(workspace),
            _ => None,
        };
        if let Some(workspace) = &workspace {
            self.remember_workspace(agent, &task.id, workspace).await?;
        }
        // What its packet names as laid beside the work was not in the branch.
        let known = (ctx.store.gate_reasons(&task.id, REASONS_READ).await?, self.notes_of(task).await);
        self.lay_aside(agent, task, place, asked.id("aside"), (&known.0, &known.1), ctl).await?;
        // Who lost what it had there is told so as its session begins: `REMADE` says that it came along.
        if !self.has_lost_work(&agent.id, &task.id).await? && !self.message(&agent.id, REMADE) {
            tracing::warn!(agent = %agent.id, task = %task.id, "could not tell the agent that its checkout is new");
        }
        Ok(workspace)
    }

    /// Asks the worker for one checkout's state without creating it. `None` when the worker is
    /// older (the action is unknown) or gave no usable answer.
    async fn checkout_status(
        &self,
        agent: &AgentRow,
        place: &Place,
        id: &str,
        ctl: &Ctl,
    ) -> Result<Option<Value>, SupervisorError> {
        let exec = repo::repo_exec(
            id.to_owned(),
            &place.worker,
            repo::checkout_status_input(&place.dir),
            repo::PWD_TIMEOUT_SECS,
            &agent.id,
        );
        match repo::run(self.inner.link.as_ref(), exec, place.sandbox.clone(), &ctl.abort).await {
            Ok(out) => Ok(serde_json::from_str::<Value>(&out.content).ok()),
            Err(repo::RepoRunError::Cancelled) => Err(SupervisorError::Stopped),
            Err(repo::RepoRunError::Output { content, .. }) => {
                tracing::warn!(agent = %agent.id, output = %repo::first_line(&content), "checkout_status got no answer");
                Ok(None)
            }
            Err(repo::RepoRunError::Link(e)) => {
                tracing::warn!(agent = %agent.id, error = %e, "checkout_status got no answer");
                Ok(None)
            }
        }
    }
}
