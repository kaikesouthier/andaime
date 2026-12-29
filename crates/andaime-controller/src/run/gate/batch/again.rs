//! A second look at what failed on a batch's combined tree: whether that was chance, or everybody's trouble.

use super::outcome::{BatchOutcome, ended};
use super::site::Site;
use crate::run::gate::attempt::Ran;
use crate::run::gate::baseline::{BaselineCheck, Doubt};
use crate::run::gate::chance::{self, Second};
use crate::run::gate::job::Job;
use crate::run::gate::{baseline, failure};
use crate::run::repo;
use andaime_core::ToolOutput;
use std::collections::BTreeSet;

/// How a command ended on the combined tree, after a second look where it failed.
pub(super) struct Tried {
    pub(super) out: ToolOutput,
    /// What to say beside it.
    pub(super) note: String,
    /// Whether it fails with everybody's work, so that this batch is not to blame.
    pub(super) everybodys: bool,
    /// What failed each time it ran.
    pub(super) each: BTreeSet<String>,
    /// Why it holds nobody up, though it failed.
    pub(super) through: Option<String>,
}

impl Site<'_> {
    /// What `job`, the step `index`, came to that ended with `out`: after one more run where it failed by `judge`, and
    /// that looks like chance (see [`chance`]).
    pub(super) async fn tried_again(
        &self,
        (job, index): (&Job, usize),
        out: ToolOutput,
        judge: impl Fn(&ToolOutput) -> Ran,
    ) -> Result<Tried, BatchOutcome> {
        let mut tried = Tried { out, note: String::new(), everybodys: false, each: BTreeSet::new(), through: None };
        let failed = matches!(judge(&tried.out), Ran::Failed(_)) && !failure::could_not_run(&job.command, &tried.out);
        let Some(info) = self.batch.info.as_ref().filter(|_| failed) else { return Ok(tried) };
        let (ctx, exec, id) = (self.batch.ctx, self.batch.exec, self.batch.row.id);
        let request = BaselineCheck {
            worker: &self.batch.worker,
            info,
            base_commit: &self.on.commit,
            base_tree: &self.on.tree,
            env: &self.env.identity,
            env_tag: &self.env.tag,
            cache_on: false,
            doubt: Doubt::Nothing,
            is_main: false,
            name: &job.name,
            slot: &job.slot,
            command: &job.command,
            timeout_secs: job.timeout_secs,
            exec_prefix: &format!("{}.again{index}", repo::batch_exec_prefix(id)),
            dir: &format!("{}.again", self.base_dir(index)),
        };
        let passes = |out: &ToolOutput| matches!(judge(out), Ran::Passed);
        let second = chance::second_run(ctx, exec, &request, &self.batch.tasks(), false, &tried.out, passes).await;
        match second.map_err(ended)? {
            Second::Passed { out, note } => (tried.out, tried.note) = (out, note),
            Second::LetThrough(why) => tried.through = Some(why),
            Second::Blame { why, each } => (tried.note, tried.each) = (why, each),
            Second::Everybodys { why, each } => {
                (tried.note, tried.everybodys, tried.each) = (format!("\n\n{why}"), true, each);
            }
        }
        Ok(tried)
    }

    /// The checkout that the step `index` runs in on main.
    pub(super) fn base_dir(&self, index: usize) -> String {
        let (project, row) = (&self.batch.ctx.settings.project, &self.batch.row);
        baseline::baseline_dir(project, row.id, 0, index, &row.checkout_dir)
    }
}
