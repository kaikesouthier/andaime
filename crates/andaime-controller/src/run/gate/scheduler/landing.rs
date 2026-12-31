//! The landing lane: which of the tasks that passed are checked together next, on main as it is now.

use super::GateScheduler;
use super::attempts::Lane;
use super::room::ROOM_RETRY;
use crate::git::MAIN;
use crate::run::first::{urgency, urgent};
use crate::run::gate::below::Ground;
use crate::run::gate::groups::Coming;
use crate::run::gate::parts::Before;
use crate::run::gate::select::{ReadyEntry, WorkerView, group_host, landing_order, reserve_for, select_batch};
use crate::run::gate::{GateError, LandOutcome, MoveDelta, MoveKind, below, groups, move_cause};
use crate::run::prove::kept;
use crate::run::repo;
use andaime_store::{AttemptState, GateAttemptRow, GateBatchRow, GateState, NewGateBatchEntry, TaskState, now_ms};
use std::collections::HashSet;
use tokio::time::Instant;

/// The most batches that are checked at once. How many there are depends on the workers' room.
const LANES: usize = 8;

/// What is at work beside those that are ready, in one look at the lane.
struct Seen {
    /// The switch that lets nothing run side by side.
    kill: bool,
    batches: Vec<GateBatchRow>,
    active: Vec<GateAttemptRow>,
    /// Main as it is now.
    main: String,
}

impl Seen {
    /// Whether another batch runs already.
    fn beside(&self) -> bool {
        !self.batches.is_empty()
    }
}

/// What is known of the next batch before it is put together.
struct Next {
    /// Something urgent can be checked now.
    hurry: bool,
    /// Something in it is carried, or part of a batch that failed.
    known: bool,
    /// It has a long check.
    long: bool,
    /// The attempts that run.
    running: usize,
    /// The places that these and the batches take, of how many there are.
    taken: usize,
    cap: usize,
    /// What the lane does as long as no worker has room for it.
    without_room: Lane,
}

impl GateScheduler {
    /// One look at the landing lane (see the module's notes): lands what may land without another
    /// check, and starts a batch with the rest, beside those that run.
    pub(super) async fn land_ready(&mut self, kill: bool) -> Result<Lane, GateError> {
        self.lane_saw = None;
        if !self.pooled(kill) || self.paused_now().await {
            return Ok(Lane::Idle);
        }
        let Some((ready, mut seen)) = self.look(kill).await? else { return Ok(Lane::Idle) };
        let Some(rest) = self.land_alone(ready, &mut seen).await? else { return Ok(Lane::Idle) };
        let mut rest = Box::pin(self.still_merge(rest, &seen.main)).await?;
        // Those that wait for others are not needed yet, unless there is nothing else.
        if seen.beside() || rest.iter().any(|r| !self.parting.waits(r.attempt.id)) {
            rest.retain(|r| !self.parting.waits(r.attempt.id));
        }
        if rest.is_empty() {
            return Ok(Lane::Idle);
        }
        self.red_batch.take_if(|red| red.main != seen.main);
        // Asked before anything is read from the repository: this may be the answer for minutes.
        let next = self.next_in_line(&rest, &seen);
        if self.none_may_begin(&rest, &seen, &next) || self.waits_for_more(&rest, &seen, &next).await? {
            return Ok(Lane::Idle);
        }
        if next.taken >= next.cap {
            return Ok(next.without_room);
        }
        if self.leaves_the_place(&seen, &next).await? {
            return Ok(Lane::Idle);
        }
        self.check_together(rest, &seen, &next).await
    }

