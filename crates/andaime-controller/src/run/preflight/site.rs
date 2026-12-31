//! Where one preflight runs and on what, until when, and what its calls on the worker look like.

use super::Ask;
use super::link::{CALL_SLACK, bounded_repo_secs, call_bounded};
use crate::git::{MAIN, full_sha};
use crate::run::host::WorkerLink;
use crate::run::repo::{self, REPO_TIMEOUT, shell_input};
use crate::run::{RunCtx, gate::attempt::checkout_matches};
use crate::sandbox::{cannot_sandbox, sandboxes};
use andaime_core::ToolOutput;
use andaime_proto::{Capabilities, Sandbox};
use andaime_store::{NewExec, Preflight};
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Why a preflight ends that has no time left.
pub(super) const OUT_OF_TIME: &str = "the preflight budget ran out";
/// With less time than this nothing is begun any more.
const TOO_LITTLE: Duration = Duration::from_secs(1);

/// One preflight while it runs.
pub(super) struct Site<'a> {
    pub(super) ctx: &'a RunCtx,
    pub(super) link: &'a Arc<dyn WorkerLink>,
    pub(super) ask: &'a Ask<'a>,
    pub(super) caps: Capabilities,
    /// The commit of main the branch started from.
    pub(super) base: String,
    /// The tree of the commit that is tried.
    pub(super) tree: String,
    pub(super) deadline: Instant,
    pub(super) dir: String,
    /// The checks run where the gate runs them: in the checkout's own sandbox, on workers that can.
    sandbox: Option<Sandbox>,
}

/// What the worker can do, if that is enough for a preflight. A preflight runs in the checkout's
/// sandbox when the project has sandboxes, so a worker that cannot run that sandbox runs none of it.
fn able(ctx: &RunCtx, link: &dyn WorkerLink, worker: &str) -> Result<Capabilities, String> {
    let caps = link.worker_caps(worker).ok_or("the worker did not report its capabilities")?;
    if !caps.checkout_commit || !caps.verify_checkout {
        return Err("the worker cannot materialize a verified clean checkout".to_owned());
    }
    if ctx.settings.sandbox.is_some() && !sandboxes(Some(&caps)) {
        return Err(cannot_sandbox(worker, &caps.sandbox));
    }
    Ok(caps)
}

/// Goes on if the controller's repository has the commit, and the task's branch is there.
async fn pushed(ctx: &RunCtx, ask: &Ask<'_>) -> Result<(), String> {
    let (project, sha, branch) = (&ctx.settings.project, ask.sha, ask.branch);
    if !full_sha(sha) {
        return Err("the commit is not a full commit id".to_owned());
    }
    if !ctx.repos.has_commit(project, sha).await.map_err(|e| format!("could not read the repository: {e}"))? {
        return Err("the controller's repository does not have the committed head".to_owned());
    }
    match ctx.repos.rev(project, branch).await.map_err(|e| format!("could not read the task branch: {e}"))? {
        Some(head) if head == sha => Ok(()),
        Some(head) => {
            let at = repo::short_commit(&head);
            Err(format!("the task branch {branch} is at {at}, not the committed head"))
        }
        None => Err(format!("the task branch {branch} is not in the repository")),
    }
}

/// The commit of main that `sha` started from.
async fn started_from(ctx: &RunCtx, sha: &str) -> Result<String, String> {
    let project = &ctx.settings.project;
    let main = ctx.repos.rev(project, MAIN).await.map_err(|e| format!("could not read main: {e}"))?;
    let main = main.ok_or("main has no commit")?;
    let base = ctx.repos.merge_base(project, &main, sha).await;
    let base = base.map_err(|e| format!("could not find the merge base: {e}"))?;
    base.ok_or_else(|| "the task branch shares no history with main".to_owned())
}

