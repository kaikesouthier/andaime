//! The gate's calls through the hub: each in the checkout's own sandbox, and never answered twice.

mod send;

use super::{CleanOutcome, ExecCall, GateError, GateExec, GateWorker, crowded, final_clean_answer, pressure, strained};
use crate::hub::{Hub, HubEvent, LiveWorker};
use crate::run::gate::sealed::closed;
use crate::run::{RunCtx, RunSettings, repo};
use crate::sandbox::{SandboxPlan, cannot_sandbox, sandboxes};
use andaime_core::ToolOutput;
use andaime_proto::Sandbox;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// What may be called in a sealed checkout. Everything else is refused: `repo` runs as the worker itself,
/// and the web's tools are there for a network.
const SEALED_TOOLS: [&str; 6] = ["shell", "read", "grep", "glob", "list", "look"];

/// [`GateExec`] over the worker hub.
///
/// With sandboxes on, everything the gate runs in a checkout (checks, done-tests, the audit's
/// reads) runs in that checkout's sandbox, on every worker that can do so: there it finds the
/// tools the repository declares, and the code under test finds nothing of the worker's. Older
/// workers run it as before.
pub struct HubExec {
    hub: Arc<Hub>,
    sandbox: Option<SandboxPlan>,
    /// The run whose gate it is, and what holds for its calls.
    run: Option<(i64, Arc<RunSettings>)>,
    /// The checkouts that were sealed. What an agent left there never runs with a network.
    sealed: Mutex<HashSet<String>>,
}

