//! The picking itself: which of those that wait are checked next, on which workers and in which places.

use super::overlap::{is_any_lease, leases_conflict, overlaps_everything};
use super::workers::{WorkerView, no_room_reason, worker_skip_reason};
use super::{PASSED_OVER_MS, PickPlan, RankedEntry, SelectionInput, SelectionOutcome, SkipReason};
use crate::run::first::urgent;
use crate::run::lease::Occupancy;
use andaime_store::lease::{Lease, hard_conflict};
use andaime_store::{TaskRow, TaskState};
use std::collections::HashSet;

/// Whether an occupant lease blocks a waiting gate entry in parallel admission.
///
/// Hard conflicts (serial `files`, `exclusive` scopes) always block. Optimistic write overlap
/// blocks only against another active gate attempt (`TaskState::Gate`), and only where the one that
/// lands second is checked again for nothing (without [`SelectionInput::pooled`]). A running or sent-back writer's optimistic
/// overlap does not block: the gate's verdict binds its own immutable merge tree, dispatch
/// already allows optimistic overlap, and a later landing moves main so the attempt is
/// superseded/retried at its next checkpoint.
fn occupant_blocks(lease: &Lease, holder: &Lease, holder_gate_attempt: bool) -> bool {
    hard_conflict(lease, holder) || (holder_gate_attempt && leases_conflict(lease, holder))
}

/// Picks at most one attempt per free slot: leases without a conflict between them (nor, without
/// [`SelectionInput::pooled`], an overlap), bounded
/// head-of-line protection (at most the first lease-admissible waiting entry that could not be
/// selected this pass; never a transitive cascade of skipped entries), worker admission with
/// headroom/call width and at most `max_attempts` per worker, spread over the workers first.
/// Optimistic overlap with a running
/// or sent-back writer does not block; hard conflicts do, and so does overlap with another gate
/// attempt unless `pooled`.
/// An entry that gate attempts have kept out for [`PASSED_OVER_MS`] keeps its turn too, however
/// broad its lease: those attempts end soon, and then it runs. What is [`urgent`] keeps its turn at once,
/// and takes the room that is kept for agents.
/// In serial mode (`serial == true`) only the legacy head is tried, without age promotion or
/// occupancy blocking, preserving the legacy head/backoff order while still honoring worker
/// admission (headroom and call width).
pub fn select_entries(input: &SelectionInput<'_>, call_width: impl Fn(&TaskRow) -> u32) -> SelectionOutcome {
    if input.ranked.is_empty() || input.free_slots.is_empty() {
        return SelectionOutcome::default();
    }
    if input.serial {
        return pick_head(input, call_width);
    }
    let mut pass = Pass::new(input);
    for (index, ranked) in input.ranked.iter().enumerate() {
        if let Err(reason) = pass.take(index, ranked, &call_width) {
            pass.outcome.skips.push((ranked.entry.id, reason));
        }
    }
    pass.outcome
}

/// The serial pass: the first in the line gets the first free slot, or nobody does.
fn pick_head(input: &SelectionInput<'_>, call_width: impl Fn(&TaskRow) -> u32) -> SelectionOutcome {
    let mut outcome = SelectionOutcome::default();
    let (Some(head), Some(&slot)) = (input.ranked.first(), input.free_slots.first()) else { return outcome };
    match worker_for_head(input, head, call_width) {
        Ok(worker) => outcome.picks.push(PickPlan { entry_index: 0, worker, slot }),
        Err(reason) => outcome.skips.push((head.entry.id, reason)),
    }
    outcome
}

/// The first worker with room for the head, or why it has to wait.
fn worker_for_head(
    input: &SelectionInput<'_>,
    head: &RankedEntry,
    call_width: impl Fn(&TaskRow) -> u32,
) -> Result<String, SkipReason> {
    if input.retry_blocked.contains(&head.entry.id) {
        return Err(SkipReason::RetryBackoff);
    }
    let width = call_width(&head.task);
    let needed = input.reserve.saturating_add(width);
    let candidates: Vec<&WorkerView> = input.workers.iter().filter(|w| !w.full()).collect();
    if candidates.is_empty() {
        return Err(worker_skip_reason(input.workers));
    }
    let with_room = candidates.iter().find(|w| w.free() >= needed);
    with_room.map(|w| w.id.clone()).ok_or_else(|| no_room_reason(&candidates, width, needed))
}

