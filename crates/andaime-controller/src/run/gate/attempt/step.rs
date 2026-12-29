//! One step of the checks: taken from the cache, run, and judged beside main.

mod again;
mod blame;

use super::merge::broken_check_is_lost_checkout;
use super::notes::{persist_checks, set_step_check};
use super::site::{Attempt, Site};
use super::verdict::{describe, judge, judge_done_test, remembered_verdict, verdict};
use super::{AttemptOutcome, Ran, map_call_error, ms_since};
use crate::run::gate::job::Job;
use crate::run::gate::{GateError, baseline, chance, counts, env};
use crate::run::{RunEvent, pace, repo};
use again::Tried;
use andaime_core::ToolOutput;
use andaime_store::{
    AttemptTimings, CheckCacheEntry, CheckKey, GateCheck, MainTest, PreflightState, TestCounts, now_ms,
};
use std::time::Instant;

/// One job of the attempt's check/audit run: a configured check or the task's done-test.
/// `check_index`/`step_index` keep the legacy check order, positions and exec-id step numbers:
/// running the task done-test first changes only execution order, never what is verified.
pub(super) struct GateStep {
    pub(super) job: Job,
    /// This step is a configured project check.
    pub(super) is_check: bool,
    /// This step's result is the task's done-test result.
    pub(super) is_done_test: bool,
    /// This step runs the project's done-test command, so its output is main's verdict too: the
    /// same command never runs twice on the same tree.
    pub(super) is_project_test: bool,
    /// Index into the checks vector that displays this step.
    pub(super) check_index: usize,
    /// The matching `done-test` display entry when a configured check doubles as the task
    /// done-test (deduplicated command).
    pub(super) done_check_index: Option<usize>,
    /// Exec-id step index (`check<step_index>-...`): configured index or `checks.len()`.
    pub(super) step_index: usize,
    /// Only what failed lately of a check that the group runs in full ([`lately`](crate::run::gate::lately)).
    /// Nothing but the change's own fault ends the attempt here. The command of the whole check, for a second run
    /// takes the files that failed.
    pub(super) sieve: Option<String>,
}

/// What came of the checks so far.
pub(super) struct Progress {
    pub(super) checks: Vec<GateCheck>,
    /// What the task's done-test counted.
    pub(super) tests: Option<TestCounts>,
    /// What the project's done-test counted.
    pub(super) sample: Option<TestCounts>,
    /// Main's verdict on the merge, from the project's done-test or a step that runs the same command.
    pub(super) main_test: Option<MainTest>,
    pub(super) timings: AttemptTimings,
}

impl GateStep {
    /// The command of the whole check, of which this step may run a part.
    fn whole(&self) -> &str {
        self.sieve.as_ref().unwrap_or(&self.job.command)
    }

    /// Whether it is one of the `slow` checks, which take minutes.
    pub(super) fn takes_minutes(&self, slow: &[String]) -> bool {
        self.is_check && slow.contains(&self.job.name)
    }

    fn judge(&self, out: &ToolOutput) -> (Ran, Option<TestCounts>) {
        let found = counts::parse(&out.content);
        (if self.is_done_test { judge_done_test(out, found) } else { judge(out) }, found)
    }
}

