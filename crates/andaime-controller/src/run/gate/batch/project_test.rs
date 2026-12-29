//! The project's done-test on the combined tree of a batch, once.

use super::blame::Failed;
use super::checks::Progress;
use super::outcome::{BatchOutcome, map_call_error};
use super::site::Site;
use crate::run::gate::attempt::{judge_done_test, known_pass, ms_since, verdict};
use crate::run::gate::job::Job;
use crate::run::gate::{GateError, counts};
use crate::run::repo::{self, first_line};
use andaime_core::ToolOutput;
use std::time::Instant;

impl Site<'_> {
    /// Runs the project's done-test `cmd`, or takes what is remembered of it on this very tree. What it says of
    /// main and how many tests it ran goes into `progress`.
    pub(super) async fn project_test(&self, cmd: &str, progress: &mut Progress) -> Result<(), BatchOutcome> {
        self.batch.goes_on().await?;
        let (job, commit, env) = (Job::project_test(cmd, self.env.cache_on), &self.on.commit, self.env.in_verdict());
        if let Some(pass) = self.recalled(&job).await {
            progress.sample = pass.tests;
            progress.main_test = Some(known_pass(commit, env, pass));
            return Ok(());
        }
        let started = Instant::now();
        let step = repo::project_test_step(&job.command, &self.env.tag);
        let out = self.batch.shell(&step, &job.command, job.timeout_secs).await.map_err(map_call_error)?;
        let judge = |out: &ToolOutput| judge_done_test(out, counts::parse(&out.content));
        // The number after those of the checks.
        let index = self.batch.ctx.settings.checks.len();
        let tried = self.tried_again((&job, index), out, judge).await?;
        let found = counts::parse(&tried.out.content);
        progress.timings.done_test_ms = progress.timings.done_test_ms.saturating_add(ms_since(started));
        self.batch.metrics.record_check(false);
        match verdict(commit, &env, &tried.out, found) {
            Some(test) if test.passed => {
                self.log_pass(&job, progress.timings.done_test_ms);
                self.remember(&job, found, test.detail.clone()).await;
                progress.sample = found;
                progress.main_test = Some(test);
                Ok(())
            }
            Some(_) if tried.through.is_some() => Ok(()),
            Some(test) => {
                let (who, note) = (self.batch.whose(), &tried.note);
                let reason = format!("The project's done-test failed on main merged with {who}: {}{note}", test.detail);
                let failed = Failed { job: &job, index, tried: &tried, reason, cause: "done_test", part: false };
                self.blame(&failed).await.map(drop)
            }
            None => Err(BatchOutcome::Infra(GateError::Worker(format!(
                "the project's done-test could not run on the combined tree: {}",
                first_line(&tried.out.content)
            )))),
        }
    }
}