/// The leases of the tasks that are at work, but for those of the waiting entries and the read-only ones.
#[derive(Default)]
struct Held {
    /// Of other gate attempts.
    at_the_gate: Vec<Lease>,
    elsewhere: Vec<Lease>,
}

impl Held {
    fn of(input: &SelectionInput<'_>) -> Self {
        let candidate_ids: HashSet<&str> = input.ranked.iter().map(|r| r.task.id.as_str()).collect();
        let paused_refs: HashSet<&str> = input.paused_agents.iter().map(String::as_str).collect();
        let occ = Occupancy::of_paused(input.tasks, paused_refs, input.working, input.policy);
        let mut held = Self::default();
        for task in input.tasks {
            let gate = task.state == TaskState::Gate;
            if (gate && candidate_ids.contains(task.id.as_str())) || !occ.occupies(task) {
                continue;
            }
            let lease = occ.lease(task);
            if lease.read_only {
                continue;
            }
            if gate { held.at_the_gate.push(lease) } else { held.elsewhere.push(lease) }
        }
        held
    }
}

/// What an entry takes if it is picked.
struct Wants {
    lease: Lease,
    /// Whether that is any file ([`is_any_lease`]).
    any: bool,
    /// The calls it makes at once.
    width: u32,
    /// How many have to be free on its worker for that.
    needed: u32,
    /// Whether it keeps its turn against attempts that run: it is urgent, or they kept it out for too long.
    its_turn: bool,
    /// A head whose call width exceeds every eligible worker's total capacity can never be
    /// admitted while those workers are the pool; it must not keep its turn as head waiter
    /// against lower overlapping entries (reserve may go away, width is fixed).
    can_ever_fit: bool,
}

impl Wants {
    fn of(ranked: &RankedEntry, input: &SelectionInput<'_>, width: u32) -> Self {
        let lease = Lease::of_task(&ranked.task, input.policy);
        let urgent = urgent(&ranked.task);
        Self {
            any: is_any_lease(&lease),
            lease,
            width,
            needed: if urgent { width } else { input.reserve.saturating_add(width) },
            its_turn: urgent || ranked.waited_ms >= PASSED_OVER_MS,
            can_ever_fit: input.workers.iter().any(|w| w.capacity >= width),
        }
    }
}

/// One pass over those that wait, in their order.
struct Pass<'a> {
    input: &'a SelectionInput<'a>,
    held: Held,
    outcome: SelectionOutcome,
    /// The leases of those picked, and whether each is any file.
    selected: Vec<(Lease, bool)>,
    /// The workers as this pass leaves them: an attempt picked for one counts for the next.
    workers: Vec<WorkerView>,
    /// Bounded head-of-line: at most one waiting entry keeps its turn against overlapping lower
    /// entries. Entries blocked in flight are waiting for a holder (not a peer) and never become
    /// blockers; entries skipped as HeadOfLine are never pushed either, so the blocker set cannot
    /// grow transitively. An any-file/empty-prefix lease would overlap every later entry, so it
    /// is never allowed to freeze the queue as the single head waiter.
    head_waiter: Option<Lease>,
    /// The first entry that gate attempts kept out for too long. It may be broad: the attempts it
    /// waits for end within minutes, so the queue it holds up moves again soon.
    passed_over: Option<Lease>,
}

impl<'a> Pass<'a> {
    fn new(input: &'a SelectionInput<'a>) -> Self {
        Self {
            input,
            held: Held::of(input),
            outcome: SelectionOutcome::default(),
            selected: Vec::new(),
            workers: input.workers.to_vec(),
            head_waiter: None,
            passed_over: None,
        }
    }

