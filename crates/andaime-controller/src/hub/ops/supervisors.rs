//! The runs at work, as the hub knows them, and their agents that leave a worker.

use super::WorkerOpError;
use crate::hub::Hub;
use crate::run::supervisor::{Evacuation, Supervisor, SupervisorError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{MutexGuard, PoisonError};

impl Hub {
    /// Makes a run's supervisor known, so its agents on a worker are moved and carried on with
    /// those of the others, and count as that worker's load.
    pub fn attach_supervisor(&self, supervisor: Supervisor) {
        self.attached().insert(supervisor.run_id(), supervisor);
    }

    /// Forgets the supervisor of a run that ended.
    pub fn detach_supervisor(&self, run_id: i64) {
        self.attached().remove(&run_id);
    }

    /// The runs place their agents one after another: all of them hear of a worker at once, and
    /// each would otherwise move its idle agents to the same empty one. A run scaling its pool
    /// holds it from the worker-room snapshot through creating the extras, so no other run takes
    /// that room in between.
    pub(crate) async fn placing(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.placing.lock().await
    }

    /// The runs' pools grow one after another, each until its new agents are placed: the model's
    /// streams and the workers' room are one for all of them, and what is left is what the agents of
    /// every run leave. Taken before [`placing`](Self::placing), never while holding it.
    pub(crate) async fn scaling(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.scaling.lock().await
    }

    /// The supervisor of every run at work.
    #[must_use]
    pub fn supervisors(&self) -> Vec<Supervisor> {
        self.attached().values().cloned().collect()
    }

    /// The runs at work now.
    #[must_use]
    pub fn runs_at_work(&self) -> Vec<i64> {
        self.attached().keys().copied().collect()
    }

    fn attached(&self) -> MutexGuard<'_, BTreeMap<i64, Supervisor>> {
        self.supervisors.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets the agents of every run go on that were held because no other worker could take them
    /// from `worker`, or because a worker's disk was full or quarantined, now that a worker is up.
    pub(crate) async fn resume_evacuated(&self, worker: &str) {
        for supervisor in self.supervisors() {
            if let Err(e) = supervisor.resume_evacuation_paused(worker).await {
                tracing::warn!(%worker, run = supervisor.run_id(), error = %e, "could not resume evacuation-paused agents");
            }
            if let Err(e) = supervisor.resume_waiting_for_worker(worker).await {
                tracing::warn!(%worker, run = supervisor.run_id(), error = %e, "could not resume waiting agents");
            }
        }
    }

    /// Moves the agents off a worker the owner just drained, in the background: their next calls
    /// would wait there until it takes work again. With no other worker to go to they do wait.
    pub(crate) fn free_drained(self: &std::sync::Arc<Self>, worker: &str) {
        if !self.live_workers().iter().any(|w| w.id != worker && !w.draining && !w.short_of_disk()) {
            return;
        }
        let (hub, worker) = (std::sync::Arc::clone(self), worker.to_owned());
        tokio::spawn(async move {
            match hub.evacuate(&worker).await {
                Ok(summary) => tracing::info!(worker, summary, "a drained worker's agents go on elsewhere"),
                Err(error) => tracing::warn!(worker, %error, "a drained worker's agents could not all be moved"),
            }
        });
    }

    /// Moves the agents of every run at work off `worker`. One run that cannot does not keep the
    /// others' agents there, but the worker is not free then.
    pub(crate) async fn evacuate(&self, worker: &str) -> Result<String, WorkerOpError> {
        self.evacuate_all_but(worker, &BTreeSet::new()).await
    }

    /// The same for all but the agents of `busy`, who stay with what they run there.
    pub(crate) async fn evacuate_all_but(
        &self,
        worker: &str,
        busy: &BTreeSet<String>,
    ) -> Result<String, WorkerOpError> {
        let supervisors = self.supervisors();
        if supervisors.is_empty() {
            let agents = self.store.agents_on_workers(None).await?.get(worker).map_or(0, |on| on.agents);
            if agents > 0 {
                return Err(WorkerOpError::Failed(format!(
                    "{agents} agent(s) are assigned to {worker} but no run supervisor is attached to evacuate them"
                )));
            }
            return Ok("no agents to evacuate".into());
        }
        let mut report = Evacuation::default();
        let (mut failed, mut restarting) = (Vec::new(), Vec::new());
        for supervisor in supervisors {
            match supervisor.evacuate_all_but(worker, busy).await {
                Ok(of_run) => report.add(of_run),
                // Its project was stopped meanwhile: nobody waits for its agents.
                Err(SupervisorError::Stopped)
                    if self.supervisors().iter().all(|s| s.run_id() != supervisor.run_id()) => {}
                Err(SupervisorError::Stopped) => restarting.push(supervisor.project().to_owned()),
                Err(e) => failed.push(format!("{}: {e}", supervisor.project())),
            }
        }
        if !failed.is_empty() {
            return Err(WorkerOpError::Failed(failed.join("; ")));
        }
        if !restarting.is_empty() {
            return Err(WorkerOpError::Restarting(restarting.join(", ")));
        }
        let summary = format!(
            "moved {}, paused {}, skipped {}, no alternative {}",
            report.moved, report.paused, report.skipped, report.no_alternative
        );
        if !report.errors.is_empty() {
            tracing::warn!(worker, errors = ?report.errors, "some agents could not be evacuated");
        }
        Ok(summary)
    }
}
