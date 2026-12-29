//! Whose fault a step's failure is: the task's, unless the base fails the same by itself or nothing could run.

use super::again::Tried;
use super::{GateStep, Progress};
use crate::run::gate::attempt::notes::{persist_checks, set_step_check};
use crate::run::gate::attempt::site::{Attempt, Site};
use crate::run::gate::attempt::verdict::unreadable_reason;
use crate::run::gate::attempt::{AttemptOutcome, ms_since};
use crate::run::gate::baseline::{BaselineCheck, BaselineVerdict, Doubt};
use crate::run::gate::below::Ground;
use crate::run::gate::chance::OnMain;
use crate::run::gate::failure::EnvFault;
use crate::run::gate::{GateWorker, baseline, below, chance, failure, lately};
use andaime_store::GateCheck;

/// A step that failed, and what is said of it to whoever is to blame.
struct Failure<'a> {
    step: &'a GateStep,
    tried: &'a Tried,
    log: &'a str,
    /// What the task is told that is to blame.
    blamed: String,
    /// What kept the command from running, if something did.
    fault: Option<EnvFault>,
}

impl Failure<'_> {
    /// Sends the task back, unless nobody is to blame.
    fn send_back(&self, checks: &[GateCheck]) -> AttemptOutcome {
        match &self.tried.nobodys {
            Some(why) => AttemptOutcome::Superseded { cause: chance::EVERYBODYS, reason: why.clone() },
            None => self.sent_back(checks, ""),
        }
    }

    /// Sends the task back, with `more` to know than that it failed.
    fn sent_back(&self, checks: &[GateCheck], more: &str) -> AttemptOutcome {
        let cause = if self.step.is_check { "check" } else { "done_test" };
        AttemptOutcome::SentBack { checks: checks.to_vec(), reason: format!("{}{more}", self.blamed), cause }
    }

    /// What it comes to where nobody can say what the base does: `why`. A command that could not run is no fault
    /// of the task.
    fn without_base(&self, checks: &[GateCheck], why: &str) -> AttemptOutcome {
        let Some(fault) = &self.fault else { return self.send_back(checks) };
        let reason = format!(
            "The configured check `{}` could not run in the gate environment ({}){why}",
            self.step.job.name, fault.detail
        );
        AttemptOutcome::Superseded { cause: fault.cause, reason }
    }

    /// What it comes to for a done-test of the task's own, which the base has nothing to say about.
    fn of_done_test(&self, checks: &[GateCheck]) -> AttemptOutcome {
        let (command, out) = (&self.step.job.command, &self.tried.out);
        // The shell, or Python, could not even parse the done-test: no change to the code
        // can make it pass, so the packet is at fault and not the task's work.
        let unreadable = failure::shell_syntax_fault(out).or_else(|| failure::python_syntax_fault(command, out));
        let (reason, cause) = if let Some(line) = unreadable {
            (unreadable_reason(command, &line), "packet_done_test_syntax")
        } else if let Some(fault) = &self.fault {
            let reason = format!(
                "The task's done-test could not run in the gate environment ({}): {}\nCommand: `{command}`\n{}",
                fault.cause, fault.detail, self.log
            );
            (reason, fault.cause)
        } else {
            return self.sent_back(checks, "");
        };
        AttemptOutcome::SentBack { checks: checks.to_vec(), reason, cause }
    }
}

