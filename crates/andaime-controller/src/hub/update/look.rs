//! One worker is brought up to date: it ends its checks and calls, installs, and comes back in health.

use super::rollout::{Leaving, Phase, Rollout, Step, Stored, WorkerUpdate, failed};
use super::{Next, UPDATE, one_line};
use crate::hub::Hub;
use crate::hub::ops::{WorkerOpError, new_op, op_update};
use andaime_proto::{ControllerMsg, UpdateOutcome, UpdateStatus};
use andaime_store::ExecState;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// What a worker says while its agents move.
pub(super) const LEAVE: &str = "Its agents go on elsewhere";

impl Hub {
    /// The worker's connection, and the build at its other end.
    fn build_of(&self, worker: &str) -> Option<(u64, u64)> {
        let conns = self.conns();
        conns.get(worker).filter(|c| c.tx.is_some()).map(|c| (c.conn_id, c.capabilities.build.build))
    }

    pub(super) async fn look_at(self: &Arc<Self>, step: &Step, it: &Stored, stop: bool) -> Result<Next, WorkerOpError> {
        let release = &it.rollout;
        let Some(worker) = self.store.worker(&step.worker).await?.filter(|w| !w.revoked) else {
            return Ok(failed("The worker was revoked"));
        };
        if self.store.worker_operation(&step.request).await?.is_none() {
            let detail = format!("updating to {} (build {})", release.version, release.build);
            let mut op = new_op(&step.worker, UPDATE, &detail, &json!({"sha256": release.sha256}), 1, 0);
            if let Some(op) = op.as_object_mut() {
                op.insert("id".into(), json!(step.request));
            }
            op_update(&mut op, Some("running"), Some(UPDATE), None);
            self.store.put_worker_operation(&step.worker, &op).await?;
        }
        match step.phase {
            Phase::Checks | Phase::Finish | Phase::Settle if stop => Ok(Next::Stopped),
            Phase::Checks => self.look_at_checks(step, it).await,
            Phase::Finish | Phase::Settle => {
                // Again if someone put it back to work meanwhile.
                if !worker.draining {
                    self.drain(&step.worker, true).await?;
                }
                self.look_at_calls(step).await
            }
            Phase::Download | Phase::Install => self.look_at_release(step, release, stop).await,
            Phase::Check => self.look_at_health(step, release).await,
        }
    }

    async fn look_at_checks(&self, step: &Step, it: &Stored) -> Result<Next, WorkerOpError> {
        let in_time = self.at_turn(step, |live| live.since).elapsed() < self.updates.limits.checks;
        Ok(match self.checks_on(&step.worker).await? {
            1 if in_time => Next::Wait("Waits for its check to end".into()),
            checks @ 2.. if in_time => Next::Wait(format!("Waits for its {checks} checks to end")),
            // Since it started, others can have gone offline, or not be back after a restart.
            _ if !self.may_leave(&step.worker, &it.away(Phase::Finish)) => {
                Next::Wait("Waits until more workers are at work".into())
            }
            _ => Next::Phase(Phase::Finish),
        })
    }

    pub(super) async fn look_at_calls(self: &Arc<Self>, step: &Step) -> Result<Next, WorkerOpError> {
        let limits = &self.updates.limits;
        let limit = if step.phase == Phase::Finish { limits.finish } else { limits.settle };
        let waited = self.at_turn(step, |live| live.since).elapsed();
        let in_time = waited < limit;
        if self.build_of(&step.worker).is_none() {
            let gone = "The worker went offline before the update";
            return Ok(if in_time { Next::Wait("Offline: waits for it to come back".into()) } else { failed(gone) });
        }
        let open = self.store.open_execs(&step.worker).await?;
        let runs: Vec<&str> =
            open.iter().filter(|e| e.state == ExecState::Sent).map(|e| e.requested_by.as_str()).collect();
        let running = runs.len();
        if running > 0 && in_time {
            // All other calls there are held until these end, which can take as long as a whole test:
            // whoever runs none of them goes on elsewhere meanwhile.
            if step.phase == Phase::Finish {
                self.all_leave_but(step, runs.into_iter().map(str::to_owned).collect());
            }
            let calls = if running == 1 { "call" } else { "calls" };
            return Ok(Next::Wait(format!("Waits for {running} running {calls} to end")));
        }
        if step.phase == Phase::Settle {
            return Ok(Next::Phase(Phase::Download));
        }
        // Without a run, nobody waits for its agents.
        if self.runs_at_work().is_empty() {
            return Ok(Next::Phase(Phase::Settle));
        }
        let Some(left) = self.all_leave_but(step, BTreeSet::new()) else { return Ok(Next::Wait(LEAVE.into())) };
        Ok(match left.await.unwrap_or_else(|e| Err(WorkerOpError::Failed(e.to_string()))) {
            Ok(_) => Next::Phase(Phase::Settle),
            // Seen live: a project that was restarted in that very second ended the roll-out for everybody.
            Err(WorkerOpError::Restarting(project)) if waited < limit + limits.restart => {
                Next::Wait(format!("Waits for {project}, which is being stopped or started again"))
            }
            Err(e) => failed(format!("Its agents could not leave it: {e}")),
        })
    }

