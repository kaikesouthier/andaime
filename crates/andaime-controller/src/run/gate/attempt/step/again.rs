//! A second look at a step that failed: whether that was chance, or everybody's trouble.

use super::GateStep;
use crate::run::gate::attempt::site::{Attempt, Site};
use crate::run::gate::attempt::{AttemptOutcome, Ran};
use crate::run::gate::baseline::{BaselineCheck, Doubt};
use crate::run::gate::chance::{self, Second};
use crate::run::gate::{baseline, failure};
use andaime_core::ToolOutput;
use andaime_store::TestCounts;
use std::collections::BTreeSet;
use std::time::Instant;

/// How a step ended, after a second look where it failed.
pub(super) struct Tried {
    /// When it began.
    pub(super) started: Instant,
    pub(super) out: ToolOutput,
    pub(super) ran: Ran,
    pub(super) counts: Option<TestCounts>,
    /// Whether it failed by chance, and what its agent should know about it if not.
    pub(super) note: String,
    /// Why nobody is to blame, though it failed again.
    pub(super) nobodys: Option<String>,
    /// What failed each time it ran.
    pub(super) each: BTreeSet<String>,
    /// Why it holds nobody up, though it failed.
    pub(super) through: Option<String>,
}

impl Tried {
    pub(super) fn of(step: &GateStep, out: ToolOutput, started: Instant) -> Self {
        let (ran, counts) = step.judge(&out);
        let (note, each) = (String::new(), BTreeSet::new());
        Self { started, out, ran, counts, note, nobodys: None, each, through: None }
    }
}

impl Site<'_> {
    /// `tried`, after one more run where it failed and that looks like chance ([`chance`]).
    pub(super) async fn tried_again(&self, step: &GateStep, mut tried: Tried) -> Result<Tried, AttemptOutcome> {
        let Attempt { ctx, exec, task, worker, .. } = &self.attempt;
        let failed = matches!(tried.ran, Ran::Failed(_))
            && (step.is_check || step.is_project_test)
            && !failure::could_not_run(&step.job.command, &tried.out);
        let Some(info) = self.attempt.info.as_ref().filter(|_| failed) else { return Ok(tried) };
        let request = BaselineCheck {
            worker,
            info,
            base_commit: &self.on.commit,
            base_tree: &self.on.tree,
            env: &self.env.identity,
            env_tag: &self.env.tag,
            cache_on: self.env.cache_on,
            doubt: Doubt::Nothing,
            is_main: false,
            name: &step.job.name,
            slot: &step.job.slot,
            command: step.whole(),
            timeout_secs: step.job.timeout_secs,
            exec_prefix: &format!("{}.again{}", self.attempt.exec_prefix(), step.step_index),
            dir: &format!("{}.again", self.base_dir(step)),
        };
        let passes = |out: &ToolOutput| matches!(step.judge(out).0, Ran::Passed);
        let tasks = [task.id.as_str()];
        match chance::second_run(ctx, exec, &request, &tasks, step.is_done_test, &tried.out, passes).await? {
            Second::Passed { out, note } => tried = Tried { note, ..Tried::of(step, out, tried.started) },
            Second::LetThrough(why) => tried.through = Some(why),
            Second::Blame { why, each } => (tried.note, tried.each) = (why, each),
            Second::Everybodys { why, each } => {
                tried.each = each;
                let all = ctx.store.gate_attempts(self.attempt.entry.id).await;
                let all = all.map_err(|e| AttemptOutcome::Infra(e.into()))?;
                let waited = all.iter().filter(|a| a.cause == chance::EVERYBODYS).count();
                if waited < chance::WAITS {
                    tried.nobodys = Some(why);
                } else {
                    tried.note = format!(
                        "\n\nThese tests fail with others' work too, or did not fail each time. But with yours the \
                         check failed {} times in a row, so see whether it plays a part.",
                        2 * waited + 2
                    );
                }
            }
        }
        Ok(tried)
    }

    /// The checkout that `step` runs in on the base.
    pub(super) fn base_dir(&self, step: &GateStep) -> String {
        let Attempt { ctx, entry, row, .. } = &self.attempt;
        baseline::baseline_dir(&ctx.settings.project, entry.id, row.attempt_no, step.step_index, &row.checkout_dir)
    }
}