    /// Picks the entry, or says why it has to wait.
    fn take(
        &mut self,
        index: usize,
        ranked: &RankedEntry,
        call_width: impl Fn(&TaskRow) -> u32,
    ) -> Result<(), SkipReason> {
        let Some(&slot) = self.input.free_slots.get(self.outcome.picks.len()) else {
            return Err(SkipReason::SlotsFull);
        };
        if self.input.retry_blocked.contains(&ranked.entry.id) {
            return Err(SkipReason::RetryBackoff);
        }
        let wants = Wants::of(ranked, self.input, call_width(&ranked.task));
        self.fits_with_held(&wants)?;
        self.fits_with_selected(&wants)?;
        if self.head_waiter.iter().chain(&self.passed_over).any(|head| self.clash(&wants.lease, head)) {
            return Err(SkipReason::HeadOfLine);
        }
        let worker = self.seat(&wants)?;
        self.outcome.picks.push(PickPlan { entry_index: index, worker, slot });
        self.selected.push((wants.lease, wants.any));
        Ok(())
    }

    /// Whether two entries are not checked at the same time.
    fn clash(&self, a: &Lease, b: &Lease) -> bool {
        if self.input.pooled { hard_conflict(a, b) } else { leases_conflict(a, b) }
    }

    /// Whether nobody at work is in its way. If gate attempts alone are, it may keep its turn.
    fn fits_with_held(&mut self, wants: &Wants) -> Result<(), SkipReason> {
        let lease = &wants.lease;
        let hard_other = self.held.elsewhere.iter().any(|o| occupant_blocks(lease, o, false));
        let hard_gate = self.held.at_the_gate.iter().any(|g| hard_conflict(lease, g));
        let gate_overlap = self.held.at_the_gate.iter().any(|g| occupant_blocks(lease, g, !self.input.pooled));
        if !hard_other && !gate_overlap {
            return Ok(());
        }
        if !hard_other && self.passed_over.is_none() && wants.can_ever_fit && wants.its_turn {
            self.passed_over = Some(lease.clone());
        }
        Err(if hard_other || hard_gate {
            SkipReason::LeaseOverlapInFlight
        } else {
            SkipReason::LeaseOverlapInFlightMergeRisk
        })
    }

    /// Whether nobody picked before it is in its way.
    fn fits_with_selected(&mut self, wants: &Wants) -> Result<(), SkipReason> {
        let Some((_, any)) = self.selected.iter().find(|(lease, _)| self.clash(&wants.lease, lease)) else {
            return Ok(());
        };
        let reason = if wants.any || *any { SkipReason::EmptyLease } else { SkipReason::OverlapSelected };
        self.keep_turn(wants);
        Err(reason)
    }

    /// Gives it a place on the worker with the least to do that has room for it.
    fn seat(&mut self, wants: &Wants) -> Result<String, SkipReason> {
        let candidates: Vec<&WorkerView> = self.workers.iter().filter(|w| !w.full()).collect();
        let with_room = candidates.iter().filter(|w| w.free() >= wants.needed);
        let Some(best) = with_room.min_by(|a, b| a.load().cmp(&b.load())).map(|w| w.id.clone()) else {
            let reason = if candidates.is_empty() {
                worker_skip_reason(self.input.workers)
            } else {
                no_room_reason(&candidates, wants.width, wants.needed)
            };
            self.keep_turn(wants);
            return Err(reason);
        };
        if let Some(taken) = self.workers.iter_mut().find(|w| w.id == best) {
            taken.attempts = taken.attempts.saturating_add(1);
            taken.busy = taken.busy.saturating_add(wants.width);
        }
        Ok(best)
    }

    /// It waits for room or for one that was picked: nothing after it that overlaps it is picked first, if it is
    /// the first to wait like that.
    fn keep_turn(&mut self, wants: &Wants) {
        if self.head_waiter.is_none() && wants.can_ever_fit && !overlaps_everything(&wants.lease) {
            self.head_waiter = Some(wants.lease.clone());
        }
    }
}
