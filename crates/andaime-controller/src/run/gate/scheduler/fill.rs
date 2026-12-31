//! Free places are given to what waits for its first look: which entries may have one, in what order they come, which
//! worker takes them, and the attempts they get.

use super::GateScheduler;
use super::room::{MORE_EVERY, ROOM_RETRY};
use super::wake::paused_ids;
use crate::git::MAIN;
use crate::run::gate::select::{
    PickPlan, RankedEntry, SelectionInput, SkipReason, WorkerView, call_width_for, leave_busy, rank_waiting,
    reserve_for, select_entries,
};
use crate::run::gate::{GateError, Precheck, below};
use crate::run::prove::ahead;
use crate::run::{RunEvent, repo};
use andaime_store::{AttemptState, GateAttemptRow, GateBatchRow, GateRow, GateState, TaskRow, now_ms};
use std::collections::HashSet;
use tokio::time::Instant;

/// What is at work, and the places beside it.
struct Places {
    active: Vec<GateAttemptRow>,
    batches: Vec<GateBatchRow>,
    /// How many are taken, of how many there are.
    taken: usize,
    cap: usize,
    /// The numbers of the free ones.
    free: Vec<u32>,
}

impl Places {
    /// With one place only, the entries come one by one in the order of before.
    fn serial(&self) -> bool {
        self.cap <= 1
    }
}

/// The entries that may have an attempt.
struct Waiting {
    entries: Vec<GateRow>,
    /// The open tasks of the run.
    tasks: Vec<TaskRow>,
    /// Where main was when they were looked at.
    main: Option<String>,
}

/// Which entries get a place: `picks` are of those `ranked`.
struct Picked {
    ranked: Vec<RankedEntry>,
    picks: Vec<PickPlan>,
}

impl GateScheduler {
    /// Claims waiting entries into free slots (up to the effective cap), handling entries whose
    /// task or branch is gone first without creating an attempt.
    pub(super) async fn fill_slots(&mut self, kill: bool) -> Result<(), GateError> {
        if self.paused_now().await {
            return Ok(());
        }
        let Some(places) = self.free_places(kill).await? else { return Ok(()) };
        let Some(waiting) = self.waiting().await? else { return Ok(()) };
        if self.gate.audit_away().await.is_some() {
            // Nothing tells the gate when the model is back; the maintenance pass looks again.
            return Ok(());
        }
        let picked = self.picked(kill, &places, &waiting).await?;
        self.claim_picked(kill, &places, picked, waiting.main.as_deref()).await
    }

    /// The places that are free, if there is one.
    async fn free_places(&mut self, kill: bool) -> Result<Option<Places>, GateError> {
        let active = self.attempts_at_work().await?;
        let batches = self.gate.ctx.store.active_gate_batches(self.gate.ctx.run_id).await?;
        // Running attempts and batches occupy slots; what is ready holds none (and no worker).
        // One that became ready after the landing lane looked keeps its slot until the next look:
        // the lane may need it.
        let holding = active.iter().filter(|a| a.state == AttemptState::Running || self.unseen(a)).count();
        let taken = holding.saturating_add(Self::at_work(&batches).count());
        let cap = self.places(kill, taken);
        if cap <= taken {
            // A worker may have room for one more by then.
            self.room_retry = self.room_retry.or_else(|| Some(Instant::now() + MORE_EVERY));
            return Ok(None);
        }
        let free = Self::free_slots_for(&active, taken, cap);
        Ok((!free.is_empty()).then_some(Places { active, batches, taken, cap, free }))
    }

