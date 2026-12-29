//! More places for an exam: checkouts on other workers, where what works today is tried meanwhile.

use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateExec, HubExec};
use crate::run::host::WorkerLink;
use crate::run::preflight::LinkExec;
use crate::run::prove::exam::{Other, Place};
use crate::run::prove::kept::{Room, Sort};
use crate::run::prove::{round, where_to_try};
use crate::run::{Caller, RunCtx, repo};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

/// The workers besides `own` on which `others` can be tried, the least busy first.
pub(super) fn workers(ctx: &RunCtx, own: &str, others: &[Other]) -> Vec<String> {
    if others.is_empty() {
        return Vec::new();
    }
    let hub = HubExec::new(Arc::clone(&ctx.hub));
    let can = |worker: &String| {
        let info = hub.worker_info(worker).unwrap_or_default();
        let reaches = where_to_try(ctx, &hub, others.iter().map(|other| &other.proof), worker) == *worker;
        worker != own && reaches && !info.strained && !info.short_of_disk
    };
    round::idle_first(ctx, &hub).into_iter().filter(can).collect()
}

/// The places around one exam.
pub(super) struct Around<'a> {
    pub(super) ctx: &'a RunCtx,
    pub(super) link: &'a Arc<dyn WorkerLink>,
    pub(super) caller: &'a Caller,
    /// The commit that is tried.
    pub(super) main: &'a str,
    /// The start of the exam's exec ids.
    pub(super) ids: &'a str,
    pub(super) until: Instant,
    /// Where they can be. The same ones after a restart, so that what runs there is waited for.
    pub(super) workers: &'a [String],
    /// The checkouts that have to go when it is over.
    pub(super) made: Mutex<Vec<(String, String)>>,
}

impl Around<'_> {
    fn dir(&self, ids: &str) -> String {
        let task = self.caller.task.as_deref().unwrap_or("test");
        repo::preflight_dir(&self.ctx.settings.project, task, self.main, &repo::fingerprint(ids))
    }

    /// `wanted` places, or as many as there is room for now.
    pub(super) fn take(&self, wanted: usize) -> Vec<Place> {
        let mut made = self.made.lock().unwrap_or_else(PoisonError::into_inner);
        let seated = self
            .workers
            .iter()
            .filter_map(|worker| Some((worker.clone(), Room::on(self.ctx.run_id, worker, Sort::Exam)?)));
        let place = |(worker, room): (String, Room)| {
            let ids = format!("{}.{worker}", self.ids);
            let dir = self.dir(&ids);
            made.push((worker.clone(), dir.clone()));
            let exec = Box::new(LinkExec::new(self.ctx, self.link, self.caller, &worker, self.until));
            Place { exec, worker, dir, ids, room: Some(room) }
        };
        seated.take(wanted).map(place).collect()
    }

    /// Has the checkouts removed. `all`: also those that were made before a restart.
    pub(super) async fn clear(self, all: bool) {
        let mut made = self.made.lock().map(|mut made| std::mem::take(&mut *made)).unwrap_or_default();
        if all {
            made.extend(self.workers.iter().map(|w| (w.clone(), self.dir(&format!("{}.{w}", self.ids)))));
        }
        for (worker, dir) in made {
            if let Err(error) = enqueue_dir_clean(self.ctx, &worker, &dir).await {
                tracing::warn!(%worker, %error, "could not queue a checkout beside an exam for cleanup");
            }
        }
    }
}
