//! A new session on a claimed task: its checkout is made and brought up to date, and its packet written.

use crate::git::MAIN;
use crate::run::host::Place;
use crate::run::journal::encode_packet;
use crate::run::prove::tool::tell_builder;
use crate::run::prove::{ahead, wave, write};
use crate::run::supervisor::back::{REASONS_READ, came_back, told};
use crate::run::supervisor::packet::{Before, packet};
use crate::run::supervisor::setup::checkout::{checkout_head, has_open_changes, kept_local_branch};
use crate::run::supervisor::setup::probe::{Probe, setup_retry_suffix};
use crate::run::supervisor::{Supervisor, SupervisorError, TASK_SESSION};
use crate::run::{repo, shape, shown, skills};
use andaime_agent::{Ctl, Saved};
use andaime_core::ToolOutput;
use andaime_store::lease::Lease;
use andaime_store::{AgentRow, TaskRow, TaskState};
use std::collections::HashSet;

/// A session that begins.
struct Start<'a> {
    agent: &'a AgentRow,
    task: &'a TaskRow,
    place: &'a Place,
    ctl: &'a Ctl,
    branch: String,
    /// What the ids of the setup's calls begin with.
    ids: String,
    /// Under which key the store counts the setups of this claim that failed, and how many did.
    retry_key: String,
    tries: u32,
}

impl Supervisor {
    /// A new session on a claimed task: the checkout, the workspace's path, the latest main if
    /// the gate sent the task back, the packet.
    pub(in crate::run::supervisor::setup) async fn begin(
        &self,
        agent: &AgentRow,
        task: &TaskRow,
        place: &Place,
        ctl: &Ctl,
    ) -> Result<(u32, Saved, Option<String>, HashSet<String>), SupervisorError> {
        let ctx = &self.inner.ctx;
        let start = self.begin_setup(agent, task, place, ctl).await;
        let made = self.check_out(&start).await?;
        let workspace = self.find_workspace(&start).await?;
        let (reasons, synced) = self.bring_up_to_date(&start, &made).await?;
        let notes = self.notes_of(task).await;
        let laid = self.lay_aside(agent, task, place, format!("{}.aside", start.ids), (&reasons, &notes), ctl).await?;
        let back = told(&reasons).map(|told| came_back(&task.id, Some(&told), &synced, laid));
        let helpers = ctx.store.children(ctx.run_id, &task.id).await?;
        let before = self.what_is_known(&start, laid).await?;
        let mode = Lease::of_task(task, ctx.settings.lease_policy).mode;
        let text = packet(
            (task, mode),
            (&start.branch, &before),
            workspace.as_deref(),
            &place.dir,
            back.as_deref(),
            &notes,
            &helpers,
        );
        // Merged helpers' reports are in the fresh packet: the session has been told, so the
        // close notifier does not also queue a message for them. Replaced helpers are left to it.
        let announced: HashSet<String> =
            helpers.iter().filter(|h| h.state == TaskState::Merged).map(|h| h.id.clone()).collect();
        let number =
            ctx.store.start_agent_session(&agent.id, TASK_SESSION, Some(&task.id), &encode_packet(&text)?).await?;
        Ok((number, Saved::new(text), workspace, announced))
    }