    /// What may land, in the order it lands, and what is at work beside it. `None` if nothing may.
    async fn look(&mut self, kill: bool) -> Result<Option<(Vec<ReadyEntry>, Seen)>, GateError> {
        let batches = self.gate.ctx.store.active_gate_batches(self.gate.ctx.run_id).await?;
        self.left_out.retain(|(id, _)| batches.iter().any(|batch| batch.id == *id));
        for batch in &batches {
            self.see_who_left(batch).await?;
        }
        let members = Self::members_of(&batches);
        let active = self.attempts_at_work().await?;
        let mut ready = self.ready_entries(&active).await?;
        self.lane_saw = Some(ready.iter().map(|r| r.attempt.id).collect());
        self.forget_all_but(&ready);
        ready.retain(|r| !members.contains(&r.attempt.id));
        let ready = self.may_land(ready).await?;
        if ready.is_empty() {
            return Ok(None);
        }
        let main = self.gate.ctx.repos.rev(self.gate.project(), MAIN).await?;
        Ok(main.map(|main| (ready, Seen { kill, batches, active, main })))
    }

    /// Lands those of `ready` that need no other check. Returns the others, or `None` once the run is paused.
    async fn land_alone(
        &mut self,
        ready: Vec<ReadyEntry>,
        seen: &mut Seen,
    ) -> Result<Option<Vec<ReadyEntry>>, GateError> {
        let here = |a: &GateAttemptRow, main: &str| a.base_sha.as_deref() == Some(main) && !groups::left(a);
        // Where something works for a customer, a change is tried on it before it lands: in a batch, also alone.
        let tried =
            !seen.beside() && ready.iter().any(|r| here(&r.attempt, &seen.main)) && kept::any(&self.gate.ctx).await;
        let mut rest = Vec::new();
        for r in ready {
            let a = &r.attempt;
            // A landing that was interrupted, one that changes nothing, or one whose main is there. Under
            // a batch main does not move for a single one: that goes with the next.
            let free = a.state == AttemptState::Landing || (here(a, &seen.main) && !tried);
            if seen.beside() || (!free && a.merged_sha != a.base_sha) {
                rest.push(r);
                continue;
            }
            match self.gate.committer.land_or_keep(a, &r.entry).await? {
                LandOutcome::Merged { .. } => {
                    self.parting.landed(&[a.id]);
                    if let Some(main) = self.gate.ctx.repos.rev(self.gate.project(), MAIN).await? {
                        seen.main = main;
                    }
                }
                LandOutcome::Paused => return Ok(None),
                LandOutcome::Superseded { .. } => {
                    // The landing lane may supersede for a bounded fault too (a worker's merge
                    // candidate vanished): apply the same bound as for an attempt's own outcome.
                    if let Some(row) = self.gate.ctx.store.gate_attempt(a.id).await? {
                        self.gate.hold_if_bounded(&r.entry, &r.task, &row.cause, Some(&row), &row.reason).await?;
                    }
                }
                _ => {}
            }
        }
        Ok(Some(rest))
    }

    /// What `rest` says of the next batch, and what room there is for it.
    fn next_in_line(&self, rest: &[ReadyEntry], seen: &Seen) -> Next {
        let hurry = !self.hurry(rest, &seen.main).is_empty();
        let known = rest.iter().any(|r| self.parting.carries(r.attempt.id) || self.parting.is_part(r.attempt.id));
        let running = seen.active.iter().filter(|a| a.state == AttemptState::Running).count();
        let taken = running.saturating_add(Self::at_work(&seen.batches).count());
        // The first batch, a full one, a part, what is carried and what is urgent take the next room. Any
        // other takes only what nobody else needs.
        let waits = !seen.beside() || known || hurry || rest.len() >= self.group_size;
        Next {
            hurry,
            known,
            long: rest.iter().any(|r| groups::left(&r.attempt)),
            running,
            taken,
            cap: self.places(seen.kill, taken),
            without_room: if waits { Lane::Waiting } else { Lane::Idle },
        }
    }

