//! A roll-out: what is kept of it, and what the panel shows.

use super::Next;
use crate::hub::ops::{Findings, WorkerOpError};
use andaime_proto::UpdateStatus;
use andaime_store::{StoreError, now_ms};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeSet;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// One release on its way to some workers, as the panel shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rollout {
    pub id: String,
    pub state: RolloutState,
    pub version: String,
    pub commit: String,
    pub build: u64,
    pub sha256: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    /// In the order of their ids. Whose turn it is depends on what each has to do then.
    pub workers: Vec<RolloutWorker>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloutState {
    Running,
    /// Asked to stop, or a worker's update failed: no other worker starts, and those under way
    /// may be past stopping.
    Stopping,
    Done,
    Stopped,
    /// A worker's update failed.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutWorker {
    pub id: String,
    pub state: WorkerUpdate,
    /// What happens now, or how it ended. Part of it can be the worker's own words.
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerUpdate {
    Waiting,
    Updating,
    Done,
    Failed,
    Skipped,
}

/// A roll-out as the store has it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Stored {
    #[serde(flatten)]
    pub(super) rollout: Rollout,
    /// The workers under way. A version before this had one at most, or `null`, as `step`.
    #[serde(alias = "step", deserialize_with = "steps")]
    pub(super) steps: Vec<Step>,
    /// A worker was updated to the release and works with it.
    #[serde(default)]
    pub(super) proven: bool,
}

fn steps<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<Step>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Steps {
        Several(Vec<Step>),
        One(Option<Step>),
    }
    Ok(match Steps::deserialize(from)? {
        Steps::Several(steps) => steps,
        Steps::One(step) => step.into_iter().collect(),
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Step {
    pub(super) worker: String,
    /// The id of the worker's operation, and of the update to the worker.
    pub(super) request: String,
    pub(super) phase: Phase,
    /// It took no work before either: that stays so.
    pub(super) drained_before: bool,
    /// What its doctor found wrong before the release was installed: no fault of the release, and
    /// it was at work with it.
    #[serde(default)]
    pub(super) known: Findings,
    /// Its sandboxes worked before: they have to with the release.
    #[serde(default)]
    pub(super) sandboxes: bool,
}

/// In their order: a later one is further.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    /// The checks it runs may end; everything else goes on.
    Checks,
    /// Its running calls may end.
    Finish,
    /// Its agents have moved; what they left running may end.
    Settle,
    Download,
    Install,
    /// It runs the release, and has to be healthy.
    Check,
}

pub(super) fn failed(reason: impl Into<String>) -> Next {
    Next::Failed { reason: reason.into(), keep_drained: false }
}

/// The part of a worker's update that lives as long as this process.
pub(super) struct Live {
    pub(super) request: String,
    /// When its phase began, or the worker last came further.
    pub(super) since: Instant,
    /// The connection that has the offer.
    pub(super) offered: Option<u64>,
    /// The connection that was asked to give the update up, and when the first one was.
    pub(super) cancelled: Option<(u64, Instant)>,
    pub(super) said: Option<UpdateStatus>,
    pub(super) leaving: Option<Leaving>,
}

/// The agents that were last moved off a worker, beside whatever else the roll-out looks at: saving what they have
/// can take minutes. Seen live: a worker that nothing ran on any more waited 12 minutes for another one's agents.
pub(super) struct Leaving {
    /// Those that still ran something there, and stayed.
    pub(super) busy: BTreeSet<String>,
    pub(super) task: JoinHandle<Result<String, WorkerOpError>>,
}

pub(super) fn parse<T: DeserializeOwned>(text: &str) -> Result<T, StoreError> {
    serde_json::from_str(text).map_err(|_| StoreError::Encode("roll-out"))
}

impl Stored {
    /// How many workers may be under way: the first goes alone, as the proof that the release
    /// works. Then it is half of all, which is half of those left, rounded up.
    pub(super) fn at_once(&self) -> usize {
        if self.proven { (self.rollout.workers.len() / 2).max(1) } else { 1 }
    }

    /// The workers whose update is at `phase` or further, but for those that took no work before.
    pub(super) fn away(&self, phase: Phase) -> Vec<&str> {
        self.steps.iter().filter(|s| s.phase >= phase && !s.drained_before).map(|s| s.worker.as_str()).collect()
    }

    /// The first worker of the list whose update failed, if one did.
    pub(super) fn failed_worker(&self) -> Option<&str> {
        self.rollout.workers.iter().find(|w| w.state == WorkerUpdate::Failed).map(|w| w.id.as_str())
    }

    /// `stopped`: the owner asked for it, or a worker's update failed.
    pub(super) fn end(&mut self, stopped: bool) {
        self.rollout.state = if self.failed_worker().is_some() {
            RolloutState::Failed
        } else if stopped {
            RolloutState::Stopped
        } else {
            RolloutState::Done
        };
        self.rollout.ended_at = Some(now_ms());
        tracing::info!(id = %self.rollout.id, state = ?self.rollout.state, "a roll-out ended");
    }

    /// Sets how `worker` stands. Returns whether that is new.
    pub(super) fn set(&mut self, worker: &str, state: WorkerUpdate, text: &str) -> bool {
        let Some(w) = self.rollout.workers.iter_mut().find(|w| w.id == worker) else { return false };
        if w.state == state && w.text == text {
            return false;
        }
        w.state = state;
        text.clone_into(&mut w.text);
        true
    }
}

pub(super) fn encode(it: &Stored) -> Result<String, StoreError> {
    serde_json::to_string(it).map_err(|_| StoreError::Encode("roll-out"))
}

#[cfg(test)]
#[path = "rollout_tests.rs"]
mod tests;