impl Site<'_> {
    /// Shows that `step` failed with `log` after `took` milliseconds, and finds out what that comes to.
    pub(super) async fn failed(
        &self,
        step: &GateStep,
        progress: &mut Progress,
        tried: &Tried,
        (log, took): (&str, u64),
    ) -> Result<(), AttemptOutcome> {
        let Attempt { ctx, row, .. } = &self.attempt;
        set_step_check(&mut progress.checks, step, "fail", log.to_owned(), false, Some(took));
        self.log_run(step, took);
        persist_checks(ctx, row.id, &progress.checks).await?;
        // Otherwise the statistics would have no time for what fails. Best effort.
        let _ = ctx.store.attempt_timings(row.id, &progress.timings).await;
        let blamed = format!(
            "The check `{}` failed on main merged with your branch ({}):\n{log}{}",
            step.job.name,
            failure::how_it_ended(&tried.out),
            tried.note
        );
        let fault = failure::classify_env_failure(&step.job.command, &tried.out);
        let failure = Failure { step, tried, log, blamed, fault };
        if !(step.is_check || step.is_project_test) {
            return Err(failure.of_done_test(&progress.checks));
        }
        let Some(info) = self.attempt.makes_checkouts() else {
            let why = "; the worker cannot run a separate baseline checkout";
            return Err(failure.without_base(&progress.checks, why));
        };
        self.beside_base(&failure, progress, info).await
    }

    /// Has the base run the same, on `info`, for the task to be blamed only for what the base does not fail.
    async fn beside_base(
        &self,
        failure: &Failure<'_>,
        progress: &mut Progress,
        info: &GateWorker,
    ) -> Result<(), AttemptOutcome> {
        let Attempt { ctx, metrics, worker, .. } = &self.attempt;
        let Failure { step, tried, .. } = failure;
        let (name, base) = (&step.job.name, &self.on.base);
        let (verdict, cached) = self.on_base(failure, info).await?;
        metrics.record_baseline(cached, matches!(verdict, BaselineVerdict::Failed(_)));
        match verdict {
            BaselineVerdict::Failed(detail) => self.base_fails_too(failure, progress, &detail).await,
            BaselineVerdict::FailedHere(detail) => {
                let reason = baseline::failed_here_reason(name, base, worker, &detail);
                Err(AttemptOutcome::Superseded { cause: "worker_fault", reason })
            }
            BaselineVerdict::Passed => {
                chance::main_passed(ctx, &tried.each).await;
                lately::caught(ctx, (name, step.whole()), &tried.out, &self.on.commit, None).await;
                Err(failure.send_back(&progress.checks))
            }
            BaselineVerdict::Unavailable(why) => {
                let why = format!(" and the baseline could not be established: {why}");
                Err(failure.without_base(&progress.checks, &why))
            }
        }
    }

    /// What the base does with the step that failed, and whether that was known before.
    async fn on_base(
        &self,
        failure: &Failure<'_>,
        info: &GateWorker,
    ) -> Result<(BaselineVerdict, bool), AttemptOutcome> {
        let Attempt { ctx, exec, task, worker, .. } = &self.attempt;
        let Failure { step, tried, .. } = failure;
        let base = &self.on.base;
        let base_tree = ctx.repos.tree(&ctx.settings.project, base).await;
        let base_tree = base_tree.map_err(|e| AttemptOutcome::Infra(e.into()))?;
        let request = BaselineCheck {
            worker,
            info,
            base_commit: base,
            base_tree: &base_tree,
            env: &self.env.identity,
            env_tag: &self.env.tag,
            cache_on: self.env.cache_on,
            doubt: Doubt::about(step.whole(), &tried.out, step.job.timeout_secs),
            is_main: task.data.builds_on.is_none(),
            name: &step.job.name,
            slot: &step.job.slot,
            command: step.whole(),
            timeout_secs: step.job.timeout_secs,
            exec_prefix: &format!("{}.base{}", self.attempt.exec_prefix(), step.step_index),
            dir: &self.base_dir(step),
        };
        baseline::check_on_base(ctx, exec, &request, Some((&tried.out, &self.on.commit))).await
    }

    /// What becomes of the task whose step fails on the base as well, which said `detail`.
    async fn base_fails_too(
        &self,
        failure: &Failure<'_>,
        progress: &mut Progress,
        detail: &str,
    ) -> Result<(), AttemptOutcome> {
        let Attempt { ctx, task, .. } = &self.attempt;
        let Failure { step, tried, .. } = failure;
        let (name, base) = (&step.job.name, &self.on.base);
        if let Ground::Lower(lower) = below::ground(ctx, task, base).await.map_err(AttemptOutcome::Infra)? {
            let reason = below::fails(name, &lower, detail);
            return Err(AttemptOutcome::Superseded { cause: below::FAILS, reason });
        }
        // What proves the task done has to pass, whatever main does.
        let on_main = if step.is_done_test {
            OnMain::Waits
        } else {
            chance::main_fails_too(ctx, name, &[task.id.as_str()], &tried.out, &tried.each).await
        };
        match on_main {
            OnMain::LetThrough(why) => self.let_through(step, progress, why, ms_since(tried.started)).await,
            OnMain::ToRepair(why) | OnMain::Own(why) => Err(failure.sent_back(&progress.checks, &why)),
            OnMain::Waits => {
                let reason = baseline::red_main_reason(name, base, detail);
                Err(AttemptOutcome::Superseded { cause: "baseline_red_main", reason })
            }
        }
    }
}
