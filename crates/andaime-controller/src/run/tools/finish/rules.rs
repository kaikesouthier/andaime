//! What a commit has to keep to before it may go on to the gate.

use super::commit::Work;
use super::ending::Ending;
use super::told::Reasons;
use super::{Over, refused, unless};
use crate::git::full_sha;
use crate::run::prove::tool::{Tried, at_finish};
use crate::run::prove::{doors, mend, pleasing, wave};
use crate::run::tools::closing;
use crate::run::{RunCtx, reads, results, shape, undone};
use andaime_store::{LeaseMode, TaskData};

impl Ending<'_> {
    /// Every rule that the commit breaks, those that weigh most first.
    pub(super) async fn keeps_rules(&self, work: &Work) -> Result<Reasons, Over> {
        let Work { sha, changed, .. } = work;
        let (ctx, task_id) = (self.ctx, self.task.id.as_str());
        let mut broken = Reasons::default();
        broken.keep(keeps_lease(work))?;
        broken.keep(self.keeps_to_its_files(changed).await)?;
        broken.keep(owners_page(ctx, sha, changed).await)?;
        broken.keep(unless(closing::emptied(ctx, task_id, sha).await?))?;
        broken.keep(unless(closing::heap(ctx, task_id, sha, changed).await?))?;
        broken.keep(unless(doors::asked_once(ctx, &self.task, sha, changed).await?))?;
        broken.keep(unless(pleasing::asked_once(ctx, &self.task, sha, changed).await?))?;
        broken.keep(unless(undone::asked_once(ctx, task_id, sha).await?))?;
        broken.keep(unless(shape::stopped(ctx, task_id, sha, work.mode != LeaseMode::Serial).await?))?;
        Ok(broken)
    }

    /// Nothing is changed that only the owner may change, and in a project whose agents only answer, nothing but
    /// answers.
    async fn keeps_to_its_files(&self, changed: &[String]) -> Result<(), Over> {
        let settings = &self.ctx.settings;
        if let Some(why) = reads::more_than_answers(settings, changed) {
            return Err(refused(format!("Error: the task is not finished: {why}, then call `finish` again.")));
        }
        let (project, kept) = (&settings.project, &settings.gate.owned);
        if let Some(why) = crate::brief::keeps_out(&self.ctx.store, project, kept, changed).await? {
            return Err(refused(format!("Error: the task is not finished: {why}. Then call `finish` again.")));
        }
        Ok(())
    }

    /// What a planner wrote can be worked with.
    pub(super) async fn plan_holds(&self, work: &Work) -> Result<(), Over> {
        if !self.task.plans() {
            return Ok(());
        }
        let (who, commit) = ((self.caller, self.exec_id), (work.sha.as_str(), work.place.worker.as_str()));
        let checked = Box::pin(wave::check(&self.tool.link, self.ctx, who, &self.task, commit)).await?;
        checked.map_err(|why| refused(format!("Error: the task is not finished: {why}")))
    }

    /// The agent saw the pages that it changed.
    pub(super) async fn was_looked_at(&self, work: &Work) -> Result<(), Over> {
        let caps = self.tool.link.worker_caps(&work.place.worker);
        unless(closing::unseen(self.ctx, self.caller, caps.as_ref(), &work.changed).await?)
    }

    /// The machine tries what the work is for before anything else is spent on it.
    pub(super) async fn gets_further(&self, work: &Work, sha: &str) -> Result<(), Over> {
        let (who, commit) = ((self.caller, self.exec_id), (sha, work.place.worker.as_str()));
        match at_finish(self.ctx, &self.tool.link, who, &self.task, commit).await? {
            Tried::Further => {}
            Tried::NoFurther(told) => return Err(refused(told)),
            Tried::GivenUp(why) => return Err(Over::Told(self.hand_back(("no_further", &why, "")).await?)),
        }
        unless(Box::pin(mend::at_finish(self.ctx, self.exec_id, &self.task, sha)).await?)
    }
}

/// A serial task changes only what it declared.
fn keeps_lease(work: &Work) -> Result<(), Over> {
    if work.mode != LeaseMode::Serial || work.outside.is_empty() {
        return Ok(());
    }
    Err(refused(format!(
        "Error: the commit changes files outside this task's file lease ({lease}): {files}. The task is \
         not finished; revert or move those changes, then call `finish` again.",
        lease = lease_scope_text(&work.current.data),
        files = work.outside.join(", "),
    )))
}

/// The effective scope named in the serial finish refusal: `files` (or `any file`) plus the
/// declared `exclusive` entries.
fn lease_scope_text(data: &TaskData) -> String {
    let files = if data.files.is_empty() { "any file".to_owned() } else { data.files.join(", ") };
    if data.exclusive.is_empty() { files } else { format!("{files}; exclusive [{}]", data.exclusive.join(", ")) }
}

/// The files that a commit `changed` for the owner's page can be read. Git that cannot say is
/// no reason to hold the task: the page tells it too.
async fn owners_page(ctx: &RunCtx, sha: &str, changed: &[String]) -> Result<(), Over> {
    let project = &ctx.settings.project;
    if !full_sha(sha) || !matches!(ctx.repos.has_commit(project, sha).await, Ok(true)) {
        return Ok(());
    }
    let why = results::unreadable(&ctx.repos, project, sha, changed).await.unwrap_or_else(|e| {
        tracing::warn!(commit = %sha, error = %e, "could not read the files for the owner's page");
        None
    });
    let Some(why) = why else { return Ok(()) };
    Err(refused(format!(
        "Error: the task is not finished: {why}. Write it with the project's own command, in the form that \
         `read_skill` tells under the name `results`, or give the file another name if it is something else. \
         Then call `finish` again."
    )))
}
