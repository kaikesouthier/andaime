//! Puts the documents of ended research on main, without a gate attempt for each.
//!
//! A research task whose branch changes only documents under `docs/`, inside its declared files,
//! waits in state `gate` with no gate entry (`Store::hold_research`). `finish` looked through
//! them first ([`inspect`]): plain text files, not too large, nothing that looks like a key.
//! Everything else goes through the merge gate as usual.
//!
//! What waits is landed together, in two steps:
//!
//! 1. **Check.** The branches are merged one after another on a worker, and the project's checks
//!    run once on the result: a project may keep an index of its documents that its CI compares
//!    with the files, and a red main would stop every task. If they fail, only the task at fault
//!    goes through the gate, which tells its agent what is wrong: the one whose file the output
//!    names, or else the one that is left after halving the group until it is found. This starts
//!    at once while the gate has nothing to do, and else after [`GROUP_WAIT_MS`], so one run
//!    serves many tasks. The checks run as the gate runs them: in the checkout's own sandbox, with
//!    the tools the repository declares. When main fails the same check without them, none of them
//!    is at fault, and they wait until main moves.
//! 2. **Land.** Where what passed the gate stays passed ([`pooled`]), documents land at once: a
//!    batch that is checked meanwhile is carried over to the new main. Without that, every running
//!    gate attempt built on main loses its CI when main moves, so it moves only while there is
//!    none: when the gate has nothing running, or right after a gate landing, when the attempts
//!    left are stale already and the next one is not built yet ([`may_land`]). If no such moment
//!    comes in [`LAND_BY_MS`], it moves anyway. A group whose main moved since its check is merged
//!    onto the new main with one call, so it is fast enough for that moment.

mod check;
mod inspect;
mod worker;

pub(in crate::run) use inspect::{Finding, MAX_PATCH_BYTES, documents_only, inspect};

use crate::git::{GitError, MAIN};
use crate::run::gate::{GateControl, GateError, land_if_main_at, pooled};
use crate::run::host::WorkerLink;
use crate::run::repo::{new_ulid, short_commit};
use crate::run::{RunCtx, RunEvent, run_paused};
use andaime_store::{Level, NewEvent, StoreError, now_ms};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use worker::Merged;

/// The key in a research task's result of the commit `finish` looked through.
pub(in crate::run) const COMMIT: &str = "commit";
/// How long the first task of a group waits for others while the gate works.
const GROUP_WAIT_MS: i64 = 5 * 60 * 1_000;
/// After how long a group lands even though that costs the running gate attempts their CI.
const LAND_BY_MS: i64 = 15 * 60 * 1_000;
/// After how long a task goes to the gate because no worker could check its group.
const GIVE_UP_MS: i64 = 60 * 60 * 1_000;
/// How long a main that fails a check is left alone, if it does not move before that.
const RED_MAIN_MS: i64 = 30 * 60 * 1_000;
/// How often the lander looks when no gate event wakes it.
const SWEEP: Duration = Duration::from_secs(30);
/// How the lander's branches start.
const BRANCHES: &str = "gate/research.";

/// One running gate attempt or batch, as far as a landing concerns it.
#[derive(Debug)]
struct GateWork {
    /// The main it is built on; `None` before its merge, when it takes the main of that moment.
    base: Option<String>,
    worker: Option<String>,
}

/// Whether main may move now, for documents that waited `waited` ms.
fn may_land(work: &[GateWork], main: &str, waited: i64) -> bool {
    waited >= LAND_BY_MS || work.iter().all(|w| w.base.as_deref() != Some(main))
}

/// A task of a group.
#[derive(Clone, Debug)]
struct Member {
    id: String,
    branch: String,
    /// The commit that was looked through.
    head: String,
}

/// Research branches merged one onto the other, and checked.
#[derive(Debug)]
struct Group {
    members: Vec<Member>,
    /// The main they were merged onto.
    base: String,
    /// The last merge, and the branch it is pushed as.
    commit: String,
    branch: String,
    worker: String,
    /// The folder on the worker it was merged and checked in.
    dir: String,
    /// When its first task began to wait.
    since: i64,
}

