//! The lander's calls on workers: the merges, and the checkouts they are made in.

use super::{LandError, Lander};
use crate::run::gate::settle;
use crate::run::repo::{self, REPO_TIMEOUT, RepoRunError, first_line, new_ulid};
use crate::sandbox::sandboxes;
use andaime_proto::Sandbox;
use serde_json::Value;

/// What a merge on the worker answered.
pub(super) enum Merged {
    /// `commit` is the base when that had the branch already.
    Commit {
        base: String,
        head: String,
        commit: String,
    },
    Conflicts(String),
}

impl Lander {
    /// A fresh folder for a group's merges and checks: a gate checkout, so that it can have a
    /// sandbox and the worker's guarded cleanup.
    pub(super) fn new_dir(&self) -> String {
        format!("gate-batches/{}/research.{}", self.ctx.settings.project, new_ulid())
    }

    /// Has a folder of the lander's removed from its worker.
    pub(super) async fn clean(&self, worker: &str, dir: &str) {
        if let Err(e) = settle::enqueue_dir_clean(&self.ctx, worker, dir).await {
            tracing::warn!(worker, dir, error = %e, "could not queue a research checkout for cleanup");
        }
    }

    /// The sandbox the project's checks run in, in the checkout `dir`: the one the gate would give
    /// them. `None` when the run has none, or the worker is too old for it.
    pub(super) fn sandbox(&self, worker: &str, dir: &str) -> Result<Option<Sandbox>, LandError> {
        let able = || sandboxes(self.link.worker_caps(worker).as_ref());
        let Some(plan) = self.ctx.settings.sandbox.as_ref().filter(|_| able()) else { return Ok(None) };
        plan.gate_sandbox(dir).map_err(|e| LandError::Worker(format!("the checkout {dir} gets no sandbox: {e}")))
    }

    /// A worker for the merges and checks, away from the gate's if there is another.
    pub(super) async fn worker(&self) -> Result<String, LandError> {
        let busy: Vec<String> = self.gate_work().await?.into_iter().filter_map(|w| w.worker).collect();
        let broken = |w: &String| self.link.worker_caps(w).is_some_and(|c| c.sandbox.gate && !c.sandbox.ready);
        let sandboxed = self.ctx.settings.sandbox.is_some();
        let mut online = self.link.online();
        online.retain(|w| !self.ctx.settings.exclude_workers.contains(w) && !(sandboxed && broken(w)));
        let free = online.iter().find(|w| !busy.contains(w)).or(online.first());
        free.cloned().ok_or_else(|| LandError::Worker("no worker is online".into()))
    }

    pub(super) async fn merge(
        &self,
        (worker, dir): (&str, &str),
        branch: &str,
        into: &str,
        step: &str,
        title: &str,
    ) -> Result<Merged, LandError> {
        let project = &self.ctx.settings.project;
        let input = repo::merge_input(project, dir, branch, into, step, title);
        let secs = u32::try_from(REPO_TIMEOUT.as_secs()).unwrap_or(u32::MAX);
        let lander = self.ctx.names.lander();
        let exec = repo::repo_exec(format!("{lander}.{}", new_ulid()), worker, input, secs, &lander);
        let out = match repo::run(self.link.as_ref(), exec, None, &self.ctx.shutdown).await {
            Ok(out) => out,
            // The branch is at fault (it is gone, say), not the worker: the gate deals with it.
            Err(e @ RepoRunError::Output { .. }) if !e.is_worker_fault() => {
                return Ok(Merged::Conflicts(first_line(&e.to_string())));
            }
            Err(e) => return Err(LandError::Worker(first_line(&e.to_string()))),
        };
        let answer = repo::repo_answer("merge", &out).map_err(LandError::Worker)?;
        let conflicts = repo::sync_conflicts(&out.content);
        if !conflicts.is_empty() {
            return Ok(Merged::Conflicts(format!("it conflicts with main in {}", conflicts.join(", "))));
        }
        let field = |key: &str| {
            let value = answer.get(key).and_then(Value::as_str).filter(|v| crate::git::full_sha(v));
            value.map(str::to_owned).ok_or_else(|| LandError::Worker(format!("repo merge answered without `{key}`")))
        };
        Ok(Merged::Commit { base: field("base")?, head: field("head")?, commit: field("commit")? })
    }
}
