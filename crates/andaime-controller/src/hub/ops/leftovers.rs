//! The checkouts on the workers that nothing needs any more, whoever left them.
//!
//! Whoever makes a checkout has it cleaned when they are done with it. One who is stopped in the middle does not:
//! seen live, each restart of the controller and each session that was cut short left some, and after eleven days
//! they took up 30 GB on a worker. So every worker is asked for its old checkouts from time to time, and those that
//! nothing stored needs go, also those of projects that are finished, paused or deleted.

use super::WorkerOpError;
use crate::hub::{Hub, LiveWorker};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// How often the workers are looked at.
const LOOK: Duration = Duration::from_secs(60);
/// How often a worker with room is asked, and how long a checkout has to be untouched there. Much longer than a
/// session keeps one that it did not write down.
const CALM: Pace = Pace { every: Duration::from_secs(1800), untouched: Duration::from_secs(6 * 3600) };
/// The same for one that runs out of room.
const SHORT: Pace = Pace { every: Duration::from_secs(300), untouched: Duration::from_secs(2 * 3600) };
/// The most checkouts one turn removes from a worker.
const MOST: usize = 50;
/// How long a worker may take to name its checkouts, and to remove one: that is tens of thousands of files.
const LIST_SECS: u32 = 60;
const REMOVE_SECS: u32 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pace {
    every: Duration,
    untouched: Duration,
}

impl Pace {
    fn of(worker: &LiveWorker) -> Self {
        if worker.short_of_disk() { SHORT } else { CALM }
    }
}

/// Clears the connected workers of the checkouts nothing needs, until `stop`: once for the controller, whichever
/// projects run.
pub(crate) async fn leftovers_loop(hub: Arc<Hub>, stop: CancellationToken) {
    let mut asked: HashMap<String, Instant> = HashMap::new();
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(LOOK) => {}
        }
        let now = Instant::now();
        let due = hub.live_workers().into_iter().filter_map(|w| {
            let pace = Pace::of(&w);
            let waits = asked.get(&w.id).is_some_and(|at| now.duration_since(*at) < pace.every);
            (w.capabilities.gate_listing && !waits).then_some((w.id, pace.untouched))
        });
        let due: Vec<(String, Duration)> = due.collect();
        asked.extend(due.iter().map(|(id, _)| (id.clone(), now)));
        tokio::select! {
            () = stop.cancelled() => return,
            () = hub.clear_leftovers(due) => {}
        }
    }
}

impl Hub {
    /// Removes from each worker named the checkouts that did not change for so long and that nothing stored needs.
    async fn clear_leftovers(self: &Arc<Self>, workers: Vec<(String, Duration)>) {
        let asked = workers.into_iter().map(|(worker, untouched)| async move {
            match self.old_checkouts(&worker, untouched).await {
                Ok(dirs) if dirs.is_empty() => None,
                Ok(dirs) => Some((worker, untouched, dirs)),
                Err(e) => {
                    tracing::warn!(%worker, error = %e, "could not ask for old checkouts");
                    None
                }
            }
        });
        let listed: Vec<_> = futures::future::join_all(asked).await.into_iter().flatten().collect();
        if listed.is_empty() {
            return;
        }
        // Looked up after the workers answered: what was begun in between is too young to be on their lists.
        let used = match self.store.checkouts_in_use().await {
            Ok(used) => used,
            Err(e) => {
                tracing::warn!(error = %e, "could not tell which checkouts are still needed");
                return;
            }
        };
        let turns = listed.into_iter().map(|(worker, untouched, mut dirs)| {
            dirs.retain(|dir| !used.needs(dir));
            dirs.truncate(MOST);
            async move {
                match self.remove_checkouts(&worker, untouched, &dirs).await {
                    Ok(0) => {}
                    Ok(removed) => tracing::info!(%worker, removed, "removed checkouts nothing needs any more"),
                    Err(e) => tracing::warn!(%worker, error = %e, "could not remove old checkouts"),
                }
            }
        });
        futures::future::join_all(turns).await;
    }

    /// The checkouts of `worker` that did not change for `untouched` and that no call uses.
    async fn old_checkouts(self: &Arc<Self>, worker: &str, untouched: Duration) -> Result<Vec<String>, WorkerOpError> {
        let ask = json!({"action": "gate_checkouts", "min_age_secs": untouched.as_secs()});
        let answer = self.maintenance_repo(worker, ask, LIST_SECS).await?;
        let dirs = answer.get("dirs").and_then(Value::as_array).into_iter().flatten();
        Ok(dirs.filter_map(Value::as_str).map(str::to_owned).collect())
    }

    /// Removes `dirs` from `worker`, if they are as old as they were. Returns how many went.
    async fn remove_checkouts(
        self: &Arc<Self>,
        worker: &str,
        untouched: Duration,
        dirs: &[String],
    ) -> Result<usize, WorkerOpError> {
        let mut removed = 0;
        for dir in dirs {
            let ask = json!({"action": "clean_gate", "dir": dir, "min_age_secs": untouched.as_secs()});
            match self.maintenance_repo(worker, ask, REMOVE_SECS).await {
                Ok(answer) => removed += usize::from(answer.get("cleaned").and_then(Value::as_bool) == Some(true)),
                // A call came to use it, or its folder is odd: the others can go all the same.
                Err(WorkerOpError::Failed(why)) => tracing::debug!(worker, dir, why, "an old checkout stays"),
                Err(e) => return Err(e),
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
#[path = "leftovers_tests.rs"]
mod tests;
