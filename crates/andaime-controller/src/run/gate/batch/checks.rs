//! The project's checks on the combined tree of a batch, each in its turn.

mod part;

use super::again::Tried;
use super::blame::Failed;
use super::outcome::{BatchOutcome, map_call_error};
use super::site::Site;
use crate::run::gate::attempt::{
    Ran, broken_check_is_lost_checkout, describe, judge, ms_since, remembered_verdict, set, verdict,
};
use crate::run::gate::job::Job;
use crate::run::gate::parts::Runs;
use crate::run::gate::{GateError, baseline, chance, counts, env, failure, groups, parts};
use crate::run::{Check, RunEvent, pace, repo};
use andaime_store::{BatchTimings, CheckCacheEntry, GateCheck, MainTest, TestCounts, now_ms};
use std::time::Instant;

/// What came of the checks so far.
pub(super) struct Progress {
    pub(super) checks: Vec<GateCheck>,
    /// What the project's done-test counted.
    pub(super) sample: Option<TestCounts>,
    /// Main's verdict on the combined tree, from the configured check that runs the project's
    /// done-test command (the same command never runs twice on one tree) or from the done-test itself.
    pub(super) main_test: Option<MainTest>,
    /// Whether a check of the same command was let through: that is no verdict on main, and it would only
    /// fail again.
    pub(super) answered: bool,
    pub(super) timings: BatchTimings,
}

/// One of the project's checks.
struct Step<'a> {
    index: usize,
    check: &'a Check,
    job: Job,
    /// How much of it runs.
    runs: Runs<'a>,
    /// Whether it runs the project's done-test command, so that its output is main's verdict too.
    is_project_test: bool,
}

