//! The checkouts of an attempt, proven to hold its merge and nothing else, and the tools that are there.

use super::candidate::Candidate;
use super::site::Attempt;
use super::verdict::text;
use super::{AttemptOutcome, map_call_error};
use crate::run::gate::GateError;
use crate::run::gate::env::{self, Env, PROBE_TIMEOUT_SECS};
use crate::run::{repo, run_paused};
use serde_json::Value;

/// Whether a repo checkout answer proves the checkout is at `commit`'s `tree` and clean.
pub(in crate::run) fn checkout_matches(answer: &Value, commit: &str, tree: &str) -> bool {
    text(answer, "head").as_deref() == Some(commit)
        && text(answer, "tree").as_deref() == Some(tree)
        && answer.get("clean").and_then(Value::as_bool) == Some(true)
}

/// Goes on if `answer` says that the checkout of `whose` holds the merge `on` and nothing else.
fn holds(answer: &Value, on: &Candidate, whose: &str) -> Result<(), AttemptOutcome> {
    if checkout_matches(answer, &on.commit, &on.tree) {
        return Ok(());
    }
    let reason = format!("the {whose} checkout is not the verified merge tree: {answer}");
    Err(AttemptOutcome::Infra(GateError::Worker(reason)))
}

impl Attempt<'_> {
    /// Proves the checkout the checks will run in is the merge commit's tree and is clean, on a worker
    /// that can tell.
    pub(super) async fn prove_checkout(&self, on: &Candidate) -> Result<(), AttemptOutcome> {
        if !self.verifies() || run_paused(self.ctx).await {
            return Ok(());
        }
        self.still_worker().await?;
        self.verify(&self.exec_prefix(), &self.row.checkout_dir, on, (&self.identity().tag(), "gate")).await
    }

    /// Materializes the audit's own checkout at the merge commit and proves it is that commit's tree and
    /// clean. Its exec ids begin with the audit's own `prefix`, so each audit attempt re-materializes
    /// instead of trusting an old directory.
    pub(super) async fn check_out_for_audit(
        &self,
        prefix: &str,
        dir: &str,
        on: &Candidate,
        env_tag: &str,
    ) -> Result<(), AttemptOutcome> {
        let ask = repo::checkout_commit_input(&self.ctx.settings.project, dir, &on.commit);
        let answer = self.repo(format!("{prefix}.checkout"), "checkout_commit", ask).await?;
        holds(&answer, on, "audit")?;
        self.verify(prefix, dir, on, (env_tag, "audit")).await
    }

    /// Has the worker say what is in `dir`. The exec id carries the env tag so a rebooted worker cannot
    /// replay an old proof.
    async fn verify(
        &self,
        prefix: &str,
        dir: &str,
        on: &Candidate,
        (env_tag, whose): (&str, &str),
    ) -> Result<(), AttemptOutcome> {
        let id = format!("{prefix}.verify{}", repo::env_suffix(env_tag));
        let ask = repo::verify_checkout_input(dir, &on.commit, &on.tree);
        let answer = self.repo(id, "verify_checkout", ask).await?;
        holds(&answer, on, whose)
    }

    /// The environment the checks run in. Where a pass is remembered, the worker is asked for its tools; one
    /// that cannot say what it has only costs that memory.
    pub(super) async fn environment(&self) -> Result<Env, AttemptOutcome> {
        let identity = self.identity();
        let probe = env::probe_of(&self.ctx.settings.gate).filter(|_| self.verifies());
        let Some(probe) = probe else { return Ok(Env::of(identity)) };
        self.may_ask().await?;
        let answer = self.shell(&env::probe_step(probe), probe, PROBE_TIMEOUT_SECS).await;
        let unknown = |error: &GateError| {
            tracing::warn!(
                task = %self.task.id, entry = self.entry.id, %error,
                "the toolchain probe failed; the cache is off for this attempt"
            );
        };
        Env::probed(identity, probe, answer, unknown).map_err(map_call_error)
    }
}