impl HubExec {
    /// The gate's calls, all as the worker.
    #[must_use]
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub, sandbox: None, run: None, sealed: Mutex::default() }
    }

    /// The gate's calls of `ctx`'s run, in sandboxes if the run has them.
    #[must_use]
    pub fn of_run(ctx: &RunCtx) -> Self {
        Self {
            hub: Arc::clone(&ctx.hub),
            sandbox: ctx.settings.sandbox.clone(),
            run: Some((ctx.run_id, Arc::clone(&ctx.settings))),
            sealed: Mutex::default(),
        }
    }

    #[cfg(test)]
    pub(in crate::run::gate) fn sandboxing(hub: Arc<Hub>, plan: SandboxPlan) -> Self {
        Self { hub, sandbox: Some(plan), run: None, sealed: Mutex::default() }
    }

    /// Whether `w` can host the gate now: connected, not draining, with the repo tool, and, when
    /// it is to run the checks in sandboxes, with sandboxes that are ready for gate checkouts.
    fn hosts(&self, w: &LiveWorker) -> bool {
        crate::run::gate::gate_capable(w, self.sandbox.is_some())
    }

    /// Whether `worker` can still take the gate's work now.
    fn can_host(&self, worker: &str) -> bool {
        self.hub.live_workers().iter().any(|w| w.id == worker && self.hosts(w))
    }

    /// Whether finished tasks can be cleared away from `w` now. That uses only the worker's `repo`
    /// tool, so one whose sandboxes are not ready still has its finished checkouts cleared away,
    /// and a draining or quarantined worker whose disk is full is cleaned so it can come back.
    /// A short disk does not stop cleanup: `hosts` excludes it, `tidies` allows it.
    fn tidies(&self, w: &LiveWorker) -> bool {
        let repo = w.capabilities.tools.iter().any(|t| t == "repo");
        if !repo {
            return false;
        }
        // A worker whose faults are being looked into keeps its folders, except a disk-full one
        // that has to give back room before it can come back.
        if self.hub.cached_quarantined(&w.id) {
            return w.short_of_disk();
        }
        !w.draining || w.capabilities.task_cleanup_draining
    }

    /// The sandbox a call of `tool` in `cwd` carries. The repo tool works on the checkout from
    /// outside, so it has none. A call that needs a checkout's sandbox never falls back to the
    /// worker itself: there the tools the repository declares are not brought.
    fn sandbox_of(&self, worker: &str, tool: &str, cwd: Option<&str>) -> Result<Option<Sandbox>, GateError> {
        let (Some(plan), Some(dir)) = (&self.sandbox, cwd) else { return Ok(None) };
        if tool == "repo" {
            return Ok(None);
        }
        let sandbox = plan
            .gate_sandbox(dir)
            .map_err(|e| GateError::Worker(format!("the checkout {dir} gets no sandbox: {e}")))?;
        if sandbox.is_some() {
            let live = self.hub.live_workers();
            if let Some(w) = live.iter().find(|w| w.id == worker)
                && !sandboxes(Some(&w.capabilities))
            {
                return Err(GateError::Worker(cannot_sandbox(worker, &w.capabilities.sandbox)));
            }
        }
        Ok(sandbox)
    }

    /// The sealed sandbox of a call. Where the gate's own calls would run as the worker, this is an error.
    fn seal(&self, worker: &str, tool: &str, cwd: Option<&str>) -> Result<Sandbox, GateError> {
        let no = |why: String| GateError::Worker(format!("`{tool}` was not run, for it cannot be sealed: {why}"));
        let plan = self.sandbox.as_ref().ok_or_else(|| no("this project has no sandboxes".into()))?;
        if !SEALED_TOOLS.contains(&tool) {
            return Err(no("it does not run in a sandbox".into()));
        }
        let dir = cwd.ok_or_else(|| no("it names no checkout".into()))?;
        // One that is not connected may come back as anything.
        let live = self.hub.live_workers();
        let Some(live) = live.iter().find(|w| w.id == worker) else {
            return Err(GateError::WorkerGone(format!("the gate worker {worker} cannot host the gate now")));
        };
        if !live.capabilities.sandbox.ready || !live.capabilities.sandbox.gate {
            return Err(no(format!("{worker} has no sandboxes for checkouts now")));
        }
        if !live.capabilities.sandbox.sealed {
            return Err(no(format!("{worker} is too old to seal a checkout; update it")));
        }
        let sandbox = plan.sealed_sandbox(dir).map_err(|e| no(e.to_string()))?;
        sandbox.ok_or_else(|| no(format!("{dir} is no checkout for trying something out")))
    }

    /// The checkout that `call` works in, if it was sealed before. It may still be thrown away.
    fn was_sealed<'c>(&self, call: &'c ExecCall) -> Option<&'c str> {
        let named = |key: &str| call.input.get(key).and_then(Value::as_str).filter(|_| call.tool == "repo");
        let dir = named("dir").filter(|_| named("action") != Some("clean_gate"));
        let sealed = self.sealed_dirs();
        [call.cwd.as_deref(), dir].into_iter().flatten().find(|dir| sealed.contains(*dir))
    }

    fn sealed_dirs(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.sealed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives up an exec of a worker that can no longer host the gate, so its round can move to
    /// another worker at once instead of waiting for the drain or the timeout.
    async fn leave(&self, exec_id: &str, worker: &str) -> Result<ToolOutput, GateError> {
        let why = format!("the gate worker {worker} cannot host the gate now");
        self.hub.abandon_exec(exec_id, &why).await?;
        Err(GateError::WorkerGone(why))
    }
}

#[async_trait]
impl GateExec for HubExec {
    fn workers(&self) -> Vec<String> {
        self.hub.live_workers().iter().filter(|w| self.hosts(w)).map(|w| w.id.clone()).collect()
    }

    fn tidied(&self) -> Vec<String> {
        self.hub.live_workers().iter().filter(|w| self.tidies(w)).map(|w| w.id.clone()).collect()
    }

    fn keep(&self, worker: &str) -> Option<Arc<()>> {
        Some(self.hub.keep(worker))
    }

    fn away(&self, worker: &str) -> bool {
        self.hub.away(worker)
    }