impl<'a> Site<'a> {
    /// Finds out whether what is asked for can be tried, and where. What it learns of the commit goes into
    /// `preflight` on the way.
    ///
    /// # Errors
    /// Why it cannot.
    pub(super) async fn find(
        ctx: &'a RunCtx,
        link: &'a Arc<dyn WorkerLink>,
        ask: &'a Ask<'a>,
        preflight: &mut Preflight,
    ) -> Result<Self, String> {
        let project = &ctx.settings.project;
        let caps = able(ctx, link.as_ref(), ask.worker)?;
        pushed(ctx, ask).await?;
        let base = started_from(ctx, ask.sha).await?;
        preflight.base.clone_from(&base);
        let tree = ctx.repos.tree(project, ask.sha).await;
        let tree = tree.map_err(|e| format!("could not read the committed tree: {e}"))?;
        preflight.tree.clone_from(&tree);
        let deadline = Instant::now() + Duration::from_secs(u64::from(ctx.settings.gate.pre_gate_timeout_secs));
        let dir = repo::preflight_dir(project, ask.task_id, ask.sha, &repo::new_ulid());
        let mut site = Self { ctx, link, ask, caps, base, tree, deadline, dir, sandbox: None };
        site.in_time()?;
        if let Some(plan) = ctx.settings.sandbox.as_ref() {
            let sandbox = plan
                .gate_sandbox(&site.dir)
                .map_err(|e| format!("the preflight checkout gets no sandbox: {e}"))?
                .ok_or_else(|| "the preflight checkout gets no sandbox".to_owned())?;
            site.sandbox = Some(sandbox);
        }
        Ok(site)
    }

    /// What is left of the budget, if that is enough to begin something.
    pub(super) fn time_left(&self) -> Option<Duration> {
        Some(self.deadline.saturating_duration_since(Instant::now())).filter(|left| *left >= TOO_LITTLE)
    }

    pub(super) fn in_time(&self) -> Result<Duration, String> {
        self.time_left().ok_or_else(|| OUT_OF_TIME.to_owned())
    }

    fn exec(&self, step: &str, tool: &str, input: Value, cwd: Option<String>, timeout_secs: u32) -> NewExec {
        NewExec {
            id: Some(format!("{}.pf.{step}", self.ask.exec_id)),
            worker_id: self.ask.worker.to_owned(),
            tool: tool.into(),
            input,
            cwd,
            timeout_secs,
            requested_by: self.ask.caller.agent.clone(),
        }
    }

    /// Has the worker run `command` in the checkout as `step`, for at most `secs`, with `left` of the budget.
    pub(super) async fn shell(
        &self,
        step: &str,
        command: &str,
        secs: u32,
        left: Duration,
    ) -> Result<ToolOutput, String> {
        let (input, time) = shell_input(command, secs);
        let time = u32::try_from(time.as_secs()).unwrap_or(secs.saturating_add(30));
        let exec = self.exec(step, "shell", input, Some(self.dir.clone()), time);
        let (link, sandbox) = (self.link.as_ref(), self.sandbox.clone());
        call_bounded(link, exec, sandbox, left.saturating_add(CALL_SLACK), &self.ctx.shutdown).await
    }

    /// Has the worker do `action` with the checkout as `step`, and proves by its answer that this holds the commit
    /// and nothing else. `what` it is that fails, and what is wrong with the checkout `otherwise`.
    pub(super) async fn repo(
        &self,
        (step, action): (&str, &str),
        input: Value,
        (what, otherwise): (&str, &str),
    ) -> Result<(), String> {
        let left = self.in_time()?;
        let exec = self.exec(step, "repo", input, None, bounded_repo_secs(left));
        let time = left.min(REPO_TIMEOUT).saturating_add(CALL_SLACK);
        let out = call_bounded(self.link.as_ref(), exec, None, time, &self.ctx.shutdown).await?;
        let answer = repo::repo_answer(action, &out).map_err(|why| format!("the preflight {what} failed: {why}"))?;
        if checkout_matches(&answer, self.ask.sha, &self.tree) {
            Ok(())
        } else {
            Err(format!("the preflight checkout is not {otherwise}"))
        }
    }
}