    /// Has all agents but those of `busy` leave `step`'s worker, unless some are leaving it now. Returns what came of
    /// it once they have.
    fn all_leave_but(
        self: &Arc<Self>,
        step: &Step,
        busy: BTreeSet<String>,
    ) -> Option<JoinHandle<Result<String, WorkerOpError>>> {
        self.at_turn(step, |live| {
            match live.leaving.take() {
                Some(under_way) if !under_way.task.is_finished() => live.leaving = Some(under_way),
                Some(over) if over.busy == busy && busy.is_empty() => return Some(over.task),
                Some(over) if over.busy == busy => live.leaving = Some(over),
                _ => {
                    let (hub, worker, but) = (Arc::clone(self), step.worker.clone(), busy.clone());
                    let task = tokio::spawn(async move {
                        let left = hub.evacuate_all_but(&worker, &but).await;
                        if let Err(error) = &left {
                            tracing::warn!(worker, %error, "not all agents could leave for an update");
                        }
                        hub.updates.wake.notify_one();
                        left
                    });
                    live.leaving = Some(Leaving { busy, task });
                }
            }
            None
        })
    }

    async fn look_at_release(&self, step: &Step, release: &Rollout, stop: bool) -> Result<Next, WorkerOpError> {
        let connection = self.build_of(&step.worker);
        let runs_it = connection.is_some_and(|(_, build)| build == release.build);
        let (said, since, offered, cancelled) =
            self.at_turn(step, |live| (live.said.clone(), live.since, live.offered, live.cancelled));
        match said {
            Some(UpdateStatus::Refused { reason }) => return Ok(failed(one_line(&reason))),
            Some(UpdateStatus::Cancelled) if stop => return Ok(Next::Stopped),
            Some(UpdateStatus::Cancelled) => return Ok(failed("The worker gave the update up")),
            // Refused although it runs it: root was asked twice.
            Some(UpdateStatus::Ended { outcome: UpdateOutcome::Installed | UpdateOutcome::Refused, .. }) if runs_it => {
                return Ok(Next::Phase(Phase::Check));
            }
            Some(UpdateStatus::Ended { outcome, reason }) => {
                let reason = one_line(&reason);
                return Ok(failed(match outcome {
                    UpdateOutcome::Installed if connection.is_none() => {
                        // The connection that said so is gone again.
                        return Ok(self.wait_for(step, since, runs_it));
                    }
                    UpdateOutcome::Installed => {
                        "Its machine says it was installed, but the worker runs another build".into()
                    }
                    UpdateOutcome::Refused => format!("Its machine refused the release: {reason}"),
                    UpdateOutcome::RolledBack => {
                        format!("The new version was undone, the one before runs again: {reason}")
                    }
                    UpdateOutcome::Failed => format!("Its machine needs a person: {reason}"),
                }));
            }
            Some(UpdateStatus::Staged) if step.phase == Phase::Download => return Ok(Next::Phase(Phase::Install)),
            Some(UpdateStatus::Downloading { .. }) if step.phase == Phase::Install => {
                return Ok(Next::Phase(Phase::Download));
            }
            _ => {}
        }

        if stop && step.phase == Phase::Download {
            let asked = cancelled.map(|(_, at)| at);
            if asked.is_some_and(|at| at.elapsed() >= self.updates.limits.cancel) {
                return Ok(Next::Stopped);
            }
            // Offline: the time runs too, and a worker that comes back later is told then.
            let conn_id = connection.map_or(0, |(conn_id, _)| conn_id);
            if cancelled.is_none_or(|(told, _)| told != conn_id) {
                self.at_turn(step, |live| live.cancelled = Some((conn_id, asked.unwrap_or_else(Instant::now))));
                let request = step.request.clone();
                self.answer(&step.worker, conn_id, ControllerMsg::CancelUpdate { request }).await;
            }
            return Ok(Next::Wait("Stops".into()));
        }
        if let Some((conn_id, _)) = connection
            && offered != Some(conn_id)
        {
            let offer = match self.offer(&step.request, &release.sha256).await {
                Ok(offer) => offer,
                Err(e) => return Ok(failed(format!("The stored release cannot be read: {e}"))),
            };
            self.at_turn(step, |live| live.offered = Some(conn_id));
            self.answer(&step.worker, conn_id, offer).await;
        }
        Ok(self.wait_for(step, since, runs_it))
    }