    fn worker_info(&self, worker: &str) -> Option<GateWorker> {
        let w = self.hub.live_workers().into_iter().find(|w| w.id == worker)?;
        let short_of_disk = w.short_of_disk();
        let look = self.sandbox.is_some()
            && sandboxes(Some(&w.capabilities))
            && w.capabilities.tools.iter().any(|t| t == "look");
        Some(GateWorker {
            leaves: self.hub.leaves(worker),
            id: w.id,
            boot_id: w.capabilities.boot_id,
            os: w.capabilities.os,
            arch: w.capabilities.arch,
            shell_env_digest: w.capabilities.shell_env_digest,
            image: w.capabilities.sandbox.image,
            cpus: w.capabilities.cpus,
            memory_mb: w.capabilities.memory_mb,
            slots: w.capabilities.slots,
            running: w.load.running,
            labels: w.capabilities.labels,
            checkout_commit: w.capabilities.checkout_commit,
            verify_checkout: w.capabilities.verify_checkout,
            gate_cleanup: w.capabilities.gate_cleanup,
            task_cleanup: w.capabilities.task_cleanup,
            look,
            pressure: pressure(w.load.load_avg_1m, w.capabilities.cpus),
            strained: strained(w.load.load_avg_1m, w.capabilities.cpus)
                || crowded(w.load.memory_used_mb, w.capabilities.memory_mb),
            short_of_disk,
        })
    }

    fn changes(&self) -> Option<broadcast::Receiver<HubEvent>> {
        Some(self.hub.subscribe())
    }

    fn supports_cleanup(&self, worker: &str) -> bool {
        self.hub.live_workers().iter().any(|w| w.id == worker && w.capabilities.gate_cleanup)
    }

    async fn clean_dir(
        &self,
        worker: &str,
        dir: &str,
        min_age_secs: u32,
        cancel: &CancellationToken,
    ) -> Result<CleanOutcome, GateError> {
        match self.worker_info(worker) {
            Some(info) if info.gate_cleanup => {}
            Some(_) => return Ok(CleanOutcome::Unsupported),
            None => {
                return Err(GateError::WorkerGone(format!("the gate worker {worker} cannot host the gate now")));
            }
        }
        let call = ExecCall {
            worker: worker.to_owned(),
            id: format!("gate.clean.{}", repo::new_ulid()),
            tool: "repo".into(),
            input: repo::clean_gate_input(dir, min_age_secs),
            cwd: None,
            // A busy disk takes minutes for a folder full of packages.
            timeout: Duration::from_secs(300),
        };
        let out = self.exec(call, cancel).await?;
        if out.is_error {
            return final_clean_answer(&out.content)
                .ok_or_else(|| GateError::Worker(format!("repo clean_gate: {}", repo::first_line(&out.content))));
        }
        let answer = repo::repo_answer("clean_gate", &out).map_err(GateError::Worker)?;
        let existed = answer.get("existed").and_then(Value::as_bool).unwrap_or(false);
        let cleaned = answer.get("cleaned").and_then(Value::as_bool).unwrap_or(false);
        if cleaned || !existed {
            self.sealed_dirs().remove(dir);
        }
        if cleaned {
            Ok(CleanOutcome::Cleaned)
        } else if !existed {
            Ok(CleanOutcome::Missing)
        } else {
            Err(GateError::Worker(format!("repo clean_gate answered {answer}")))
        }
    }

    fn sandboxed(&self, worker: &str, dir: &str) -> bool {
        matches!(self.sandbox_of(worker, "shell", Some(dir)), Ok(Some(_)))
    }

    async fn abandon_prefix(&self, worker: &str, prefix: &str, reason: &str) -> Result<usize, GateError> {
        let rows = self.hub.open_gate_execs(worker, prefix).await?;
        let mut count = 0;
        for row in rows {
            self.hub.abandon_exec(&row.id, reason).await?;
            count += 1;
        }
        Ok(count)
    }

    async fn asked_before(&self, call: &ExecCall) -> Option<serde_json::Value> {
        self.hub.asked_before(&call.id, (&call.worker, &call.tool, call.cwd.as_deref())).await
    }

    async fn exec(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        self.send(call, false, cancel).await
    }

    async fn exec_sealed(&self, call: ExecCall, cancel: &CancellationToken) -> Result<ToolOutput, GateError> {
        self.send(closed(call), true, cancel).await
    }

    fn seals(&self, worker: &str, dir: &str) -> bool {
        self.seal(worker, "shell", Some(dir)).is_ok()
    }

    async fn cancel_exec(&self, exec_id: &str) {
        match self.hub.cancel_exec(exec_id).await {
            Ok(_) => {}
            Err(e) => tracing::warn!(exec = %exec_id, error = %e, "could not cancel a gate exec"),
        }
    }
}
