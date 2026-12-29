//! Whether a check that failed on the writer's commit fails on the commit of main it started from as well.

use super::link::LinkExec;
use super::site::Site;
use super::which::Step;
use crate::run::gate::baseline::{self, BaselineCheck, BaselineVerdict, Doubt};
use crate::run::gate::env::Env;
use crate::run::gate::{GateExec, GateWorker, again, chance};
use crate::run::known::KnownPasses;
use crate::run::repo;
use andaime_core::ToolOutput;
use std::sync::Arc;

/// What a check that failed on the writer's commit does on the commit of main it started from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OnBase {
    /// It passes there: the failure is the writer's.
    Passed,
    /// Nobody could say, or nobody asked: it counts as the writer's.
    Unknown,
    /// It fails there with the same report.
    Same,
    /// It fails there too, with another report.
    Differs,
}

/// Whether two reports of a failed check say the same: but for numbers (times, line numbers).
fn same_report(a: &str, b: &str) -> bool {
    let plain = |s: &str| s.chars().filter(|c| !c.is_ascii_digit()).collect::<String>();
    plain(a).split_whitespace().eq(plain(b).split_whitespace())
}

impl Site<'_> {
    /// Whether the check of `step`, which failed as `out` says on the commit that is tried, fails on the commit of
    /// main the branch started from as well. The gate answers it with the same code and remembers it, so one
    /// broken main costs one run.
    pub(super) async fn fails_on_base(&self, env: &Env, step: &Step, out: &ToolOutput) -> OnBase {
        let (ctx, task, worker, head) = (self.ctx, self.ask.task_id, self.ask.worker, self.ask.sha);
        let (project, base, job) = (&ctx.settings.project, &self.base, &step.job);
        let base_tree = match ctx.repos.tree(project, base).await {
            Ok(tree) => tree,
            Err(e) => {
                tracing::warn!(task, error = %e, "could not read the tree of the branch's base");
                return OnBase::Unknown;
            }
        };
        let pass = KnownPasses::key(base, &env.tag, job.timeout_secs, &job.command);
        if ctx.known.passes.has(&pass) {
            tracing::info!(task, check = %job.name, "main passed this finish preflight check a moment ago");
            return OnBase::Passed;
        }
        let asked = BaselineCheck {
            worker,
            info: &GateWorker { checkout_commit: true, verify_checkout: true, ..GateWorker::default() },
            base_commit: base,
            base_tree: &base_tree,
            env: &env.identity,
            env_tag: &env.tag,
            cache_on: env.cache_on,
            doubt: Doubt::Environment,
            is_main: false,
            name: &job.name,
            slot: &job.slot,
            command: &job.command,
            timeout_secs: job.timeout_secs,
            exec_prefix: &format!("{}.pf.base{}", self.ask.exec_id, step.index),
            dir: &repo::preflight_dir(project, task, base, &repo::new_ulid()),
        };
        let exec: Arc<dyn GateExec> = Arc::new(LinkExec::new(ctx, self.link, self.ask.caller, worker, self.deadline));
        // Of a part of its tests, main has said nothing of the others.
        let part = again::files(ctx, &job.command, out, head).await.is_some();
        match baseline::check_on_base(ctx, &exec, &asked, Some((out, head))).await {
            Ok((BaselineVerdict::Failed(theirs) | BaselineVerdict::FailedHere(theirs), cached)) => {
                let same = same_report(&baseline::report(out), &theirs) || chance::no_worse(out, &theirs);
                tracing::info!(task, check = %job.name, cached, same, "the finish preflight fails on main too");
                if same { OnBase::Same } else { OnBase::Differs }
            }
            Ok((BaselineVerdict::Passed, _)) => {
                if !part {
                    ctx.known.passes.add(pass);
                }
                OnBase::Passed
            }
            Ok((BaselineVerdict::Unavailable(why), _)) => {
                tracing::info!(task, check = %job.name, %why, "could not run a finish preflight check on main");
                OnBase::Unknown
            }
            Err(_) => {
                tracing::info!(task, check = %job.name, "gave up a finish preflight check on main");
                OnBase::Unknown
            }
        }
    }
}
