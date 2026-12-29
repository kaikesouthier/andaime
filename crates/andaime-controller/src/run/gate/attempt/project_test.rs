//! The project's done-test on an attempt's merge, once, unless a check of the same command answered it.

use super::site::{Attempt, Site};
use super::step::Progress;
use super::verdict::{known_pass, verdict};
use super::{AttemptOutcome, map_call_error, ms_since};
use crate::run::gate::counts;
use crate::run::gate::job::Job;
use crate::run::repo;
use andaime_core::ToolOutput;
use std::time::Instant;

impl Site<'_> {
    /// Runs the project's done-test `cmd`, or takes what is remembered of it on this very tree. What it says of
    /// main and how many tests it ran goes into `progress`. One that could not run says nothing, and the attempt
    /// goes on.
    pub(super) async fn project_test(&self, cmd: &str, progress: &mut Progress) -> Result<(), AttemptOutcome> {
        let Attempt { ctx, metrics, task, row, worker, .. } = &self.attempt;
        self.attempt.may_ask().await?;
        let job = Job::project_test(cmd, self.env.cache_on);
        if self.recalled_project_test(&job, progress).await {
            return Ok(());
        }
        let started = Instant::now();
        let Some(out) = self.run_project_test(&job).await? else { return Ok(()) };
        if ctx.shutdown.is_cancelled() {
            return Err(AttemptOutcome::Stopped);
        }
        self.attempt.still_worker().await?;
        let took = ms_since(started);
        let found = counts::parse(&out.content);
        let judged = verdict(&self.on.commit, &self.env.in_verdict(), &out, found);
        tracing::info!(
            task = %task.id, entry = row.id, check = %job.name, shard = "", cached = false,
            duration_ms = took, worker = %worker, env = %self.env.tag, "gate check"
        );
        metrics.record_check(false);
        if job.cacheable
            && let Some(test) = judged.as_ref().filter(|test| test.passed)
        {
            self.remember(&job, found, test.detail.clone()).await;
        }
        progress.sample = found;
        progress.main_test = judged;
        progress.timings.done_test_ms = progress.timings.done_test_ms.saturating_add(took);
        Ok(())
    }

    /// Whether a pass of it on this very tree is remembered. Then it goes into `progress` as if it had run.
    async fn recalled_project_test(&self, job: &Job, progress: &mut Progress) -> bool {
        let Attempt { ctx, metrics, task, row, worker, .. } = &self.attempt;
        if !job.cacheable {
            return false;
        }
        let key = job.key(ctx, &self.on.tree, &self.on.base, &self.env.identity);
        let entry = match ctx.store.gate_cache_get(&key.key()).await {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                tracing::debug!(task = %task.id, entry = row.id, check = %job.name, "gate cache miss");
                return false;
            }
            Err(e) => {
                self.cache_unread(job, &e);
                return false;
            }
        };
        progress.sample = entry.tests;
        progress.main_test = Some(known_pass(&self.on.commit, self.env.in_verdict(), entry));
        tracing::info!(
            task = %task.id, entry = row.id, check = %job.name, shard = "", cached = true,
            duration_ms = 0, worker = %worker, env = %self.env.tag, "gate check"
        );
        metrics.record_check(true);
        true
    }

    /// Runs it. `None`: it could not run, for a reason that does not end the attempt.
    async fn run_project_test(&self, job: &Job) -> Result<Option<ToolOutput>, AttemptOutcome> {
        let step = repo::project_test_step(&job.command, &self.env.tag);
        match self.attempt.shell(&step, &job.command, job.timeout_secs).await.map_err(map_call_error) {
            Ok(out) => Ok(Some(out)),
            Err(ends @ (AttemptOutcome::Stopped | AttemptOutcome::Paused | AttemptOutcome::WorkerGone(_))) => Err(ends),
            Err(other) => {
                if let AttemptOutcome::Infra(e) = other {
                    tracing::info!(error = %e, "the project's done-test could not run in the gate");
                }
                Ok(None)
            }
        }
    }
}
