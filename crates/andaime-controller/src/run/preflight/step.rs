//! One check of a preflight: taken from the gate's cache, or run and judged.

use super::judge::{Judged, judge};
use super::on_base::OnBase;
use super::outcome::{Progress, Stop};
use super::site::Site;
use super::told::told;
use super::which::Step;
use crate::run::gate::attempt::{describe, ms_since, set};
use crate::run::gate::counts;
use crate::run::gate::env::{Env, cache_entry};
use crate::run::reads;
use crate::run::repo::{self, MAX_SHELL_SECS, first_line};
use andaime_core::ToolOutput;
use andaime_store::{Preflight, TestCounts, now_ms};
use std::time::{Duration, Instant};

impl Site<'_> {
    /// Runs `step`, whose check is the one at `i`, unless its pass on this very tree is remembered.
    ///
    /// # Errors
    /// The preflight ends here.
    pub(super) async fn run_step(&self, env: &Env, step: &Step, i: usize, progress: &mut Progress) -> Result<(), Stop> {
        if self.time_left().is_none() {
            return Err(progress.out_of_time(i));
        }
        if self.recalled(env, step, i, progress).await {
            return Ok(());
        }
        set(&mut progress.checks, i, "running", String::new(), false, None);
        let Some(left) = self.time_left() else { return Err(progress.out_of_time(i)) };
        let started = Instant::now();
        let ran = self.run_command(env, step, left).await;
        let took = ms_since(started);
        let judged = ran.map(|out| {
            let found = counts::parse(&out.content);
            (judge(&out, found, step.is_done_test), found, out)
        });
        match judged {
            Ok((Judged::Passed, found, _)) => {
                self.passed(env, step, (i, took), found, progress);
                Ok(())
            }
            Ok((Judged::Failed(log), _, out)) => {
                set(&mut progress.checks, i, "fail", log.clone(), false, Some(took));
                self.failed(env, step, (&out, &log), &mut progress.preflight).await
            }
            Ok((Judged::Unknown(why), ..)) | Err(why) => {
                set(&mut progress.checks, i, "queued", first_line(&why), false, Some(took));
                Err(Stop::Unknown(why))
            }
        }
    }

    /// Whether a pass of `step` on this very tree is remembered. Then it goes into `progress` as if it had run.
    async fn recalled(&self, env: &Env, step: &Step, i: usize, progress: &mut Progress) -> bool {
        let task = self.ask.task_id;
        if !step.job.cacheable {
            return false;
        }
        let key = step.job.key(self.ctx, &self.tree, &self.base, &env.identity);
        let entry = match self.ctx.store.gate_cache_get(&key.key()).await {
            Ok(Some(entry)) => entry,
            Ok(None) => return false,
            Err(e) => {
                tracing::warn!(task, slot = %step.job.slot, error = %e, "could not read the gate cache");
                return false;
            }
        };
        set(&mut progress.checks, i, "pass", entry.detail, true, None);
        if step.is_done_test {
            progress.tests = entry.tests;
        }
        self.log_pass(env, step, true, 0);
        true
    }

    fn log_pass(&self, env: &Env, step: &Step, cached: bool, took: u64) {
        tracing::info!(
            task = self.ask.task_id, check = %step.job.name, cached, duration_ms = took,
            worker = %self.ask.worker, env = %env.tag, "finish preflight check"
        );
    }

    /// Has the worker run the command, for no longer than what is `left` of the budget.
    async fn run_command(&self, env: &Env, step: &Step, left: Duration) -> Result<ToolOutput, String> {
        let command = &step.job.command;
        let secs =
            step.job.timeout_secs.min(u32::try_from(left.as_secs()).unwrap_or(u32::MAX)).clamp(1, MAX_SHELL_SECS);
        let id = repo::check_step(step.index, command, &env.tag);
        self.shell(&id, &reads::quick_check(&self.ctx.settings, command, &self.base), secs, left).await
    }

    /// Notes a pass, and keeps it for the gate, which gets it once all of the preflight passed.
    fn passed(
        &self,
        env: &Env,
        step: &Step,
        (i, took): (usize, u64),
        found: Option<TestCounts>,
        progress: &mut Progress,
    ) {
        let detail = found.map(describe).unwrap_or_default();
        set(&mut progress.checks, i, "pass", detail.clone(), false, Some(took));
        if step.is_done_test {
            progress.tests = found;
        }
        self.log_pass(env, step, false, took);
        if step.job.cacheable {
            let key = step.job.key(self.ctx, &self.tree, &self.base, &env.identity);
            progress.writes.push(cache_entry(&key, found, detail, now_ms()));
        }
    }

    /// Finds out whose fault it is that `step` failed. What main fails in the same way does not end the preflight.
    async fn failed(
        &self,
        env: &Env,
        step: &Step,
        (out, log): (&ToolOutput, &str),
        preflight: &mut Preflight,
    ) -> Result<(), Stop> {
        let (sha, name) = (self.ask.sha, &step.job.name);
        // Told before about this very commit: the model says it is not its to repair.
        let told_before = |p: &Preflight| p.head == sha && p.base == self.base && p.on_base.contains(name);
        let on_base = if self.ask.data.preflight.as_ref().is_some_and(told_before) {
            OnBase::Same
        } else if step.is_done_test {
            OnBase::Unknown
        } else {
            self.fails_on_base(env, step, out).await
        };
        if matches!(on_base, OnBase::Same | OnBase::Differs) {
            preflight.on_base.push(name.clone());
        }
        if on_base == OnBase::Same { Ok(()) } else { Err(told(step, on_base, log, (sha, &self.base))) }
    }
}