#[derive(Debug, thiserror::Error)]
enum LandError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error("{0}")]
    Worker(String),
}

/// Lands what waits; one runs beside the dispatcher.
pub(super) struct Lander {
    ctx: RunCtx,
    link: Arc<dyn WorkerLink>,
    /// The gate's landing lock.
    control: Arc<GateControl>,
    /// The group whose check passed, until it lands.
    checked: Option<Group>,
    /// Tasks whose check failed together: one of them at least is at fault.
    suspects: Vec<String>,
    /// The main that fails a check of the project's by itself, and since when that is known.
    red_main: Option<(String, i64)>,
}

impl Lander {
    pub(super) fn new(ctx: RunCtx, link: Arc<dyn WorkerLink>, control: Arc<GateControl>) -> Self {
        Self { ctx, link, control, checked: None, suspects: Vec::new(), red_main: None }
    }

    /// Runs until the run's shutdown.
    pub(super) async fn run(mut self) {
        let shutdown = self.ctx.shutdown.clone();
        let mut events = self.ctx.events.subscribe();
        let mut sweep = tokio::time::interval(SWEEP);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = sweep.tick() => {}
                event = events.recv() => match event {
                    Ok(RunEvent::Gate) | Err(RecvError::Lagged(_)) => {}
                    Ok(_) => continue,
                    Err(RecvError::Closed) => return,
                },
            }
            if let Err(e) = self.pass(now_ms()).await {
                tracing::warn!(error = %e, "could not land the research that waits");
            }
        }
    }

    /// Checks a group if none is checked and it is time, and lands the checked one if it may.
    async fn pass(&mut self, now: i64) -> Result<(), LandError> {
        let ctx = &self.ctx;
        let waiting = ctx.store.research_waiting(ctx.run_id).await?;
        let waits = |m: &Member| waiting.iter().any(|(id, _)| *id == m.id);
        // A task that was taken back or replaced must not land with the others.
        if let Some(group) = self.checked.take_if(|g| !g.members.iter().all(waits)) {
            self.clean(&group.worker, &group.dir).await;
        }
        let Some((_, since)) = waiting.first() else { return Ok(()) };
        if run_paused(ctx).await {
            return Ok(());
        }
        let waited = now.saturating_sub(*since);
        if self.checked.is_none()
            && (waited >= GROUP_WAIT_MS || self.gate_work().await?.is_empty())
            && !self.main_is_red(now).await?
        {
            match self.check(&waiting).await {
                Ok(group) => self.checked = group,
                Err(e) if waited >= GIVE_UP_MS => {
                    for (id, _) in &waiting {
                        self.to_gate(id, &format!("no worker could check it for an hour: {e}")).await?;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let Some(group) = self.checked.take() else { return Ok(()) };
        let landed = self.land(&group).await;
        if matches!(landed, Ok(false)) {
            self.checked = Some(group);
        } else {
            self.clean(&group.worker, &group.dir).await;
        }
        landed.map(drop)
    }

    /// Whether main may move now from `main` on, for documents that waited `waited` ms.
    async fn main_is_free(&self, main: &str, waited: i64) -> Result<bool, StoreError> {
        Ok(pooled(&self.ctx).await || may_land(&self.gate_work().await?, main, waited))
    }

    /// Whether main still fails a check without any of the documents.
    async fn main_is_red(&mut self, now: i64) -> Result<bool, LandError> {
        let Some((red, since)) = &self.red_main else { return Ok(false) };
        let main = self.ctx.repos.rev(&self.ctx.settings.project, MAIN).await?;
        let still = main.as_deref() == Some(red) && now.saturating_sub(*since) < RED_MAIN_MS;
        if !still {
            self.red_main = None;
        }
        Ok(still)
    }

    async fn gate_work(&self) -> Result<Vec<GateWork>, StoreError> {
        let ctx = &self.ctx;
        let attempts = ctx.store.active_gate_attempts(ctx.run_id).await?;
        let batches = ctx.store.active_gate_batches(ctx.run_id).await?;
        let attempts = attempts.into_iter().map(|a| GateWork { base: a.base_sha, worker: a.worker_id });
        let batches = batches.into_iter().map(|b| GateWork { base: Some(b.base_sha), worker: b.worker_id });
        Ok(attempts.chain(batches).collect())
    }

    /// Moves main to the group's documents and closes its tasks, if main may move now. Returns
    /// whether the group is done with.
    async fn land(&self, group: &Group) -> Result<bool, LandError> {
        let ctx = &self.ctx;
        let project = &ctx.settings.project;
        let waited = now_ms().saturating_sub(group.since);
        let main = ctx.repos.rev(project, MAIN).await?.unwrap_or_default();
        if group.commit != group.base && !self.main_is_free(&main, waited).await? {
            return Ok(false);
        }
        let mut commit = group.commit.clone();
        if group.commit != group.base {
            let mut base = group.base.clone();
            if main != base {
                let here = self.link.online().contains(&group.worker);
                let worker = if here { group.worker.clone() } else { self.worker().await? };
                let dir = if here { group.dir.clone() } else { self.new_dir() };
                let step = format!("{BRANCHES}{}", new_ulid());
                let title = format!("Merge the documents of {} research task(s)", group.members.len());
                let merged = self.merge((&worker, &dir), &group.branch, MAIN, &step, &title).await;
                if !here {
                    self.clean(&worker, &dir).await;
                }
                match merged? {
                    Merged::Commit { base: b, commit: c, .. } => (base, commit) = (b, c),
                    Merged::Conflicts(why) => {
                        // The next check merges them one by one onto the new main.
                        tracing::info!(%why, "checked research does not fit the new main; checking it again");
                        return Ok(true);
                    }
                }
            }
            // The worker made the merge: what it changes is for the controller to see.
            let changed = ctx.repos.changed_files(project, &base, &commit).await?;
            if commit != base && !documents_only(&changed) {
                return Err(LandError::Worker(format!("the merge {} changes other files", short_commit(&commit))));
            }
            // The gate may have built something on main meanwhile, or the owner paused the run.
            if !self.main_is_free(&base, waited).await? || !land_if_main_at(ctx, &self.control, &commit, &base).await? {
                return Ok(false);
            }
        }
        self.close(group, &commit).await?;
        Ok(true)
    }

    /// The books of a landed group.
    async fn close(&self, group: &Group, commit: &str) -> Result<(), LandError> {
        let ctx = &self.ctx;
        let project = &ctx.settings.project;
        for m in &group.members {
            let Some(ready) = ctx.store.research_landed(ctx.run_id, &m.id, commit).await? else { continue };
            tracing::info!(task = %m.id, %commit, "research documents landed on main");
            self.event(&m.id, Level::Info, "its documents are on main", &format!("Landed at {commit}.")).await;
            for id in std::iter::once(m.id.clone()).chain(ready) {
                ctx.emit(RunEvent::Task { id });
            }
            if let Err(e) = ctx.repos.delete_branch(project, &m.branch).await {
                tracing::warn!(branch = %m.branch, error = %e, "could not delete a landed research branch");
            }
        }
        if let Err(e) = ctx.repos.delete_branches(project, BRANCHES).await {
            tracing::warn!(error = %e, "could not delete the branches of a research landing");
        }
        ctx.emit(RunEvent::Gate);
        Ok(())
    }

    /// Sends a waiting task through the merge gate, with why it does not land here.
    async fn to_gate(&self, id: &str, why: &str) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        ctx.store.gate_enter(ctx.run_id, id).await?;
        self.event(id, Level::Info, "its documents go through the merge gate", why).await;
        ctx.emit(RunEvent::Task { id: id.to_owned() });
        ctx.emit(RunEvent::Gate);
        Ok(())
    }

    async fn event(&self, id: &str, level: Level, what: &str, detail: &str) {
        let event = NewEvent {
            level,
            kind: "gate",
            subject: id.to_owned(),
            title: format!("{id}: {what}"),
            detail: detail.to_owned(),
            link: "tasks",
        };
        if let Err(e) = self.ctx.store.add_event(event).await {
            tracing::warn!(task = %id, error = %e, "could not record a research landing");
        }
    }
}

#[cfg(test)]
#[path = "landing_tests.rs"]
mod tests;