    /// The entries that may have an attempt, if there is one. Those that are not worth one are ended.
    async fn waiting(&mut self) -> Result<Option<Waiting>, GateError> {
        let run_id = self.gate.ctx.run_id;
        let waiting = self.gate.ctx.store.gate_waiting_entries(run_id).await?;
        if waiting.is_empty() {
            return Ok(None);
        }
        let tasks = self.gate.ctx.store.open_tasks(run_id).await?;
        let main = self.gate.ctx.repos.rev(self.gate.project(), MAIN).await?;
        self.forget_red_main(main.as_deref());
        self.prechecked.retain(|id, _| waiting.iter().any(|entry| entry.id == *id));
        self.red_below.retain(|id, _| waiting.iter().any(|entry| entry.id == *id));
        let mut entries: Vec<GateRow> = Vec::new();
        for entry in waiting {
            let Some(task) = tasks.iter().find(|t| t.id == entry.task_id) else {
                self.end_without_task(&entry).await?;
                continue;
            };
            if !below::waits(&self.gate.ctx, task, self.red_below.get(&entry.id)).await?
                && !self.ended_unclaimed(&entry, task, main.as_deref()).await?
            {
                entries.push(entry);
            }
        }
        Ok((!entries.is_empty()).then_some(Waiting { entries, tasks, main }))
    }

    /// The task of `entry` is not among the open ones: closed meanwhile (nothing to claim), or really gone.
    async fn end_without_task(&self, entry: &GateRow) -> Result<(), GateError> {
        let ctx = &self.gate.ctx;
        if ctx.store.task(&entry.task_id).await?.is_none() {
            let why = "the task no longer exists";
            ctx.store.gate_update(entry.id, GateState::SentBack, &[], why, None).await?;
            ctx.emit(RunEvent::Gate);
        }
        Ok(())
    }

    /// Selects who gets a place, and on which worker.
    async fn picked(&mut self, kill: bool, places: &Places, waiting: &Waiting) -> Result<Picked, GateError> {
        let agents = self.gate.ctx.store.agents(self.gate.ctx.run_id).await?;
        let working = self.gate.live.working_on();
        let retry_blocked: HashSet<i64> =
            self.retry_after.iter().filter(|(_, at)| **at > Instant::now()).map(|(id, _)| *id).collect();
        let ranked = self.ranked(waiting, places.serial(), &retry_blocked);
        let workers = self.workers_beside(places).await?;
        let settings = &self.gate.ctx.settings;
        let online: HashSet<String> = workers.iter().map(|w| w.id.clone()).collect();
        let input = SelectionInput {
            ranked: &ranked,
            tasks: &waiting.tasks,
            paused_agents: &paused_ids(&agents),
            working: &working,
            policy: settings.lease_policy,
            workers: &workers,
            free_slots: &places.free,
            reserve: reserve_for(&waiting.tasks, &agents, &working, &online, settings.lease_policy),
            serial: places.serial(),
            retry_blocked: &retry_blocked,
            pooled: self.pooled(kill),
        };
        let outcome = select_entries(&input, |task| call_width_for(settings.done_test.as_deref(), task));
        self.gate.metrics.record_selection(&outcome.skips);
        if outcome.skips.iter().any(|(_, why)| matches!(why, SkipReason::WorkerHeadroom | SkipReason::WorkerCapacity)) {
            self.room_retry = Some(Instant::now() + ROOM_RETRY);
        } else if outcome.skips.iter().any(|(_, why)| matches!(why, SkipReason::NoWorker)) {
            // Every worker is away, draining or full of disk: look again in a minute even if no
            // event reaches the gate, and sooner when a worker change or heartbeat does.
            self.room_retry = Some(Instant::now() + MORE_EVERY);
        }
        Ok(Picked { ranked, picks: outcome.picks })
    }

