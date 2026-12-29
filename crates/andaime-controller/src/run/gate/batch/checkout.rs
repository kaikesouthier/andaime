//! The checkout of a batch, proven to hold every member's work and nothing else, and the tools that are there.

use super::outcome::{BatchOutcome, map_call_error};
use super::site::{Batch, Combined};
use crate::run::gate::GateError;
use crate::run::gate::attempt::checkout_matches;
use crate::run::gate::env::{self, Env, PROBE_TIMEOUT_SECS};
use crate::run::repo;

impl Batch<'_> {
    /// Proves the checkout the checks will run in is the combined tree and is clean, on a worker that can tell.
    pub(super) async fn prove_checkout(&self, on: &Combined) -> Result<(), BatchOutcome> {
        if !self.verifies() {
            return Ok(());
        }
        let step = format!("verify{}", repo::env_suffix(&self.identity().tag()));
        let ask = repo::verify_checkout_input(&self.row.checkout_dir, &on.commit, &on.tree);
        let answer = self.repo(&step, "verify_checkout", ask).await?;
        if checkout_matches(&answer, &on.commit, &on.tree) {
            return Ok(());
        }
        let reason = format!("the batch checkout is not the verified combined tree: {answer}");
        Err(BatchOutcome::Infra(GateError::Worker(reason)))
    }

    /// The environment the checks run in. The worker is asked for its tools on the verified combined checkout, so
    /// every check's cache key binds the exact combined tree.
    pub(super) async fn environment(&self) -> Result<Env, BatchOutcome> {
        let identity = self.identity();
        let probe = env::probe_of(&self.ctx.settings.gate).filter(|_| self.verifies());
        let Some(probe) = probe else { return Ok(Env::of(identity)) };
        self.still_worker().await?;
        let answer = self.shell(&env::probe_step(probe), probe, PROBE_TIMEOUT_SECS).await;
        let unknown = |error: &GateError| {
            tracing::warn!(batch = self.row.id, %error, "the batch toolchain probe failed; cache is off");
        };
        Env::probed(identity, probe, answer, unknown).map_err(map_call_error)
    }
}
