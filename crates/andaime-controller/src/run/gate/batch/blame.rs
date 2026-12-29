//! Whose fault a failure on the combined tree of a batch is: its members', unless main fails the same by itself.

use super::again::Tried;
use super::outcome::{BatchOutcome, ended, infra};
use super::site::Site;
use crate::run::gate::baseline::{BaselineCheck, BaselineVerdict, Doubt};
use crate::run::gate::chance::OnMain;
use crate::run::gate::job::Job;
use crate::run::gate::{GateError, GateWorker, again, baseline, chance, failure, lately};
use crate::run::repo;

/// What to tell of a failure that main has only where the files that failed run by themselves.
const PASSES_WHOLE: &str = "\n\nBy themselves these files fail on main too, in another way. But main passes the whole \
                            check, so what fails here comes with this work.";

/// A command that failed on the combined tree.
pub(super) struct Failed<'a> {
    pub(super) job: &'a Job,
    pub(super) index: usize,
    pub(super) tried: &'a Tried,
    /// What the batch fails with, if it is at fault: how that is told, and what it is called.
    pub(super) reason: String,
    pub(super) cause: &'static str,
    /// Whether only what failed lately ran of it. Then the rest still has to run, unless the batch is at fault.
    pub(super) part: bool,
}

/// Where main is asked: on this worker, at this tree.
struct Main<'a> {
    info: &'a GateWorker,
    tree: String,
}

impl Failed<'_> {
    /// The batch is at fault. `more` is to be known than that it failed.
    fn at_fault(&self, more: &str) -> BatchOutcome {
        let cause = if self.tried.everybodys { chance::EVERYBODYS } else { self.cause };
        BatchOutcome::Failed { step: None, reason: format!("{}{more}", self.reason), cause }
    }

    /// What it comes to where nobody can say what main does: `why`. A command that could not run is nobody's fault.
    fn without_main(&self, why: &str) -> BatchOutcome {
        let Some(fault) = failure::classify_env_failure(&self.job.command, &self.tried.out) else {
            return self.at_fault("");
        };
        BatchOutcome::Infra(GateError::Worker(format!(
            "`{}` could not run in the gate environment ({}), and main could not be checked: {why}",
            self.job.name, fault.detail
        )))
    }
}

impl Site<'_> {
    /// Who a failure on the combined tree is to be blamed on: main, if it fails the same command by
    /// itself, or else the batch. When main fails the same tests as the batch did each
    /// time, nothing holds the batch up; then it says what to note beside the check. Main runs only the files that
    /// failed. Where it fails them in another way than the batch did, it runs all of the check, once.
    pub(super) async fn blame(&self, failed: &Failed<'_>) -> Result<String, BatchOutcome> {
        let Some(info) = self.batch.info.as_ref().filter(|w| w.makes_checkouts()) else {
            return Err(failed.without_main("the worker cannot check main in a checkout of its own"));
        };
        let (ctx, base) = (self.batch.ctx, &self.batch.row.base_sha);
        let tree = ctx.repos.tree(&ctx.settings.project, base).await.map_err(infra)?;
        let main = Main { info, tree };
        let (verdict, cached) = self.main_runs(failed, &main, false).await?;
        self.batch.metrics.record_baseline(cached, matches!(verdict, BaselineVerdict::Failed(_)));
        match verdict {
            BaselineVerdict::Passed => {
                self.main_passes(failed).await;
                Err(failed.at_fault(""))
            }
            BaselineVerdict::Failed(detail) => self.main_fails_too(failed, &main, &detail).await,
            BaselineVerdict::FailedHere(detail) => {
                let reason = baseline::failed_here_reason(&failed.job.name, base, &self.batch.worker, &detail);
                Err(BatchOutcome::Failed { step: None, reason, cause: "worker_fault" })
            }
            BaselineVerdict::Unavailable(why) => Err(failed.without_main(&why)),
        }
    }

    /// What main does with the command that failed, and whether that was known before. Main runs only the files that
    /// failed, or the `whole` check, in another checkout then.
    async fn main_runs(
        &self,
        failed: &Failed<'_>,
        main: &Main<'_>,
        whole: bool,
    ) -> Result<(BaselineVerdict, bool), BatchOutcome> {
        let (ctx, exec, row) = (self.batch.ctx, self.batch.exec, &self.batch.row);
        let Failed { job, index, tried, .. } = failed;
        let end = if whole { "w" } else { "" };
        let request = BaselineCheck {
            worker: &self.batch.worker,
            info: main.info,
            base_commit: &row.base_sha,
            base_tree: &main.tree,
            env: &self.env.identity,
            env_tag: &self.env.tag,
            cache_on: self.env.cache_on,
            doubt: Doubt::about(&job.command, &tried.out, job.timeout_secs),
            is_main: true,
            name: &job.name,
            slot: &job.slot,
            command: &job.command,
            timeout_secs: job.timeout_secs,
            exec_prefix: &format!("{}.base{index}{end}", repo::batch_exec_prefix(row.id)),
            dir: &format!("{}{end}", self.base_dir(*index)),
        };
        let here = (!whole).then_some((&tried.out, self.on.commit.as_str()));
        Box::pin(baseline::check_on_base(ctx, exec, &request, here)).await.map_err(ended)
    }

    /// Main passes what failed here: that is remembered of its tests.
    async fn main_passes(&self, failed: &Failed<'_>) {
        chance::main_passed(self.batch.ctx, &failed.tried.each).await;
        self.caught(failed, None).await;
    }

    /// Remembers in which files the check caught this batch. `theirs` is what main says that fails it as well.
    async fn caught(&self, failed: &Failed<'_>, theirs: Option<&str>) {
        let Failed { job, tried, .. } = failed;
        lately::caught(self.batch.ctx, (&job.name, &job.command), &tried.out, &self.on.commit, theirs).await;
    }

    /// What becomes of a batch whose command fails on main as well, which said `detail`.
    async fn main_fails_too(&self, failed: &Failed<'_>, main: &Main<'_>, detail: &str) -> Result<String, BatchOutcome> {
        let Failed { job, tried, part, .. } = failed;
        let (ctx, tasks) = (self.batch.ctx, self.batch.tasks());
        let as_main = || chance::main_fails_too(ctx, &job.name, &tasks, &tried.out, &tried.each);
        let mut on_main = as_main().await;
        if matches!(on_main, OnMain::Waits) {
            if *part {
                return Ok(String::new());
            }
            if again::files(ctx, &job.command, &tried.out, &self.on.commit).await.is_some() {
                match self.main_runs(failed, main, true).await?.0 {
                    BaselineVerdict::Passed => {
                        self.main_passes(failed).await;
                        return Err(failed.at_fault(PASSES_WHOLE));
                    }
                    BaselineVerdict::Failed(_) => on_main = as_main().await,
                    BaselineVerdict::FailedHere(_) | BaselineVerdict::Unavailable(_) => {}
                }
            }
        }
        match on_main {
            OnMain::LetThrough(note) => Ok(note),
            // Main does not take the blame for these, nor do the other members.
            OnMain::ToRepair(why) => Err(failed.at_fault(&why)),
            OnMain::Own(why) => {
                self.caught(failed, Some(detail)).await;
                Err(failed.at_fault(&why))
            }
            OnMain::Waits => {
                let reason = baseline::red_main_reason(&job.name, &self.batch.row.base_sha, detail);
                Err(BatchOutcome::Failed { step: None, reason, cause: "red_main" })
            }
        }
    }
}