    async fn offer(&self, request: &str, sha256: &str) -> Result<ControllerMsg, String> {
        let releases = self.updates.releases.get().ok_or("the controller has no releases yet")?;
        let release = releases.get(sha256).await.map_err(|e| e.to_string())?;
        let manifest = String::from_utf8(release.manifest_bytes).map_err(|e| e.to_string())?;
        Ok(ControllerMsg::Update { request: request.to_owned(), manifest, signature: release.signature })
    }

    /// What to do while the sandboxes of `step`'s worker, which runs the release, do not work as
    /// they did before; `None` once they do. It takes no agents until then, and keeps its place in
    /// the roll-out.
    pub(super) fn look_at_sandboxes(&self, step: &Step) -> Option<Next> {
        let sandbox = {
            let conns = self.conns();
            // Whether it is there at all is the health check's.
            conns.get(&step.worker).filter(|c| c.tx.is_some())?.capabilities.sandbox.clone()
        };
        if !step.sandboxes || sandbox.ready {
            return None;
        }
        let limits = &self.updates.limits;
        let limit = if sandbox.preparing { limits.prepare } else { limits.check };
        let problem = one_line(sandbox.problem.as_deref().unwrap_or("it does not say why"));
        if self.at_turn(step, |live| live.since).elapsed() < limit {
            return Some(Next::Wait(format!("Installed: gets its sandboxes ready ({problem})")));
        }
        let reason = format!("The new version runs, but its agents would have no sandbox: {problem}");
        Some(Next::Failed { reason, keep_drained: true })
    }

    async fn look_at_health(self: &Arc<Self>, step: &Step, release: &Rollout) -> Result<Next, WorkerOpError> {
        if let Some(next) = self.look_at_sandboxes(step) {
            return Ok(next);
        }
        let checked = if step.drained_before {
            self.healthy(&step.worker, &step.known).await.map(drop)
        } else {
            self.undrain_as_before(&step.worker, &step.known).await.map(drop)
        };
        let problem = match checked {
            Ok(()) => {
                let drained = if step.drained_before { "; still drained, as before" } else { "" };
                return Ok(Next::Done(format!("Runs {} (build {}){drained}", release.version, release.build)));
            }
            Err(WorkerOpError::Store(e)) => return Err(e.into()),
            Err(e) => one_line(&e.to_string()),
        };
        if self.at_turn(step, |live| live.since).elapsed() < self.updates.limits.check {
            return Ok(Next::Wait("Installed: checks that it is healthy".into()));
        }
        Ok(Next::Failed { reason: format!("The new version runs, but {problem}"), keep_drained: true })
    }

    /// Ends the update of `step`'s worker: closes its operation, and puts it back to work if
    /// `undrain`, after its doctor and once it is connected. The caller saves `it`.
    pub(super) async fn end_step(
        &self,
        it: &mut Stored,
        step: &Step,
        state: WorkerUpdate,
        text: &str,
        undrain: bool,
    ) -> Result<(), WorkerOpError> {
        if state == WorkerUpdate::Failed
            && let Some((conn_id, _)) = self.build_of(&step.worker)
        {
            // It may still be at it.
            self.answer(&step.worker, conn_id, ControllerMsg::CancelUpdate { request: step.request.clone() }).await;
        }
        if let Some((_, mut op)) = self.store.worker_operation(&step.request).await? {
            let ended = if state == WorkerUpdate::Done { "done" } else { "failed" };
            op_update(&mut op, Some(ended), None, Some(text.to_owned()));
            self.store.put_worker_operation(&step.worker, &op).await?;
        }
        if undrain && !step.drained_before {
            let params = json!({"reason": "update", "known": step.known});
            match self.request_worker_operation(&step.worker, "undrain", params).await {
                Ok(_) | Err(WorkerOpError::Revoked(_)) => {}
                Err(e) => return Err(e),
            }
        }
        self.updates.live().remove(&step.worker);
        it.steps.retain(|s| s.worker != step.worker);
        it.set(&step.worker, state, text);
        Ok(())
    }
}
