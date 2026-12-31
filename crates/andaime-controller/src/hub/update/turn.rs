//! Whose turn it is: one worker after another, and enough of them stay at work.

use super::Next;
use super::rollout::{Live, Phase, Step, Stored, WorkerUpdate, failed};
use crate::hub::Hub;
use crate::hub::ops::WorkerOpError;
use andaime_proto::{BuildInfo, SandboxCaps};
use andaime_release::Manifest;
use andaime_store::{StoreError, WorkerRow};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::sync::Arc;
use tokio::time::Instant;

/// What a worker that has not started says.
pub(super) const WAITS: &str = "Waits for its turn";

/// A worker that could be updated.
pub(super) struct Candidate {
    pub(super) row: WorkerRow,
    pub(super) connected: bool,
    pub(super) build: BuildInfo,
    sandbox: SandboxCaps,
}

impl Candidate {
    pub(super) fn takes(&self, release: &Manifest) -> bool {
        self.build.updates && self.build.target == release.target && self.build.build < release.build
    }
}

impl Hub {
    /// Every worker that was not revoked.
    pub(super) async fn candidates(&self) -> Result<Vec<Candidate>, StoreError> {
        fn stored<T: DeserializeOwned + Default>(row: &WorkerRow, name: &str) -> T {
            row.capabilities.get(name).and_then(|v| T::deserialize(v).ok()).unwrap_or_default()
        }
        let rows = self.store.list_workers().await?;
        let conns = self.conns();
        let candidates = rows.into_iter().filter(|row| !row.revoked).map(|row| {
            if let Some(c) = conns.get(&row.id).filter(|c| c.tx.is_some()) {
                let (build, sandbox) = (c.capabilities.build.clone(), c.capabilities.sandbox.clone());
                Candidate { row, connected: true, build, sandbox }
            } else {
                let (build, sandbox) = (stored(&row, "build"), stored(&row, "sandbox"));
                Candidate { row, connected: false, build, sandbox }
            }
        });
        Ok(candidates.collect())
    }

    /// Starts the update of one more worker if one may go now, and ends the roll-out once nobody
    /// is left. Returns whether anything changed.
    pub(super) async fn next_worker(self: &Arc<Self>, it: &mut Stored, stop: bool) -> Result<bool, WorkerOpError> {
        // Those that came back have all the time again the next time they are away.
        self.updates.away().retain(|id, _| !self.is_connected(id));
        let waiting: Vec<String> =
            it.rollout.workers.iter().filter(|w| w.state == WorkerUpdate::Waiting).map(|w| w.id.clone()).collect();
        if waiting.is_empty() && it.steps.is_empty() {
            it.end(stop);
            self.updates.away().clear();
            self.save_rollout(it).await?;
            return Ok(true);
        }
        if stop && !waiting.is_empty() {
            let why =
                it.failed_worker().map_or_else(|| "the update was stopped".to_owned(), |id| format!("{id} failed"));
            for id in &waiting {
                it.set(id, WorkerUpdate::Skipped, &format!("Not started: {why}"));
            }
            self.save_rollout(it).await?;
            return Ok(true);
        }
        if it.steps.len() >= it.at_once() {
            return Ok(false);
        }

        let candidates = self.candidates().await?;
        let (ready, new) = self.look_at_waiting(it, &waiting, &candidates).await?;
        if new {
            self.save_rollout(it).await?;
            return Ok(true);
        }
        let mut order = Vec::with_capacity(ready.len());
        for c in ready {
            // One that is at work and has sandboxes proves the most. Of those, the one with the
            // fewest checks to end is done the soonest.
            order.push(((c.row.draining, !c.sandbox.ready, self.checks_on(&c.row.id).await?), c));
        }
        order.sort_by_key(|(rank, _)| *rank);
        let away = it.away(Phase::Checks);
        let next = order.into_iter().map(|(_, c)| c).find(|c| self.may_leave(&c.row.id, &away));
        let Some(next) = next else { return Ok(false) };

        let id = next.row.id.clone();
        let step = Step {
            known: self.findings(&id).await,
            request: format!("wup_{}", ulid::Ulid::new().to_string().to_ascii_lowercase()),
            phase: Phase::Checks,
            sandboxes: next.sandbox.ready,
            drained_before: next.row.draining,
            worker: id,
        };
        it.set(&step.worker, WorkerUpdate::Updating, "Starts");
        it.steps.push(step);
        self.save_rollout(it).await?;
        Ok(true)
    }