impl Site<'_> {
    /// Runs the configured checks in their order, and ends the batch with the first that fails because of it.
    pub(super) async fn run_checks(&self, progress: &mut Progress) -> Result<(), BatchOutcome> {
        let checks = &self.batch.ctx.settings.checks;
        for (index, check) in checks.iter().enumerate() {
            let runs = self.batch.before.of(checks, index);
            if runs == Runs::Nothing {
                set(&mut progress.checks, index, "queued", groups::PASSED.into(), false, None);
                continue;
            }
            let is_project_test = self.batch.project_test() == Some(check.command.trim());
            let job = Job::check(check, self.env.cache_on);
            self.run_step(&Step { index, check, job, runs, is_project_test }, progress).await?;
        }
        Ok(())
    }

    async fn run_step(&self, step: &Step<'_>, progress: &mut Progress) -> Result<(), BatchOutcome> {
        self.batch.goes_on().await?;
        if let Some(pass) = self.recalled(&step.job).await {
            set(&mut progress.checks, step.index, "pass", pass.detail, true, None);
            if step.is_project_test {
                progress.main_test = remembered_verdict(&self.on.commit, &self.env.in_verdict(), pass.tests);
            }
            return self.show(progress).await;
        }
        set(&mut progress.checks, step.index, "running", String::new(), false, None);
        self.show(progress).await?;
        let started = Instant::now();
        if let Some(note) = self.part(step, started, progress).await? {
            return self.passed_in_part(step, progress, &note, ms_since(started)).await;
        }
        let tried = self.ran(step, step.index, &step.job.command).await?;
        let took = ms_since(started);
        progress.timings.checks_ms = progress.timings.checks_ms.saturating_add(took);
        match judge(&tried.out) {
            Ran::Passed => self.passed(step, progress, &tried, took).await,
            Ran::Failed(log) => self.failed(step, progress, &tried, (&log, took)).await,
            Ran::Broken(why) => {
                let reason = format!("the batch check `{}` could not run: {why}", step.job.name);
                Err(if broken_check_is_lost_checkout(&why) {
                    BatchOutcome::Failed { step: Some(step.index), reason, cause: "worker_lost_checkout" }
                } else {
                    BatchOutcome::Infra(GateError::Worker(reason))
                })
            }
        }
    }

    /// Stores how the checks stand, and shows it.
    async fn show(&self, progress: &Progress) -> Result<(), BatchOutcome> {
        self.batch.keep_checks(&progress.checks).await?;
        self.batch.ctx.emit(RunEvent::Gate);
        Ok(())
    }

    /// Runs `command`, which is the check of `step` or a part of it, as the step `index` of the batch.
    async fn ran(&self, step: &Step<'_>, index: usize, command: &str) -> Result<Tried, BatchOutcome> {
        let id = repo::check_step(index, command, &self.env.tag);
        let out = self.batch.shell(&id, command, step.job.timeout_secs).await.map_err(map_call_error)?;
        self.tried_again((&step.job, index), out, judge).await
    }

    /// What is remembered of a pass of `job` on this very tree.
    pub(super) async fn recalled(&self, job: &Job) -> Option<CheckCacheEntry> {
        let (ctx, batch, check) = (self.batch.ctx, self.batch.row.id, &job.name);
        if !job.cacheable {
            return None;
        }
        let key = job.key(ctx, &self.on.tree, &self.batch.row.base_sha, &self.env.identity);
        match ctx.store.gate_cache_get(&key.key()).await {
            Ok(Some(pass)) => {
                tracing::info!(
                    batch, %check, cached = true, duration_ms = 0, worker = %self.batch.worker, env = %self.env.tag,
                    "batch check"
                );
                self.batch.metrics.record_check(true);
                Some(pass)
            }
            Ok(None) => {
                tracing::debug!(batch, %check, "batch check cache miss");
                None
            }
            Err(error) => {
                tracing::warn!(batch, %check, %error, "could not read the gate cache");
                None
            }
        }
    }

    /// Remembers that `job` passed on this very tree, with what it `found` and the `detail` shown beside it.
    pub(super) async fn remember(&self, job: &Job, found: Option<TestCounts>, detail: String) {
        if !job.cacheable {
            return;
        }
        let (ctx, batch, check) = (self.batch.ctx, self.batch.row.id, &job.name);
        let key = job.key(ctx, &self.on.tree, &self.batch.row.base_sha, &self.env.identity);
        if let Err(error) = ctx.store.gate_cache_put(&env::cache_entry(&key, found, detail, now_ms())).await {
            tracing::warn!(batch, %check, %error, "could not store a gate cache entry");
        }
    }

    pub(super) fn log_pass(&self, job: &Job, took: u64) {
        tracing::info!(
            batch = self.batch.row.id, check = %job.name, cached = false, duration_ms = took,
            worker = %self.batch.worker, env = %self.env.tag, "batch check"
        );
    }

    async fn passed(
        &self,
        step: &Step<'_>,
        progress: &mut Progress,
        tried: &Tried,
        took: u64,
    ) -> Result<(), BatchOutcome> {
        let (ctx, job) = (self.batch.ctx, &step.job);
        let Tried { out, note, .. } = tried;
        let found = counts::parse(&out.content);
        if note.is_empty() {
            pace::note(ctx, &job.name, took, out).await;
            chance::passed(ctx, &job.name).await;
            let (identity, info) = (&self.env.identity, self.batch.info.as_ref());
            baseline::note_pass(&mut progress.checks, step.index, &job.command, identity, info);
        }
        let counted = found.map(describe).unwrap_or_default();
        let detail = [counted.as_str(), note].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(". ");
        if step.is_project_test {
            progress.main_test = verdict(&self.on.commit, &self.env.in_verdict(), out, found);
        }
        set(&mut progress.checks, step.index, "pass", detail.clone(), false, Some(took));
        self.log_pass(job, took);
        self.batch.metrics.record_check(false);
        self.remember(job, found, detail).await;
        self.show(progress).await
    }

    /// The check failed. That ends the batch, unless it holds nobody up.
    async fn failed(
        &self,
        step: &Step<'_>,
        progress: &mut Progress,
        tried: &Tried,
        (log, took): (&str, u64),
    ) -> Result<(), BatchOutcome> {
        let why = match &tried.through {
            Some(why) => why.clone(),
            None => self.blamed(step, progress, tried, (log, took)).await?,
        };
        // Nothing remembers it as a pass: the next one may be worse than main.
        progress.answered |= step.is_project_test;
        set(&mut progress.checks, step.index, "pass", why, false, Some(took));
        tracing::info!(
            batch = self.batch.row.id, check = %step.job.name, cached = false, duration_ms = took,
            worker = %self.batch.worker, env = %self.env.tag, "batch check let through"
        );
        self.batch.metrics.record_check(false);
        self.show(progress).await
    }

    /// Shows that the check failed, and finds out who is to blame ([`Site::blame`]).
    async fn blamed(
        &self,
        step: &Step<'_>,
        progress: &mut Progress,
        tried: &Tried,
        (log, took): (&str, u64),
    ) -> Result<String, BatchOutcome> {
        let (ctx, batch) = (self.batch.ctx, self.batch.row.id);
        set(&mut progress.checks, step.index, "fail", log.to_owned(), false, Some(took));
        let _ = ctx.store.gate_batch_checks(batch, &progress.checks).await;
        let _ = ctx.store.gate_batch_timings(batch, &progress.timings).await;
        match self.blame(&self.fault(step, tried, log, false)).await {
            Err(outcome) if self.batch.entries.len() > 1 => {
                Err(parts::parted(outcome, parts::rest(ctx, step.check, &tried.out, &self.on.commit).await))
            }
            blamed => blamed,
        }
    }

    /// The check of `step`, or a `part` of it, that failed with `log`, for [`Site::blame`].
    fn fault<'a>(&self, step: &'a Step<'_>, tried: &'a Tried, log: &str, part: bool) -> Failed<'a> {
        let reason = format!(
            "The check `{}` failed on main merged with {} ({}):\n{log}{}",
            step.job.name,
            self.batch.whose(),
            failure::how_it_ended(&tried.out),
            tried.note
        );
        Failed { job: &step.job, index: step.index, tried, reason, cause: "check", part }
    }
}
