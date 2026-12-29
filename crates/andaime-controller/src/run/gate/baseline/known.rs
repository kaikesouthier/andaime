//! What is known of main before a check is asked of it: what the gate saw pass, and the verdicts it wrote down.

use super::{BaselineCheck, BaselineVerdict, Doubt};
use crate::run::gate::{GateWorker, again, env};
use crate::run::{RunCtx, repo};
use andaime_store::{CheckKey, EnvIdentity, GATE_CACHE_TTL_MS, GateCheck, now_ms};

/// The cache key of a baseline verdict: exact base tree, base commit, slot, command, timeout
/// and environment identity. It uses a `baseline:` slot prefix so it can never collide with a
/// gate check pass.
fn baseline_key(
    run_id: i64,
    project: &str,
    slot: &str,
    base_tree: &str,
    base_commit: &str,
    command: &str,
    timeout_secs: u32,
    env: &EnvIdentity,
) -> andaime_store::CheckKey {
    env::check_key(run_id, project, format!("baseline:{slot}"), base_tree, base_commit, command, timeout_secs, env)
}

/// Whether the run already saw this command pass on this exact base commit, as main's recorded
/// done-test: the gate landed the base with that verdict, or settling ran it. The environments
/// must be the same; without the check cache none is recorded, as when settling reads it.
async fn passed_on_main(ctx: &RunCtx, req: &BaselineCheck<'_>) -> bool {
    if ctx.settings.done_test.as_deref().is_none_or(|cmd| cmd.trim() != req.command.trim()) {
        return false;
    }
    let env = if req.cache_on && req.env.complete() { req.env.digest() } else { String::new() };
    if env.is_empty() && req.doubt != Doubt::Nothing {
        return false;
    }
    match ctx.store.main_test(ctx.run_id).await {
        Ok(test) => test.is_some_and(|t| t.passed && t.commit == req.base_commit && t.env == env),
        Err(e) => {
            tracing::warn!(check = %req.name, error = %e, "could not read main's recorded done-test");
            false
        }
    }
}

/// Notes in the record of a check that it passed at its first try, for [`passed_in_the_gate`]. One
/// that passed otherwise (a second run, tests in repair left out) proves less than that.
pub(in crate::run::gate) fn note_pass(
    checks: &mut [GateCheck],
    index: usize,
    command: &str,
    env: &EnvIdentity,
    info: Option<&GateWorker>,
) {
    let tag = info.and_then(|w| env::pass_tag(command, env, &w.image));
    if let (Some(check), Some(tag)) = (checks.get_mut(index), tag) {
        check.ran = tag;
    }
}

/// Whether the gate saw this very command pass on exactly these files within a day, on a machine of
/// the same kind.
async fn passed_in_the_gate(ctx: &RunCtx, req: &BaselineCheck<'_>) -> bool {
    let Some(tag) = env::pass_tag(req.command, req.env, &req.info.image) else { return false };
    let since = now_ms().saturating_sub(GATE_CACHE_TTL_MS);
    ctx.store.passed_in_the_gate(ctx.run_id, req.base_tree, &tag, since).await.unwrap_or_else(|e| {
        tracing::warn!(check = %req.name, error = %e, "could not read what the gate saw pass");
        false
    })
}

/// Whether main's tree passed this check before, on whatever worker.
pub(super) async fn passed_before(ctx: &RunCtx, req: &BaselineCheck<'_>) -> bool {
    let cached = ctx.store.passed_somewhere(ctx.run_id, req.base_tree, req.command).await.unwrap_or_else(|e| {
        tracing::warn!(check = %req.name, error = %e, "could not read whether main passed a check before");
        false
    });
    cached || passed_in_the_gate(ctx, req).await
}

/// Whether main passes the check for all that is known. What looks like the machine's fault is asked of this machine.
pub(super) async fn green(ctx: &RunCtx, req: &BaselineCheck<'_>) -> bool {
    match req.doubt {
        Doubt::Nothing => passed_on_main(ctx, req).await || passed_in_the_gate(ctx, req).await,
        Doubt::Environment => passed_on_main(ctx, req).await,
        Doubt::Time => false,
    }
}

/// The verdicts on main that are written down, each under its exact key.
pub(super) struct Book<'a> {
    ctx: &'a RunCtx,
    req: &'a BaselineCheck<'a>,
    /// What main is asked: the check, or a part of its tests.
    command: String,
    /// Under which its answer is written down, if it is.
    key: Option<CheckKey>,
    /// The key of all of the check, where main is asked for a part of it.
    whole: Option<CheckKey>,
}

impl<'a> Book<'a> {
    /// `only`: the test files main is asked for, none for all of the check.
    pub(super) fn of(ctx: &'a RunCtx, req: &'a BaselineCheck<'a>, only: &[String]) -> Self {
        let key_of = |command: &str| {
            (req.cache_on && req.env.complete()).then(|| {
                baseline_key(
                    ctx.run_id,
                    &ctx.settings.project,
                    req.slot,
                    req.base_tree,
                    req.base_commit,
                    command,
                    req.timeout_secs,
                    req.env,
                )
            })
        };
        let command = again::told(req.command, only);
        let whole = if only.is_empty() { None } else { key_of(req.command) };
        Self { ctx, req, key: key_of(&command), command, whole }
    }

    /// What is written down of main. What it did with all of the check answers for each part of it.
    pub(super) async fn read(&self) -> Option<BaselineVerdict> {
        let (ctx, req) = (self.ctx, self.req);
        for key in self.whole.iter().chain(&self.key) {
            let verdict = match ctx.store.gate_baseline_get(&key.key()).await {
                Ok(Some((true, _))) if req.doubt != Doubt::Time => BaselineVerdict::Passed,
                // It passed elsewhere since: ask this worker again.
                Ok(Some((false, _))) if passed_before(ctx, req).await => continue,
                Ok(Some((false, detail))) => BaselineVerdict::Failed(detail),
                Ok(Some((true, _)) | None) => continue,
                Err(e) => {
                    tracing::warn!(check = %req.name, error = %e, "could not read the baseline cache");
                    continue;
                }
            };
            tracing::info!(check = %req.name, base = %repo::short_commit(req.base_commit), cached = true, "gate baseline check");
            return Some(verdict);
        }
        None
    }

    /// Writes down what main answered, if that holds for whoever asks next.
    pub(super) async fn write(&self, verdict: &BaselineVerdict) {
        let Some(key) = &self.key else { return };
        let req = self.req;
        let (passed, detail) = match verdict {
            BaselineVerdict::Passed => (true, ""),
            // Perhaps only here, and only now: the next one who asks may be on another worker.
            BaselineVerdict::Failed(_) if req.doubt == Doubt::Time => return,
            BaselineVerdict::Failed(detail) => (false, detail.as_str()),
            BaselineVerdict::FailedHere(_) | BaselineVerdict::Unavailable(_) => return,
        };
        let created = now_ms();
        let written = self
            .ctx
            .store
            .gate_baseline_put(
                &key.key(),
                &self.ctx.settings.project,
                self.ctx.run_id,
                &key.slot,
                req.base_tree,
                &self.command,
                req.timeout_secs,
                req.env,
                passed,
                detail,
                created,
                created.saturating_add(GATE_CACHE_TTL_MS),
            )
            .await;
        if let Err(e) = written {
            tracing::warn!(check = %req.name, error = %e, "could not store a baseline cache entry");
        }
    }
}