    /// Whether no batch of `rest` may begin now, whatever room there is.
    fn none_may_begin(&self, rest: &[ReadyEntry], seen: &Seen, next: &Next) -> bool {
        // Nothing is put beside a batch on a main that fails by itself: it would only fail there too.
        let red = self.red_batch.as_ref().is_some_and(|red| seen.beside() || red.holds(rest));
        let full = seen.batches.len() >= LANES && !next.hurry;
        red || self.batch_retry_after.is_some_and(|at| at > Instant::now()) || full
    }

    /// Whether `rest` waits a while for others that are nearly there.
    async fn waits_for_more(&mut self, rest: &[ReadyEntry], seen: &Seen, next: &Next) -> Result<bool, GateError> {
        let coming = if next.known || next.hurry {
            Coming::Nobody
        } else if seen.beside() && self.queue_for(next.cap.saturating_sub(next.taken)).await? {
            Coming::Queue
        } else if next.running > 0 || (!next.long && seen.beside() && !kept::has_room()) {
            // Without room for one more trial of what works, a batch would only wait for that, with nobody new in it.
            Coming::Some
        } else {
            Coming::Nobody
        };
        let gathers = groups::gathers(rest, self.group_size, coming, now_ms());
        let waits = gathers && (next.long || kept::any(&self.gate.ctx).await);
        if waits {
            self.room_retry = Some(Instant::now() + ROOM_RETRY);
        }
        Ok(waits)
    }

    /// Whether what waits to be checked by itself gets the place that is free: that is who fills the next groups.
    ///
    /// Seen live: parts of groups that had failed, one or two changes each, held all places for an hour. 54 changes
    /// waited for a check of minutes, so each group of twenty minutes that followed was as small, and that did not end
    /// by itself.
    async fn leaves_the_place(&self, seen: &Seen, next: &Next) -> Result<bool, GateError> {
        let groups = Self::at_work(&seen.batches).count();
        let half = groups > 0 && groups >= next.cap.saturating_sub(next.cap / 2);
        Ok(half && !next.hurry && self.queue_for(1).await?)
    }

    /// Starts the next batch of `rest`, if there is one and a worker has room for it.
    async fn check_together(&mut self, rest: Vec<ReadyEntry>, seen: &Seen, next: &Next) -> Result<Lane, GateError> {
        let rest = self.still_good(rest, &seen.main).await?;
        self.group_size = groups::size(&self.gate.ctx, self.batch_size).await;
        if self.parting.trusts_any() && !self.may_carry(&seen.main, &seen.active).await? {
            self.parting.trust_nobody();
        }
        let (members, spares) = self.next_batch(&rest, &seen.main, seen.beside());
        if self.red_batch.as_ref().is_some_and(|red| red.holds(&members)) {
            return Ok(Lane::Idle);
        }
        let ids: Vec<i64> = members.iter().map(|r| r.attempt.id).collect();
        let whole = self.parting.before(&ids) == Before::Nothing;
        let lane = self.start_batch((&members, &spares), &seen.active, &seen.batches, &seen.main).await?;
        if lane == Lane::Started {
            self.began(seen.kill, next.taken);
        }
        if lane == Lane::Started && whole {
            self.parting.checked_in_full(&ids);
        }
        Ok(if lane == Lane::Waiting { next.without_room } else { lane })
    }