    /// The setup execs carry the task and its claim; the first try uses the stable ids, and
    /// a failed or interrupted try bumps a stored counter so the next setup of the same
    /// claim uses fresh ids instead of the worker journal's old error forever.
    async fn begin_setup<'a>(
        &self,
        agent: &'a AgentRow,
        task: &'a TaskRow,
        place: &'a Place,
        ctl: &'a Ctl,
    ) -> Start<'a> {
        let setup = format!("{}.{}.c{}", agent.id, task.id, task.data.claims);
        let retry_key = format!("setup_retry.{setup}");
        let failed = self.inner.ctx.store.meta(&retry_key).await;
        let tries: u32 = failed.ok().flatten().and_then(|s| s.parse().ok()).unwrap_or(0);
        let ids = format!("{setup}{}", setup_retry_suffix(tries));
        Start { agent, task, place, ctl, branch: repo::task_branch(task), ids, retry_key, tries }
    }

    /// Checks the task's branch out on the worker.
    async fn check_out(&self, start: &Start<'_>) -> Result<ToolOutput, SupervisorError> {
        let ctx = &self.inner.ctx;
        let Start { agent, task, place, ctl, branch, .. } = start;
        let checkout = repo::checkout_exec(
            format!("{}.checkout", start.ids),
            (&ctx.settings.project, &place.worker, &place.dir),
            (branch, &ahead::starts_from(ctx, task).await?),
            &agent.id,
        );
        let made = match repo::run(self.inner.link.as_ref(), checkout, place.sandbox.clone(), &ctl.abort).await {
            Ok(made) => made,
            Err(e) => {
                self.bump_setup_retry(&start.retry_key, start.tries).await;
                if matches!(e, repo::RepoRunError::Cancelled) {
                    return Err(SupervisorError::Stopped);
                }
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
                return Err(SupervisorError::Checkout { branch: branch.clone(), reason: e.to_string() });
            }
        };
        // A branch that already exists (a later fresh claim after reassign/sent-back) checks out
        // at its own head, which is not the task's base: record the checkout head only when the
        // task has no base yet (the first claim creates the branch).
        if task.data.base_sha.is_empty()
            && let Some(head) = checkout_head(&made.content)
        {
            ctx.store.set_task_base_sha(&task.id, &head).await?;
        }
        Ok(made)
    }

    /// The absolute path of the checkout, kept for later sessions; `None` if the worker did not say it.
    async fn find_workspace(&self, start: &Start<'_>) -> Result<Option<String>, SupervisorError> {
        let Start { agent, task, place, ctl, .. } = start;
        let workspace = match self.probe_workspace(agent, place, &start.ids, ctl).await? {
            Probe::Found(ws) => Some(ws),
            Probe::Missing | Probe::Transient(_) => {
                self.bump_setup_retry(&start.retry_key, start.tries).await;
                None
            }
        };
        if let Some(ws) = &workspace {
            self.remember_workspace(agent, &task.id, ws).await?;
        }
        Ok(workspace)
    }

    /// Brings into the checkout that was `made` what is newer elsewhere. Returns why the gate sent the
    /// task back, and what the agent has to know of what was brought in.
    async fn bring_up_to_date(
        &self,
        start: &Start<'_>,
        made: &ToolOutput,
    ) -> Result<(Vec<String>, String), SupervisorError> {
        let Start { agent, task, place, ctl, ids, .. } = start;
        // Sent back, and not carried on from its own finished session (another agent has it
        // now, or that session was taken away): the reason goes in the packet.
        let mut synced = String::new();
        let reasons = self.inner.ctx.store.gate_reasons(&task.id, REASONS_READ).await?;
        if !reasons.is_empty() {
            synced = self.bring_in(agent, task, place, &format!("{ids}.sync"), ctl).await?;
        } else if kept_local_branch(&made.content) {
            // The branch this worker kept from before may be behind what was pushed since. What an
            // earlier session left open there would keep it from being merged in.
            if has_open_changes(&made.content) {
                self.keep_work(agent, &place.worker, &task.id, "left open").await;
            }
            self.catch_up_branch(agent, task, place, format!("{ids}.sync.task"), ctl).await?;
        }
        Ok((reasons, synced))
    }

    /// What the project knows of the task besides the task itself. What it starts from is laid into the
    /// checkout on the way. `laid`: what the packet leaves out of the notes is there already.
    async fn what_is_known(&self, start: &Start<'_>, laid: bool) -> Result<Before, SupervisorError> {
        let ctx = &self.inner.ctx;
        let task = start.task;
        let asked = crate::run::origin::first_asked(&ctx.store, task).await?;
        let gate_runs = ctx.settings.left_to_the_gate(&task.data.done_test);
        let own = self.changed_on(&start.branch).await;
        let mut before = Before { gate_runs, asked, own, laid, ..Before::default() };
        before.outcome = tell_builder(ctx, task).await?;
        before.long = shape::told(ctx, &task.data.files).await;
        before.test = write::tell_writer(ctx, task).await?;
        before.wave = wave::tell(ctx, task).await?;
        before.plan = wave::pointer(ctx, task).await?;
        self.lay_what_it_starts_from(start).await?;
        if shown::may_show(ctx, task) {
            before.shown = shown::told(&shown::ways(ctx).await, None);
        }
        let (with, rest) = skills::of_task(ctx, task, &[]).await;
        before.skills = skills::for_agent(&with, &rest);
        before.services = ctx.hub.services().and_then(|s| s.told(&ctx.settings.project));
        ctx.store.set_task_skills(&task.id, &skills::ids(&with)).await?;
        for old in &task.data.replaces {
            let files = self.changed_on(&format!("task/{old}")).await;
            if !files.is_empty() {
                before.replaced.push((old.clone(), files));
            }
        }
        Ok(before)
    }

    /// The files that differ from main on `branch`, which was pushed before by whoever had it: without a
    /// branch, none.
    async fn changed_on(&self, branch: &str) -> Vec<String> {
        let ctx = &self.inner.ctx;
        ctx.repos.changed_files(&ctx.settings.project, MAIN, branch).await.unwrap_or_default()
    }

    /// Lays the files into the checkout that the writer of a test or of a first document starts from.
    async fn lay_what_it_starts_from(&self, start: &Start<'_>) -> Result<(), SupervisorError> {
        let ctx = &self.inner.ctx;
        let mut beside = write::lay(ctx, start.task).await?;
        beside.extend(wave::lay(ctx, start.task).await?);
        for (n, command) in beside.iter().enumerate() {
            let id = if n == 0 { format!("{}.lay", start.ids) } else { format!("{}.lay{n}", start.ids) };
            self.lay(start.agent, start.place, id, command, start.ctl).await?;
        }
        Ok(())
    }
}