    /// The entries in the order they are tried in.
    fn ranked(&self, waiting: &Waiting, serial: bool, retry_blocked: &HashSet<i64>) -> Vec<RankedEntry> {
        let Waiting { entries, tasks, .. } = waiting;
        let promoted: HashSet<i64> = if serial { HashSet::new() } else { self.retry_promoted.clone() };
        let policy = self.gate.ctx.settings.lease_policy;
        let mut ranked = rank_waiting(entries, tasks, &promoted, now_ms(), !serial, policy);
        // What cannot land yet takes the room that nothing else needs.
        ranked.sort_by_key(|r| ahead::waits(&r.task, tasks));
        if serial {
            // What was begun is ended first.
            let begun = entries.iter().filter(|g| g.state == GateState::Checking).map(|g| g.id).min();
            ranked.sort_by_key(|r| Some(r.entry.id) != begun);
            // An entry cooling down after a non-task failure must not head-of-line block the other
            // entries: in serial selection only the head is tried, so rotate backoff entries behind
            // the rest. When every entry is cooling down the head stays retry-blocked.
            ranked.sort_by_key(|r| retry_blocked.contains(&r.entry.id));
        }
        ranked
    }

    /// The workers with what is at work on them, without those that are to be left to it.
    async fn workers_beside(&mut self, places: &Places) -> Result<Vec<WorkerView>, GateError> {
        let mut workers = self.build_worker_views(&places.active, places.serial()).await?;
        Self::seat_batches(&mut workers, &places.batches);
        let now = now_ms();
        let running: Vec<(&str, i64)> = places
            .active
            .iter()
            .filter(|a| a.state == AttemptState::Running)
            .map(|a| (a.worker_id.as_deref().unwrap_or_default(), now.saturating_sub(a.created_at)))
            .collect();
        if leave_busy(&mut workers, &running) {
            self.room_retry = Some(Instant::now() + ROOM_RETRY);
        }
        Ok(workers)
    }

    /// Gives each entry that was picked its attempt, and begins it.
    async fn claim_picked(
        &mut self,
        kill: bool,
        places: &Places,
        Picked { ranked, picks }: Picked,
        main: Option<&str>,
    ) -> Result<(), GateError> {
        for pick in picks.into_iter().take(places.cap.saturating_sub(places.taken)) {
            // The pause may have been recorded while selection was running: never claim a new
            // attempt (row, branch, slot and lease) while the run is paused.
            if self.paused_now().await {
                break;
            }
            let Some(RankedEntry { entry, task, .. }) = ranked.get(pick.entry_index) else { continue };
            if self.ended_since(entry, task, main).await? {
                continue;
            }
            let Some(attempt) = self.gate.claim(entry, task, &pick.worker, pick.slot).await? else { continue };
            self.retry_promoted.remove(&entry.id);
            self.retry_after.remove(&entry.id);
            self.spawn_attempt(attempt, entry.clone(), task.clone());
            self.began(kill, places.taken);
        }
        Ok(())
    }

    /// Whether an entry that was picked ended without an attempt after all. Its branch may have moved since it was
    /// checked: an attempt is worth one more look.
    async fn ended_since(&mut self, entry: &GateRow, task: &TaskRow, main: Option<&str>) -> Result<bool, GateError> {
        let Some(seen) = self.prechecked.remove(&entry.id) else { return Ok(false) };
        let head = self.gate.ctx.repos.rev(self.gate.project(), &repo::task_branch(task)).await?;
        Ok(head.as_deref() != Some(&*seen.head) && self.ended_unclaimed(entry, task, main).await?)
    }

    /// Whether a waiting entry ended without an attempt: its branch is gone, empty or merged, or
    /// its done-test is no command. The branch is not looked at again while main is where it was
    /// when the branch was found good; a claim looks once more.
    async fn ended_unclaimed(
        &mut self,
        entry: &GateRow,
        task: &TaskRow,
        main: Option<&str>,
    ) -> Result<bool, GateError> {
        if self.prechecked.get(&entry.id).is_none_or(|seen| Some(seen.main.as_str()) != main) {
            self.prechecked.remove(&entry.id);
            match self.gate.precheck_waiting_branch(entry, task, &repo::task_branch(task)).await? {
                Precheck::Ended(_) => return Ok(true),
                Precheck::Open(Some(check)) => {
                    self.prechecked.insert(entry.id, check);
                }
                Precheck::Open(None) => {}
            }
        }
        self.gate.refuse_bad_done_test(entry, task).await
    }
}