    /// Whether the entries that wait for an attempt would take all of `places`, and one at the least.
    async fn queue_for(&self, places: usize) -> Result<bool, GateError> {
        let ctx = &self.gate.ctx;
        let mut left = places.max(1);
        for entry in ctx.store.gate_waiting_entries(ctx.run_id).await? {
            if self.retry_after.get(&entry.id).is_some_and(|at| *at > Instant::now()) {
                continue;
            }
            let Some(task) = ctx.store.task(&entry.task_id).await? else { continue };
            if below::waits(ctx, &task, self.red_below.get(&entry.id)).await? {
                continue;
            }
            left = left.saturating_sub(1);
            if left == 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Forgets what is known of attempts that are not `ready` any more.
    fn forget_all_but(&mut self, ready: &[ReadyEntry]) {
        let there = |id: &i64| ready.iter().any(|r| r.attempt.id == *id);
        self.clashed.retain(|id, _| there(id));
        self.with_main.keep(there);
        self.parting.keep(|id| there(&id));
    }

    /// Those of `ready` that may land. What was checked on work that is not on main yet waits for that
    /// (see [`below`]), and an attempt whose ground is gone ends.
    async fn may_land(&self, ready: Vec<ReadyEntry>) -> Result<Vec<ReadyEntry>, GateError> {
        let mut may_land = Vec::new();
        for r in ready {
            let Some((cause, why)) = below::moved(&r.task) else {
                may_land.push(r);
                continue;
            };
            match below::ground(&self.gate.ctx, &r.task, r.attempt.base_sha.as_deref().unwrap_or_default()).await? {
                Ground::Main => may_land.push(r),
                Ground::Lower(_) => {}
                Ground::Gone => {
                    self.gate.committer.supersede(&r.attempt, cause, &why, MoveDelta::NONE, 0).await?;
                }
            }
        }
        Ok(may_land)
    }

    /// Those of `ready` that merge with `main` as it is now, as far as that is known. The others go back to
    /// their agents, who need not wait for their turn to hear it.
    async fn still_merge(&mut self, ready: Vec<ReadyEntry>, main: &str) -> Result<Vec<ReadyEntry>, GateError> {
        let mut merge = Vec::new();
        for r in ready {
            let files = self.with_main.with_main(&self.gate.ctx, (&r.attempt, &r.task), main).await;
            if files.is_empty() {
                merge.push(r);
                continue;
            }
            let out = self.gate.committer.conflict((&r.attempt, &r.entry, &r.task), (MAIN, main), &files).await?;
            self.apply_unmerged(&r.entry, &r.task, &r.attempt, out).await?;
        }
        Ok(merge)
    }

    /// The ready (or landing) attempts with their entry and task, in the order they land.
    async fn ready_entries(&self, active: &[GateAttemptRow]) -> Result<Vec<ReadyEntry>, GateError> {
        let store = &self.gate.ctx.store;
        let mut ready = Vec::new();
        for attempt in active.iter().filter(|a| matches!(a.state, AttemptState::Ready | AttemptState::Landing)) {
            let Some(entry) = store.gate_row(attempt.gate_id).await? else { continue };
            let Some(task) = store.task(&attempt.task_id).await? else { continue };
            if entry.state == GateState::Checking && task.state == TaskState::Gate {
                ready.push(ReadyEntry { attempt: attempt.clone(), entry, task });
            }
        }
        ready.sort_by_key(|r| landing_order(&r.attempt, &r.task));
        Ok(ready)
    }

    /// Those of `ready` whose checks still say something about what would land on `main`. The others are
    /// superseded, and their entries start over.
    async fn still_good(&mut self, ready: Vec<ReadyEntry>, main: &str) -> Result<Vec<ReadyEntry>, GateError> {
        let project = self.gate.project().to_owned();
        let committer = std::sync::Arc::clone(&self.gate.committer);
        let mut good = Vec::new();
        for r in ready {
            let branch = repo::task_branch(&r.task);
            let repos = &self.gate.ctx.repos;
            let head = r.attempt.task_head_sha.as_deref().unwrap_or_default();
            let base = r.attempt.base_sha.as_deref().unwrap_or_default();
            let none = MoveDelta::NONE;
            if repo::plan_fingerprint(&self.gate.ctx.settings, &r.task) != r.attempt.plan_fp {
                let why = "the check plan changed after the attempt passed";
                committer.supersede(&r.attempt, "plan_changed", why, none, 0).await?;
            } else if repos.rev(&project, &branch).await?.as_deref() != Some(head) {
                let why = format!("the task branch {branch} moved after the attempt passed");
                committer.supersede(&r.attempt, "task_branch_changed", &why, none, 0).await?;
            } else if !crate::run::gate::attempt::base_on_main(repos, &project, Some(main), base).await? {
                let (cause, why) = move_cause(MoveKind::External, &r.task.id, main);
                committer.supersede(&r.attempt, cause, &why, MoveDelta::of(MoveKind::External), 0).await?;
                self.after_move(&r.entry, &r.task, r.attempt.id, MoveKind::External).await?;
            } else if repos.is_ancestor(&project, head, main).await? {
                // Another branch brought its commits along: its entry ends without an attempt.
                committer.supersede(&r.attempt, "already_on_main", "main has its commits already", none, 0).await?;
            } else {
                good.push(r);
            }
        }
        Ok(good)
    }

    /// The most urgent of `ready` that can be checked on `base` now, if anything is urgent. After a batch
    /// of them failed, only those of one part.
    fn hurry(&self, ready: &[ReadyEntry], base: &str) -> Vec<i64> {
        let can = |r: &&ReadyEntry| {
            let id = r.attempt.id;
            urgent(&r.task)
                && self.clashed.get(&id).is_none_or(|on| on != base)
                && !self.red_batch.as_ref().is_some_and(|red| red.tried.contains(&id))
        };
        let can: Vec<&ReadyEntry> = ready.iter().filter(can).collect();
        let Some(first) = can.first() else { return Vec::new() };
        let with = |r: &&&ReadyEntry| {
            urgency(&r.task) == urgency(&first.task) && self.parting.together(r.attempt.id, first.attempt.id)
        };
        can.iter().filter(with).map(|r| r.attempt.id).collect()
    }

    /// The members of the next batch on `base`, from `ready` in landing order: all that is carried, or
    /// else what is urgent, or else a part of a batch that failed, or else what is new. `beside`: another
    /// batch runs already.
    /// Then those that may take the place of a member that does not fit, for what is new alone: a part and
    /// what is urgent are checked by themselves, and what is carried is all there is of it.
    pub(super) fn next_batch(
        &self,
        ready: &[ReadyEntry],
        base: &str,
        beside: bool,
    ) -> (Vec<ReadyEntry>, Vec<ReadyEntry>) {
        // On a main that fails by itself the parts wait: what repairs it may be among the others, and the one
        // at fault would hide that.
        let is_part = |r: &ReadyEntry| self.parting.is_part(r.attempt.id);
        let hurry = if self.parting.carries_any() { Vec::new() } else { self.hurry(ready, base) };
        let first = if !hurry.is_empty() {
            hurry
        } else if self.red_batch.is_some() && !ready.iter().all(is_part) {
            Vec::new()
        } else {
            self.parting.next(&ready.iter().map(|r| r.attempt.id).collect::<Vec<_>>())
        };
        let new = first.is_empty();
        let mut most = if new { self.group_size } else { first.len() };
        let of = |r: &&ReadyEntry| if new { !is_part(r) } else { first.contains(&r.attempt.id) };
        let mut pool: Vec<&ReadyEntry> = ready.iter().filter(of).collect();
        // What clashed with other members on this very base lets them go first, and then leads. When
        // nothing else is left, one goes alone: the same batch would only clash again. But as long as the
        // others are checked, they may land, and it would have been checked for nothing.
        let clashed_here = |r: &&ReadyEntry| self.clashed.get(&r.attempt.id).is_some_and(|on| on == base);
        let mut spare = if new { most } else { 0 };
        if pool.iter().all(clashed_here) {
            (most, spare) = (1, 0);
            if new && beside {
                return (Vec::new(), Vec::new());
            }
        } else {
            pool.retain(|r| !clashed_here(r));
        }
        let tried = |r: &ReadyEntry| self.red_batch.as_ref().is_some_and(|red| red.tried.contains(&r.attempt.id));
        pool.sort_by_key(|r| (tried(r), !self.clashed.contains_key(&r.attempt.id)));
        let pool: Vec<ReadyEntry> = pool.into_iter().cloned().collect();
        let picks = select_batch(&pool, most.saturating_add(spare), self.gate.ctx.settings.lease_policy);
        let mut members: Vec<ReadyEntry> = picks.into_iter().filter_map(|i| pool.get(i).cloned()).collect();
        let spares = members.split_off(most.min(members.len()));
        (members, spares)
    }

    /// Creates a batch of `members` on `base`, with `spares` for those that do not fit, and spawns its
    /// runner, if a worker has room for it beside `batches`.
    async fn start_batch(
        &mut self,
        (members, spares): (&[ReadyEntry], &[ReadyEntry]),
        active: &[GateAttemptRow],
        batches: &[GateBatchRow],
        base: &str,
    ) -> Result<Lane, GateError> {
        if members.is_empty() {
            return Ok(Lane::Idle);
        }
        let run_id = self.gate.ctx.run_id;
        let tasks = self.gate.ctx.store.open_tasks(run_id).await?;
        let agents = self.gate.ctx.store.agents(run_id).await?;
        let working = self.gate.live.working_on();
        let mut workers = self.build_worker_views(active, false).await?;
        Self::seat_batches(&mut workers, batches);
        let online: HashSet<String> = workers.iter().map(|w| w.id.clone()).collect();
        let reserve = reserve_for(&tasks, &agents, &working, &online, self.gate.ctx.settings.lease_policy);
        // What is urgent takes the room that is kept for agents too.
        let hurry = members.iter().all(|r| urgent(&r.task));
        let needed = if hurry { 1 } else { reserve.saturating_add(1) };
        let avoid = self.batch_avoids.as_deref();
        let Some(worker) = group_host(&workers, needed, avoid).map(|w| w.id.clone()) else {
            self.room_retry = Some(Instant::now() + ROOM_RETRY);
            // Where every worker has a group, no slot is kept free for another one, unless it is urgent and
            // there would be room once the attempts beside that group end.
            let room = |w: &WorkerView| w.takes_group() || (hurry && w.could_take_group());
            return Ok(if workers.iter().any(room) { Lane::Waiting } else { Lane::Idle });
        };
        let new_entry = |(rank, r): (usize, &ReadyEntry)| NewGateBatchEntry {
            gate_id: r.entry.id,
            attempt_id: r.attempt.id,
            task_id: r.task.id.clone(),
            rank: u32::try_from(rank).unwrap_or(u32::MAX),
        };
        let new_entries: Vec<NewGateBatchEntry> = members.iter().enumerate().map(new_entry).collect();
        let spares: Vec<NewGateBatchEntry> = spares.iter().enumerate().map(new_entry).collect();
        let plan_fp = repo::batch_plan_fingerprint(&self.gate.ctx.settings);
        let prefix = format!("gate-batches/{}/", self.gate.project());
        let store = &self.gate.ctx.store;
        let name = repo::new_ulid();
        let made = store.create_gate_batch(run_id, base, &plan_fp, &worker, &prefix, &name, &new_entries).await?;
        let Some(batch) = made else {
            // Refused: a member moved since it was read. Another look reads it again.
            self.room_retry = Some(Instant::now() + ROOM_RETRY);
            return Ok(Lane::Idle);
        };
        if !spares.is_empty() {
            store.gate_batch_spares(batch.id, &spares).await?;
        }
        let entries = store.gate_batch_entries(batch.id).await?;
        self.gate.metrics.record_batch_started();
        self.spawn_batch(batch, entries);
        Ok(Lane::Started)
    }

    /// Ends the back-off of entries whose check failed on an older main: on this one it may pass.
    pub(super) fn forget_red_main(&mut self, main: Option<&str>) {
        let retry_after = &mut self.retry_after;
        self.red_main.retain(|entry, red| {
            let still = Some(red.main.as_str()) == main;
            if !still {
                retry_after.remove(entry);
            }
            still
        });
    }
}
