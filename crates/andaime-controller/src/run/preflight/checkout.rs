//! The checkout a preflight runs in, proven to hold the pushed commit, and the tools that are there.

use super::site::Site;
use crate::run::gate::env::{self, Env, PROBE_TIMEOUT_SECS, env_from_caps};
use crate::run::repo;

impl Site<'_> {
    /// Materializes the commit in a directory of its own, and proves that it is that commit's tree and clean.
    pub(super) async fn check_out(&self) -> Result<(), String> {
        let (project, sha) = (&self.ctx.settings.project, self.ask.sha);
        let input = repo::checkout_commit_input(project, &self.dir, sha);
        self.repo(("checkout", "checkout_commit"), input, ("checkout", "the committed head")).await?;
        let input = repo::verify_checkout_input(&self.dir, sha, &self.tree);
        self.repo(("verify", "verify_checkout"), input, ("verification", "clean at the committed head")).await
    }

    /// The environment the checks run in. Where a pass is remembered, the worker is asked for its tools; one
    /// that cannot say what it has only costs that memory.
    pub(super) async fn environment(&self) -> Result<Env, String> {
        let task = self.ask.task_id;
        let mut identity = env_from_caps(&self.ctx.settings.project, self.ask.worker, &self.caps);
        if let Some(probe) = env::probe_of(&self.ctx.settings.gate) {
            let left = self.in_time()?;
            let secs = u32::try_from(left.as_secs()).unwrap_or(u32::MAX).clamp(1, PROBE_TIMEOUT_SECS);
            match self
                .shell(&env::probe_step(probe), probe, secs, left)
                .await
                .map(|out| env::toolchain_digest(probe, &out))
            {
                Ok(Some(digest)) => identity.toolchain_digest = digest,
                Ok(None) => {
                    tracing::info!(task, "the toolchain probe failed; the cache is off for this preflight");
                }
                Err(why) => {
                    tracing::warn!(
                        task, error = %why, "the toolchain probe could not run; the cache is off for this preflight"
                    );
                }
            }
        }
        Ok(Env::of(identity))
    }
}