    /// Says of each worker of `waiting` what it waits for, or that it gets no update. Returns those
    /// that could start now, and whether anything is new.
    async fn look_at_waiting<'c>(
        &self,
        it: &mut Stored,
        waiting: &[String],
        candidates: &'c [Candidate],
    ) -> Result<(Vec<&'c Candidate>, bool), StoreError> {
        let operations = self.store.active_worker_operations().await?;
        let (mut ready, mut offline, mut new) = (Vec::new(), Vec::new(), false);
        for id in waiting {
            let (state, text) = match candidates.iter().find(|c| c.row.id == *id) {
                None => (WorkerUpdate::Skipped, "Revoked".to_owned()),
                Some(c) if !c.connected => {
                    offline.push(id);
                    continue;
                }
                Some(c) if c.build.build >= it.rollout.build => (WorkerUpdate::Done, "Runs it already".into()),
                Some(c) if !c.build.updates => (WorkerUpdate::Skipped, "Needs a manual update once".into()),
                Some(c) => {
                    if let Some((_, op)) = operations.iter().find(|(worker, _)| worker == id) {
                        let kind = op.get("kind").and_then(Value::as_str).unwrap_or("operation");
                        (WorkerUpdate::Waiting, format!("Waits for its {kind} to end"))
                    } else {
                        ready.push(c);
                        (WorkerUpdate::Waiting, WAITS.into())
                    }
                }
            };
            new |= it.set(id, state, &text);
        }
        // The turn of those comes last: until then each may come back.
        for id in offline.into_iter().filter(|_| ready.is_empty()) {
            new |= if self.updates.waits_for(id) {
                it.set(id, WorkerUpdate::Waiting, "Offline: waits for it to come back")
            } else {
                it.set(id, WorkerUpdate::Skipped, "Offline at its turn")
            };
        }
        Ok((ready, new))
    }

    /// Whether `worker` may go while the workers of `away` are: at least as many stay at work as
    /// are away then, of all of them and of those each run may use, for the agents and the checks
    /// that leave need a place there. One may always go, and so may one that takes no work anyway.
    pub(crate) fn may_leave(&self, worker: &str, away: &[&str]) -> bool {
        let enough_stay = |at_work: &[String], away_of_them: usize| {
            let stay = at_work.iter().filter(|w| *w != worker && !away.contains(&w.as_str())).count();
            away_of_them == 0 || stay > away_of_them || !at_work.iter().any(|w| w == worker)
        };
        let at_work: Vec<String> =
            self.live_workers().into_iter().filter(|w| !w.draining && !w.short_of_disk()).map(|w| w.id).collect();
        enough_stay(&at_work, away.len())
            && self
                .supervisors()
                .iter()
                .all(|run| enough_stay(&run.places(), away.iter().filter(|w| run.may_use(w)).count()))
    }

    /// Runs `change` on what this process knows of the update of `step`'s worker, starting it if
    /// this is the first the process hears of it.
    pub(super) fn at_turn<T>(&self, step: &Step, change: impl FnOnce(&mut Live) -> T) -> T {
        let begin = || Live {
            request: step.request.clone(),
            since: Instant::now(),
            offered: None,
            cancelled: None,
            said: None,
            leaving: None,
        };
        let mut live = self.updates.live();
        let live = live.entry(step.worker.clone()).or_insert_with(begin);
        if live.request != step.request {
            *live = begin();
        }
        change(live)
    }

    /// Waits for the worker's next word about the release, within bounds.
    pub(super) fn wait_for(&self, step: &Step, since: Instant, runs_it: bool) -> Next {
        let limits = &self.updates.limits;
        let limit = if step.phase == Phase::Download { limits.download } else { limits.install };
        if since.elapsed() < limit {
            return Next::Wait(match step.phase {
                Phase::Download => "Downloading".into(),
                _ => "Installing: its machine checks the release and restarts the worker".into(),
            });
        }
        if runs_it {
            // Root would have undone it by now.
            return Next::Phase(Phase::Check);
        }
        failed(match step.phase {
            Phase::Download => format!("Nothing of the release arrived for {} minutes", limit.as_secs() / 60),
            _ => format!("The new version did not come back within {} minutes", limit.as_secs() / 60),
        })
    }
}

#[cfg(test)]
#[path = "turn_tests.rs"]
mod tests;