impl Site<'_> {
    /// Runs one check or task done-test step on the exact merged tree: cache lookup, guarded shell
    /// exec, test-count verdict, cache store and failure attribution (environment fault, baseline
    /// red main or task failure). A passed step that is also the project's done-test leaves main's
    /// verdict in `progress`.
    ///
    /// # Errors
    /// The attempt stops here.
    pub(super) async fn run_step(&self, step: &GateStep, progress: &mut Progress) -> Result<(), AttemptOutcome> {
        self.goes_on().await?;
        if self.recalled(step, progress).await? {
            return Ok(());
        }
        let ctx = self.attempt.ctx;
        set_step_check(&mut progress.checks, step, "running", String::new(), false, None);
        persist_checks(ctx, self.attempt.row.id, &progress.checks).await?;
        ctx.emit(RunEvent::Gate);
        let Job { command, timeout_secs, .. } = &step.job;
        let id = repo::check_step(step.step_index, command, &self.env.tag);
        let started = Instant::now();
        let out = self.attempt.shell(&id, command, *timeout_secs).await.map_err(map_call_error)?;
        let tried = self.tried_again(step, Tried::of(step, out, started)).await?;
        let took = ms_since(started);
        progress.timings.checks_ms = progress.timings.checks_ms.saturating_add(took);
        if let Some(why) = tried.through {
            return self.let_through(step, progress, why, took).await;
        }
        if step.is_done_test {
            progress.tests = tried.counts;
        }
        match &tried.ran {
            Ran::Passed => self.passed(step, progress, &tried, took).await,
            Ran::Failed(log) => self.failed(step, progress, &tried, (log, took)).await,
            Ran::Broken(why) => {
                let reason = format!("the check `{}` could not run: {why}", step.job.name);
                Err(if broken_check_is_lost_checkout(why) {
                    AttemptOutcome::Superseded { cause: "worker_lost_checkout", reason }
                } else {
                    AttemptOutcome::Infra(GateError::Worker(reason))
                })
            }
        }
    }

    /// The cache keys to try for one step: the exact merged tree + base key, then (when preflight
    /// verified the very same tree under the branch's merge base and main has since moved) the
    /// preflight key. Reuse stays bound to the exact tree, command, timeout and environment; a
    /// moved main with a different merged tree still misses safely.
    fn cache_keys(&self, job: &Job) -> Vec<CheckKey> {
        let Attempt { ctx, task, .. } = &self.attempt;
        let (tree, base) = (&self.on.tree, &self.on.base);
        let mut keys = vec![job.key(ctx, tree, base, &self.env.identity)];
        if let Some(pre) = &task.data.preflight
            && pre.state == PreflightState::Passed
            && pre.tree == *tree
            && !pre.base.is_empty()
            && pre.base != *base
        {
            let key = job.key(ctx, &pre.tree, &pre.base, &self.env.identity);
            if keys.first().is_none_or(|k| k.key() != key.key()) {
                keys.push(key);
            }
        }
        keys
    }

    /// Whether a pass of `step` on this very tree is remembered. Then it goes into `progress` as if it had run.
    async fn recalled(&self, step: &GateStep, progress: &mut Progress) -> Result<bool, AttemptOutcome> {
        let Attempt { ctx, task, row, worker, .. } = &self.attempt;
        if !step.job.cacheable {
            return Ok(false);
        }
        for key in self.cache_keys(&step.job) {
            let found = match ctx.store.gate_cache_get(&key.key()).await {
                Ok(Some(found)) => found,
                Ok(None) => continue,
                Err(e) => {
                    self.cache_unread(&step.job, &e);
                    continue;
                }
            };
            set_step_check(&mut progress.checks, step, "pass", found.detail, true, None);
            if step.is_done_test {
                progress.tests = found.tests;
            }
            if step.is_project_test {
                progress.main_test = remembered_verdict(&self.on.commit, &self.env.in_verdict(), found.tests);
            }
            self.attempt.metrics.record_check(true);
            tracing::info!(
                task = %task.id, entry = row.id, check = %step.job.name, shard = "", cached = true,
                duration_ms = 0, worker = %worker, env = %self.env.tag, "gate check"
            );
            persist_checks(ctx, row.id, &progress.checks).await?;
            ctx.emit(RunEvent::Gate);
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn cache_unread(&self, job: &Job, error: &andaime_store::StoreError) {
        tracing::warn!(
            task = %self.attempt.task.id, entry = self.attempt.row.id, slot = %job.slot, %error,
            "could not read the gate cache"
        );
    }

    /// Remembers that `job` passed on this very tree, with what it `found` and the `detail` shown beside it.
    pub(super) async fn remember(&self, job: &Job, found: Option<TestCounts>, detail: String) {
        let Attempt { ctx, task, .. } = &self.attempt;
        let key = job.key(ctx, &self.on.tree, &self.on.base, &self.env.identity);
        let entry: CheckCacheEntry = env::cache_entry(&key, found, detail, now_ms());
        if let Err(e) = ctx.store.gate_cache_put(&entry).await {
            tracing::warn!(task = %task.id, slot = %job.slot, error = %e, "could not store a gate cache entry");
        } else {
            tracing::debug!(task = %task.id, slot = %job.slot, "gate cache put");
        }
    }

    fn log_run(&self, step: &GateStep, took: u64) {
        let Attempt { task, row, worker, .. } = &self.attempt;
        tracing::info!(
            task = %task.id, entry = row.id, check = %step.job.name, cached = false,
            duration_ms = took, worker = %worker, env = %self.env.tag, "gate check"
        );
    }

    async fn passed(
        &self,
        step: &GateStep,
        progress: &mut Progress,
        tried: &Tried,
        took: u64,
    ) -> Result<(), AttemptOutcome> {
        let Attempt { ctx, info, .. } = &self.attempt;
        let Tried { out, counts, note, .. } = tried;
        if step.is_project_test {
            progress.main_test = verdict(&self.on.commit, &self.env.in_verdict(), out, *counts);
        }
        if step.is_check && step.sieve.is_none() && note.is_empty() {
            pace::note(ctx, &step.job.name, took, out).await;
            chance::passed(ctx, &step.job.name).await;
            let (command, identity) = (&step.job.command, &self.env.identity);
            baseline::note_pass(&mut progress.checks, step.check_index, command, identity, info.as_ref());
        }
        let counted = counts.map(describe).unwrap_or_default();
        let detail = [counted.as_str(), note].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(". ");
        set_step_check(&mut progress.checks, step, "pass", detail.clone(), false, Some(took));
        self.log_run(step, took);
        self.attempt.metrics.record_check(false);
        if step.job.cacheable {
            self.remember(&step.job, *counts, detail).await;
        }
        persist_checks(ctx, self.attempt.row.id, &progress.checks).await
    }

    /// The step failed, and that holds nobody up: `why`. Nothing remembers it as a pass, for the next one may
    /// be worse than main.
    async fn let_through(
        &self,
        step: &GateStep,
        progress: &mut Progress,
        why: String,
        took: u64,
    ) -> Result<(), AttemptOutcome> {
        let Attempt { ctx, task, row, worker, .. } = &self.attempt;
        set_step_check(&mut progress.checks, step, "pass", why, false, Some(took));
        tracing::info!(
            task = %task.id, entry = row.id, check = %step.job.name, cached = false, duration_ms = took,
            worker = %worker, "gate check let through"
        );
        self.attempt.metrics.record_check(false);
        persist_checks(ctx, row.id, &progress.checks).await
    }
}
