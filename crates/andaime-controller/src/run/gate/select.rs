//! Pure gate selection: ranking waiting entries and picking pairwise-disjoint attempts and
//! workers. No I/O: every input is a snapshot, so the policy is unit-tested directly.

use crate::run::dispatch::priority_of;
use crate::run::first::{urgency, urgent};
use crate::run::lease::Occupancy;
use crate::run::prove::ahead;
use andaime_agent::Priority;
use andaime_store::lease::{Lease, LeasePolicy, Scope, hard_conflict, merge_risk};
use andaime_store::{AgentRow, AgentState, AttemptCarry, AttemptState, GateAttemptRow, GateRow, TaskRow, TaskState};
use std::cmp::Reverse;
use std::collections::HashSet;

/// Entries waiting this long gain one priority band (parallel mode only; serial keeps today's
/// order exactly).
pub const AGE_PROMOTE_MS: i64 = 30 * 60 * 1000;

/// An entry that other gate attempts have kept out for this long keeps its turn: nothing that
/// overlaps it starts before it. Attempts end within minutes, so a longer wait means that new ones
/// keep taking its place.
pub const PASSED_OVER_MS: i64 = 10 * 60 * 1000;

/// A waiting entry with its task, how many ready tasks its lease blocks and how long it waits.
#[derive(Clone, Debug, PartialEq)]
pub struct RankedEntry {
    pub entry: GateRow,
    pub task: TaskRow,
    pub blocked: usize,
    pub waited_ms: i64,
}

/// Why a waiting entry was not picked in a pass (counted in metrics).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SkipReason {
    /// Hard conflict (serial files, exclusive resource/path) with an occupant now holding a lease.
    LeaseOverlapInFlight,
    /// Optimistic write overlap with another active gate attempt (never with a running writer).
    LeaseOverlapInFlightMergeRisk,
    OverlapSelected,
    HeadOfLine,
    EmptyLease,
    RetryBackoff,
    NoWorker,
    WorkerHeadroom,
    WorkerCapacity,
    WorkersFull,
    SlotsFull,
}

/// A worker as gate admission sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerView {
    pub id: String,
    /// Slots, else CPUs, else 1; `u32::MAX` when the exec reports none (legacy tests).
    pub capacity: u32,
    /// max(reported running, store open execs).
    pub busy: u32,
    /// What it has to run, in percent of what its processors can ([`super::GateWorker::pressure`]).
    pub pressure: u32,
    /// The attempts of this project that run on this worker, with what its groups take
    /// ([`WorkerView::seat_group`]).
    pub attempts: u32,
    /// The groups it checks.
    pub groups: u32,
    /// The most attempts of this project it may run at once (`gate_per_worker`).
    pub max_attempts: u32,
    pub cleanup: bool,
}

impl WorkerView {
    /// Whether it takes no attempt beside those it runs.
    #[must_use]
    pub fn full(&self) -> bool {
        self.attempts >= self.max_attempts.max(1)
    }

    /// What a group takes of the attempts a worker may run: half of them. Its checks are the long ones,
    /// and they take all processors there are.
    fn group_seats(&self) -> u32 {
        self.max_attempts.max(1).div_ceil(2)
    }

    /// Counts a group that is checked here.
    pub fn seat_group(&mut self) {
        self.attempts = self.attempts.saturating_add(self.group_seats());
        self.groups = self.groups.saturating_add(1);
    }

    /// Whether another group may be checked here, once there is room: a second one only where both fit.
    /// Seen live: two on one worker, and it had 2 of its 28 GB left.
    #[must_use]
    pub fn takes_group(&self) -> bool {
        self.groups == 0 || self.attempts.saturating_add(self.group_seats()) <= self.max_attempts
    }

    /// Whether another group could be checked here if no attempt were.
    #[must_use]
    pub fn could_take_group(&self) -> bool {
        self.groups == 0 || self.groups.saturating_add(1).saturating_mul(self.group_seats()) <= self.max_attempts
    }

    /// The order workers are tried in: those with the fewest attempts, then those whose processors have the
    /// least to do, then those with the fewest calls. Most calls wait for something else, so they come last.
    #[must_use]
    pub fn load(&self) -> (u32, u32, u128, &str) {
        let calls = u128::from(self.busy) * 1_000_000 / u128::from(self.capacity.max(1));
        (self.attempts, self.pressure / 50, calls, &self.id)
    }
}

/// Nothing new is checked on a worker with more to run than this, in percent of what its processors can.
/// Seen live: ten long checks shared six workers, each took 20 minutes instead of 7, tests in them ran out of
/// their time, and those checks ran twice.
const BUSY: u32 = 150;
/// A check shows in that number only after this time. Until then the next one goes to another worker, but for
/// one that has less to run than half of what it can.
const SHOWS_MS: i64 = 90_000;
const HALF: u32 = 50;

/// Takes out of `workers` those that have enough to do ([`BUSY`]). `running`: the worker and the age of each
/// attempt of this run that runs, in milliseconds. Returns whether there are any. Where all have, the run has one
/// check at a time: what keeps them busy may be somebody else's. Of what is given out at once, a worker with
/// [`HALF`] to do takes one.
pub fn leave_busy(workers: &mut Vec<WorkerView>, running: &[(&str, i64)]) -> bool {
    let new = |w: &WorkerView| running.iter().any(|(id, age)| *id == w.id && *age < SHOWS_MS);
    let busy = |w: &WorkerView| w.pressure > BUSY || (w.pressure >= HALF && new(w));
    for w in workers.iter_mut().filter(|w| w.pressure >= HALF) {
        w.max_attempts = w.max_attempts.min(w.attempts.saturating_add(1));
    }
    if !workers.iter().any(busy) || (workers.iter().all(busy) && running.is_empty()) {
        return false;
    }
    workers.retain(|w| !busy(w));
    true
}

/// The worker for the checks of a group: one with room for `needed` calls, and the one with the fewest
/// groups; `avoid` only when no other has room.
#[must_use]
pub fn group_host<'a>(workers: &'a [WorkerView], needed: u32, avoid: Option<&str>) -> Option<&'a WorkerView> {
    workers
        .iter()
        .filter(|w| !w.full() && w.takes_group() && w.capacity.saturating_sub(w.busy) >= needed)
        .min_by_key(|w| (Some(w.id.as_str()) == avoid, w.groups, w.load()))
}

/// One pick: the entry (index into the ranked list), its worker and slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickPlan {
    pub entry_index: usize,
    pub worker: String,
    pub slot: u32,
}

/// The result of one selection pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionOutcome {
    pub picks: Vec<PickPlan>,
    pub skips: Vec<(i64, SkipReason)>,
}

/// Inputs of [`select_entries`].
pub struct SelectionInput<'a> {
    pub ranked: &'a [RankedEntry],
    /// Every task of the run (candidate tasks are in `ranked`; every other task that occupies a
    /// lease blocks a candidate).
    pub tasks: &'a [TaskRow],
    /// Paused or stopped agent ids (their Running tasks hold nothing unless a live session
    /// works on them).
    pub paused_agents: &'a HashSet<String>,
    /// Task ids a live session still works on.
    pub working: &'a HashSet<String>,
    pub policy: LeasePolicy,
    pub workers: &'a [WorkerView],
    pub free_slots: &'a [u32],
    /// 1 when any task of the run is Ready or SentBack (reserve a slot for agent work), else 0.
    pub reserve: u32,
    /// True when the effective cap is 1 (serial driver parity).
    pub serial: bool,
    /// Gate ids still in retry backoff.
    pub retry_blocked: &'a HashSet<i64>,
    /// Whether what passes stays passed when main moves ([`super::pooled`]). Then optimistic
    /// overlap keeps no two attempts apart: whichever lands first, the other keeps its checks.
    pub pooled: bool,
}

fn bump_priority(priority: Priority) -> Priority {
    match priority {
        Priority::Improve => Priority::Normal,
        Priority::Normal => Priority::Path,
        Priority::Path | Priority::Control => Priority::Control,
    }
}

/// How many Ready or SentBack tasks with a lease are hard-blocked by `holder` under `policy`:
/// legacy serial files, `exclusive` scopes and serial tasks waiting on optimistic writes count;
/// optimistic-only overlaps do not.
#[must_use]
pub fn blocked_ready(holder: &TaskRow, tasks: &[TaskRow], policy: LeasePolicy) -> usize {
    let h = Lease::of_task(holder, policy);
    if h.read_only {
        return 0;
    }
    tasks
        .iter()
        .filter(|t| {
            t.id != holder.id && matches!(t.state, TaskState::Ready | TaskState::SentBack) && {
                let l = Lease::of_task(t, policy);
                !l.read_only && hard_conflict(&h, &l)
            }
        })
        .count()
}

/// Ranks waiting entries: what is [`urgent`] first, then one-shot sibling-loss promotion, effective
/// priority (aged one band when `age_promote`), most ready work blocked, then oldest entry id.
/// Deterministic.
#[must_use]
pub fn rank_waiting(
    entries: &[GateRow],
    tasks: &[TaskRow],
    promoted: &HashSet<i64>,
    now_ms: i64,
    age_promote: bool,
    policy: LeasePolicy,
) -> Vec<RankedEntry> {
    let mut ranked: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            let task = tasks.iter().find(|t| t.id == entry.task_id)?.clone();
            let is_promoted = promoted.contains(&entry.id);
            let waited_ms = now_ms.saturating_sub(entry.entered_at);
            let mut priority = priority_of(&task.priority);
            if age_promote && !is_promoted && waited_ms >= AGE_PROMOTE_MS {
                priority = bump_priority(priority);
            }
            let blocked = blocked_ready(&task, tasks, policy);
            let key = (Reverse(urgency(&task)), Reverse(is_promoted), priority, Reverse(blocked), entry.id);
            Some((key, RankedEntry { entry: entry.clone(), task, blocked, waited_ms }))
        })
        .collect();
    ranked.sort_by_key(|(key, _)| *key);
    ranked.into_iter().map(|(_, ranked)| ranked).collect()
}

/// The legacy serial choice: a `checking` entry first (lowest id), else the most [`urgent`] queued
/// entry, then the one with the highest priority, then the most ready tasks its lease blocks, then the
/// oldest entry id.
#[must_use]
pub fn choose_next(rows: Vec<GateRow>, tasks: &[TaskRow], policy: LeasePolicy) -> Option<GateRow> {
    let mut waiting: Vec<GateRow> = rows
        .into_iter()
        .filter(|g| matches!(g.state, andaime_store::GateState::Queued | andaime_store::GateState::Checking))
        .filter(|g| !tasks.iter().any(|t| t.id == g.task_id && ahead::waits(t, tasks)))
        .collect();
    if waiting.iter().any(|g| g.state == andaime_store::GateState::Checking) {
        waiting.retain(|g| g.state == andaime_store::GateState::Checking);
        waiting.sort_by_key(|g| g.id);
        return waiting.into_iter().next();
    }
    waiting.sort_by_key(|g| {
        let task = tasks.iter().find(|t| t.id == g.task_id);
        let priority = task.map_or(Priority::Normal, |t| priority_of(&t.priority));
        let blocked = task.map_or(0, |t| blocked_ready(t, tasks, policy));
        (Reverse(task.map_or(0, urgency)), priority, Reverse(blocked), g.id)
    });
    waiting.into_iter().next()
}

/// Whether a normalized path entry names every path (empty after trimming, `\` -> `/` and
/// stripping leading `./`). A non-research task with empty `files` is `Scope::Any`; an explicit
/// empty `files` entry has the same meaning for `allows_path` and `Scope::overlaps`.
fn empty_path_scope(raw: &str) -> bool {
    let mut path = raw.trim().replace('\\', "/");
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.to_owned();
    }
    path.is_empty()
}

/// Whether a lease is "any file": a non-read-only lease that covers every path (empty `files`,
/// an explicit `Scope::Any`, or an empty path entry). Read-only research leases hold no writes
/// and never conflict, so they are not "any file". Empty-prefix wildcards such as `**` or
/// `*.py` are not any-file leases either: they follow [`Scope::overlaps`] conservatively and
/// only overlap the paths that rule says they do. Such an any-file lease runs alone and is
/// never batched with another entry.
#[must_use]
pub fn is_any_lease(lease: &Lease) -> bool {
    if lease.read_only {
        return false;
    }
    lease.writes.is_empty()
        || lease.writes.iter().any(|s| match s {
            Scope::Any => true,
            Scope::Path { raw, .. } => empty_path_scope(raw),
            Scope::Resource { .. } => false,
        })
}

/// Whether a lease overlaps every other lease under the conservative scope rule (an any-file
/// lease or a wildcard with an empty literal prefix such as `**` or `*.py`). Such an entry must
/// never become the single bounded head-of-line blocker: it would freeze the whole queue.
fn overlaps_everything(lease: &Lease) -> bool {
    !lease.read_only
        && (is_any_lease(lease)
            || lease.writes.iter().any(|s| match s {
                Scope::Any => true,
                Scope::Path { prefix, .. } => prefix.is_empty(),
                Scope::Resource { .. } => false,
            }))
}

/// Whether two gate attempts overlap for parallelism: never speculative checks of overlapping
/// leases. `hard_conflict` covers serial globs, `exclusive` paths and resources; `merge_risk`
/// covers optimistic write overlaps; an any-file lease overlaps everything. Read-only work never
/// conflicts.
#[must_use]
pub fn leases_conflict(a: &Lease, b: &Lease) -> bool {
    if a.read_only || b.read_only {
        return false;
    }
    if is_any_lease(a) || is_any_lease(b) {
        return true;
    }
    hard_conflict(a, b) || merge_risk(a, b)
}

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

fn worker_skip_reason(workers: &[WorkerView]) -> SkipReason {
    if !workers.is_empty() && workers.iter().all(|w| w.attempts > 0 && w.full()) {
        return SkipReason::WorkersFull;
    }
    SkipReason::NoWorker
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
    let mut outcome = SelectionOutcome::default();
    if input.ranked.is_empty() || input.free_slots.is_empty() {
        return outcome;
    }
    if input.serial {
        let Some(head) = input.ranked.first() else { return outcome };
        if input.retry_blocked.contains(&head.entry.id) {
            outcome.skips.push((head.entry.id, SkipReason::RetryBackoff));
            return outcome;
        }
        let width = call_width(&head.task);
        let needed = input.reserve.saturating_add(width);
        let candidates: Vec<&WorkerView> = input.workers.iter().filter(|w| !w.full()).collect();
        if candidates.is_empty() {
            outcome.skips.push((head.entry.id, worker_skip_reason(input.workers)));
            return outcome;
        }
        if let Some(worker) = candidates.iter().copied().find(|w| w.capacity.saturating_sub(w.busy) >= needed)
            && let Some(&slot) = input.free_slots.first()
        {
            outcome.picks.push(PickPlan { entry_index: 0, worker: worker.id.clone(), slot });
        } else {
            let reason = candidates
                .iter()
                .find_map(|w| {
                    let available = w.capacity.saturating_sub(w.busy);
                    if available < width {
                        Some(SkipReason::WorkerCapacity)
                    } else if available < needed {
                        Some(SkipReason::WorkerHeadroom)
                    } else {
                        None
                    }
                })
                .unwrap_or(SkipReason::WorkerHeadroom);
            outcome.skips.push((head.entry.id, reason));
        }
        return outcome;
    }

    let candidate_ids: HashSet<&str> = input.ranked.iter().map(|r| r.task.id.as_str()).collect();
    let paused_refs: HashSet<&str> = input.paused_agents.iter().map(String::as_str).collect();
    let occ = Occupancy::of_paused(input.tasks, paused_refs, input.working, input.policy);
    let mut gate_leases: Vec<Lease> = Vec::new();
    let mut other_leases: Vec<Lease> = Vec::new();
    for task in input.tasks {
        if task.state == TaskState::Gate && candidate_ids.contains(task.id.as_str()) {
            continue;
        }
        if !occ.occupies(task) {
            continue;
        }
        let lease = occ.lease(task);
        if lease.read_only {
            continue;
        }
        if task.state == TaskState::Gate {
            gate_leases.push(lease);
        } else {
            other_leases.push(lease);
        }
    }

    let clash = |a: &Lease, b: &Lease| if input.pooled { hard_conflict(a, b) } else { leases_conflict(a, b) };
    let mut selected: Vec<(Lease, bool)> = Vec::new();
    // The workers as this pass leaves them: an attempt picked for one counts for the next.
    let mut workers = input.workers.to_vec();
    // Bounded head-of-line: at most one waiting entry keeps its turn against overlapping lower
    // entries. Entries blocked in flight are waiting for a holder (not a peer) and never become
    // blockers; entries skipped as HeadOfLine are never pushed either, so the blocker set cannot
    // grow transitively. An any-file/empty-prefix lease would overlap every later entry, so it
    // is never allowed to freeze the queue as the single head waiter.
    let mut head_waiter: Option<Lease> = None;
    // The first entry that gate attempts kept out for too long. It may be broad: the attempts it
    // waits for end within minutes, so the queue it holds up moves again soon.
    let mut passed_over: Option<Lease> = None;

    for (idx, ranked) in input.ranked.iter().enumerate() {
        let gate_id = ranked.entry.id;
        if outcome.picks.len() >= input.free_slots.len() {
            outcome.skips.push((gate_id, SkipReason::SlotsFull));
            continue;
        }
        if input.retry_blocked.contains(&gate_id) {
            outcome.skips.push((gate_id, SkipReason::RetryBackoff));
            continue;
        }
        let lease = Lease::of_task(&ranked.task, input.policy);
        let any = is_any_lease(&lease);
        let width = call_width(&ranked.task);
        let urgent = urgent(&ranked.task);
        let needed = if urgent { width } else { input.reserve.saturating_add(width) };
        // A head whose call width exceeds every eligible worker's total capacity can never be
        // admitted while those workers are the pool; it must not keep its turn as head waiter
        // against lower overlapping entries (reserve may go away, width is fixed).
        let can_ever_fit = input.workers.iter().any(|w| w.capacity >= width);
        let can_block_followers = || head_waiter.is_none() && can_ever_fit && !overlaps_everything(&lease);
        let hard_other = other_leases.iter().any(|o| occupant_blocks(&lease, o, false));
        let hard_gate = gate_leases.iter().any(|g| hard_conflict(&lease, g));
        let gate_overlap = gate_leases.iter().any(|g| occupant_blocks(&lease, g, !input.pooled));
        if hard_other || gate_overlap {
            let reason = if hard_other || hard_gate {
                SkipReason::LeaseOverlapInFlight
            } else {
                SkipReason::LeaseOverlapInFlightMergeRisk
            };
            outcome.skips.push((gate_id, reason));
            let its_turn = urgent || ranked.waited_ms >= PASSED_OVER_MS;
            if !hard_other && passed_over.is_none() && can_ever_fit && its_turn {
                passed_over = Some(lease);
            }
            continue;
        }
        if let Some((_, sel_any)) = selected.iter().find(|(sel, _)| clash(&lease, sel)) {
            let reason = if any || *sel_any { SkipReason::EmptyLease } else { SkipReason::OverlapSelected };
            outcome.skips.push((gate_id, reason));
            if can_block_followers() {
                head_waiter = Some(lease);
            }
            continue;
        }
        if head_waiter.iter().chain(&passed_over).any(|head| clash(&lease, head)) {
            outcome.skips.push((gate_id, SkipReason::HeadOfLine));
            continue;
        }

        let candidates: Vec<&WorkerView> = workers.iter().filter(|w| !w.full()).collect();
        if candidates.is_empty() {
            let reason = worker_skip_reason(input.workers);
            outcome.skips.push((gate_id, reason));
            if can_block_followers() {
                head_waiter = Some(lease);
            }
            continue;
        }
        let best = candidates
            .iter()
            .filter(|w| w.capacity.saturating_sub(w.busy) >= needed)
            .min_by(|a, b| a.load().cmp(&b.load()))
            .map(|w| w.id.clone());
        let Some(best) = best else {
            let reason = candidates
                .iter()
                .find_map(|w| {
                    let available = w.capacity.saturating_sub(w.busy);
                    if available < width {
                        Some(SkipReason::WorkerCapacity)
                    } else if available < needed {
                        Some(SkipReason::WorkerHeadroom)
                    } else {
                        None
                    }
                })
                .unwrap_or(SkipReason::WorkerHeadroom);
            outcome.skips.push((gate_id, reason));
            if can_block_followers() {
                head_waiter = Some(lease);
            }
            continue;
        };
        let slot = input.free_slots.get(outcome.picks.len()).copied();
        let Some(slot) = slot else { continue };
        if let Some(taken) = workers.iter_mut().find(|w| w.id == best) {
            taken.attempts = taken.attempts.saturating_add(1);
            taken.busy = taken.busy.saturating_add(width);
        }
        outcome.picks.push(PickPlan { entry_index: idx, worker: best, slot });
        selected.push((lease, any));
    }
    outcome
}

/// One individually passed, ready attempt with its gate entry and task, for batch selection.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadyEntry {
    pub attempt: GateAttemptRow,
    pub entry: GateRow,
    pub task: TaskRow,
}

/// How many times the entry behind `attempt` was checked for nothing because another landing of
/// this run moved main first. An attempt inherits its entry's count.
#[must_use]
pub fn sibling_losses(attempt: &GateAttemptRow) -> u32 {
    attempt.moves.saturating_sub(attempt.external_moves)
}

/// The order ready attempts land in and join a batch in: what is [`urgent`] first, then whoever lost
/// most often to another landing, so that no entry loses for ever, then priority, then whoever is ready
/// longest.
#[must_use]
pub fn landing_order(attempt: &GateAttemptRow, task: &TaskRow) -> (Reverse<u32>, Reverse<u32>, Priority, i64, i64) {
    (
        Reverse(urgency(task)),
        Reverse(sibling_losses(attempt)),
        priority_of(&task.priority),
        attempt.ready_at.unwrap_or(i64::MAX),
        attempt.gate_id,
    )
}

/// Whether overlap keeps two gate attempts out of one batch. Hard conflicts always do. Optimistic
/// write overlap does not: git finds a conflict in the text while it merges the members, and the
/// checks of the combined tree find the rest. The legacy policy has no optimistic writes.
fn batch_conflict(a: &Lease, b: &Lease, policy: LeasePolicy) -> bool {
    match policy {
        LeasePolicy::Legacy => leases_conflict(a, b),
        LeasePolicy::Optimistic => hard_conflict(a, b),
    }
}

/// Picks the members of one batch from `ready`, which is in the order they should land: the first,
/// and each later one that has no [`batch_conflict`] with those before it, up to `max`. Returns
/// indices into `ready`; none only when it is empty.
#[must_use]
pub fn select_batch(ready: &[ReadyEntry], max: usize, policy: LeasePolicy) -> Vec<usize> {
    let mut selected: Vec<(usize, Lease)> = Vec::new();
    for (idx, r) in ready.iter().enumerate() {
        if selected.len() >= max.max(1) {
            break;
        }
        let lease = Lease::of_task(&r.task, policy);
        if !selected.iter().any(|(_, other)| batch_conflict(&lease, other, policy)) {
            selected.push((idx, lease));
        }
    }
    selected.into_iter().map(|(idx, _)| idx).collect()
}

/// The counters a new attempt of an entry inherits from its latest attempt.
///
/// `failures` and `no_verdicts` are streaks ("in a row"), not lifetime totals: an infra failure
/// count is carried only across consecutive attempts that themselves ended as `infra`, and an
/// audit no-verdict count is cleared once the latest attempt recorded an audit verdict. Move and
/// audit totals stay cumulative history (the external-move hold intentionally counts them).
#[must_use]
pub fn carry_for_next(latest: Option<&GateAttemptRow>) -> AttemptCarry {
    let Some(row) = latest else { return AttemptCarry::default() };
    let mut carry = AttemptCarry::from_latest(Some(row));
    if !(row.state == AttemptState::Superseded && row.cause == "infra") {
        carry.failures = 0;
    }
    let no_verdict_hold = row.state == AttemptState::Held && row.cause == "audit_no_verdict";
    let verdict = row.checks.iter().any(|c| {
        c.name == "audit" && (matches!(c.state.as_str(), "pass" | "skipped") || (c.state == "fail" && !no_verdict_hold))
    });
    if verdict {
        carry.no_verdicts = 0;
    }
    carry
}

/// The call width one attempt reserves on its worker: 2 when a project done-test is configured
/// and differs (trimmed) from the task's own done-test (audit and project done-test overlap),
/// else 1.
#[must_use]
pub fn call_width_for(project_done_test: Option<&str>, task: &TaskRow) -> u32 {
    let Some(project) = project_done_test.map(str::trim).filter(|t| !t.is_empty()) else { return 1 };
    if task.data.done_test.trim() == project { 1 } else { 2 }
}

/// Whether a run has runnable task work waiting on an agent slot (reserve one worker slot for
/// it). A `Ready`/`SentBack` task is runnable only when no live session works on it, its owner
/// is not paused or stopped, no active holder hard-conflicts its lease, and an idle agent that
/// could take it sits on an online worker. A ready task lease-blocked by a gate entry therefore
/// reserves nothing, so a one-slot worker cannot deadlock between the gate and dispatch.
#[must_use]
pub fn reserve_for(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    working: &HashSet<String>,
    online: &HashSet<String>,
    policy: LeasePolicy,
) -> u32 {
    let occ = Occupancy::of(tasks, agents, working, policy);
    let paused: HashSet<&str> = agents
        .iter()
        .filter(|a| matches!(a.state, AgentState::Paused | AgentState::Stopped))
        .map(|a| a.id.as_str())
        .collect();
    let idle: Vec<&AgentRow> = agents
        .iter()
        .filter(|a| a.state == AgentState::Idle && a.task_id.is_none())
        .filter(|a| a.worker_id.as_ref().is_some_and(|w| online.contains(w)))
        .collect();
    let runnable = tasks.iter().any(|t| {
        matches!(t.state, TaskState::Ready | TaskState::SentBack)
            && !working.contains(&t.id)
            && !t.owner.as_deref().is_some_and(|owner| paused.contains(owner))
            && occ.conflict(t).is_none()
            && idle.iter().any(|a| match (t.state, t.owner.as_deref()) {
                (TaskState::SentBack, Some(owner)) => a.id == owner,
                _ => a.cluster == t.cluster,
            })
    });
    u32::from(runnable)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use andaime_store::{GateState, LeaseMode, TaskData};

    const NOW: i64 = 10_000_000;

    pub(in crate::run::gate) fn task(id: &str, state: TaskState, files: &[&str], priority: &str) -> TaskRow {
        TaskRow {
            id: id.into(),
            run_id: 1,
            seq: 1,
            cluster: "build".into(),
            title: id.into(),
            kind: "build".into(),
            priority: priority.into(),
            state,
            owner: None,
            updated_at: 0,
            deps: Vec::new(),
            data: TaskData { files: files.iter().map(|f| (*f).to_owned()).collect(), ..TaskData::default() },
        }
    }

    fn gate(id: i64, task_id: &str, entered_at: i64) -> GateRow {
        GateRow {
            id,
            run_id: 1,
            task_id: task_id.into(),
            entered_at,
            started_at: None,
            done_at: None,
            state: GateState::Queued,
            checks: Vec::new(),
            reason: String::new(),
            commit_sha: None,
            checks_commit_sha: None,
            checks_tree_sha: None,
        }
    }

    fn worker(id: &str, capacity: u32, busy: u32) -> WorkerView {
        let id = id.into();
        WorkerView { id, capacity, busy, pressure: 0, attempts: 0, groups: 0, max_attempts: 1, cleanup: true }
    }

    #[test]
    fn a_busy_worker_gets_no_new_check_and_one_that_just_got_one_waits_until_it_shows() {
        let left = |pressures: [u32; 3], running: &[(&str, i64)]| {
            let mut workers: Vec<WorkerView> = ["w-1", "w-2", "w-3"]
                .into_iter()
                .zip(pressures)
                .map(|(id, pressure)| WorkerView { pressure, ..worker(id, 16, 0) })
                .collect();
            let waits = leave_busy(&mut workers, running);
            (workers.into_iter().map(|w| w.id).collect::<Vec<_>>().join(" "), waits)
        };
        let all = "w-1 w-2 w-3".to_owned();
        assert_eq!(left([150, 0, 90], &[]), (all.clone(), false));
        assert_eq!(left([151, 0, 90], &[]), ("w-2 w-3".into(), true));
        assert_eq!(left([90, 49, 90], &[("w-1", 60_000), ("w-2", 60_000), ("w-3", 95_000)]), ("w-2 w-3".into(), true));
        assert_eq!(left([300, 300, 160], &[("w-1", 600_000)]), (String::new(), true), "one of its own runs");
        assert_eq!(left([300, 300, 160], &[]), (all, false), "others keep them busy");

        let mut both =
            [40, 60].map(|pressure| WorkerView { pressure, attempts: 1, max_attempts: 3, ..worker("w", 16, 0) });
        let mut views = both.to_vec();
        assert!(!leave_busy(&mut views, &[]));
        both[1].max_attempts = 2;
        assert_eq!(views, both, "one at once where there is something to do");
    }

    #[test]
    fn a_group_takes_half_a_worker_and_goes_where_no_other_is() {
        let at = |id, attempts, busy| WorkerView { attempts, max_attempts: 3, ..worker(id, 16, busy) };
        let mut workers = [at("w-02", 1, 1), at("w-03", 2, 2), at("w-04", 2, 9)];
        let mut hosts = Vec::new();
        while let Some(at) = group_host(&workers, 2, None).map(|w| w.id.clone()) {
            workers.iter_mut().find(|w| w.id == at).unwrap().seat_group();
            hosts.push(at);
        }
        assert_eq!(hosts, ["w-02", "w-03", "w-04"], "one each, and a fourth waits");
        assert!(workers.iter().all(|w| w.full() && !w.takes_group()), "nothing starts beside it and two checks");
        assert_eq!(group_host(&[at("w-02", 0, 0), at("w-03", 2, 2)], 2, Some("w-02")).unwrap().id, "w-03");
        assert_eq!(group_host(&[at("w-02", 3, 1), at("w-03", 1, 15)], 2, None), None);

        // Beside a group alone goes one check of a change. Where two attempts may run, two groups may.
        let seated = |max_attempts, groups| {
            let mut w = WorkerView { max_attempts, ..worker("w-02", 16, 0) };
            (0..groups).for_each(|_| w.seat_group());
            (w.attempts, w.full(), w.takes_group())
        };
        assert_eq!((seated(3, 1), seated(1, 1)), ((2, false, false), (1, true, false)));
        assert_eq!((seated(2, 1), seated(2, 2)), ((1, false, true), (2, true, false)));
    }

    fn no_set() -> HashSet<String> {
        HashSet::new()
    }

    #[allow(clippy::too_many_arguments)]
    fn picks_for<'a>(
        ranked: &'a [RankedEntry],
        tasks: &'a [TaskRow],
        workers: &'a [WorkerView],
        free_slots: &'a [u32],
        reserve: u32,
        serial: bool,
        retry_blocked: &'a HashSet<i64>,
        width: u32,
    ) -> (SelectionOutcome, HashSet<String>, HashSet<String>) {
        let (paused, working) = (no_set(), no_set());
        let input = SelectionInput {
            ranked,
            tasks,
            paused_agents: &paused,
            working: &working,
            policy: LeasePolicy::Legacy,
            workers,
            free_slots,
            reserve,
            serial,
            retry_blocked,
            pooled: false,
        };
        (select_entries(&input, |_| width), paused, working)
    }

    #[test]
    fn rank_waiting_orders_promotion_priority_blocked_and_age() {
        let tasks = vec![
            task("T-001", TaskState::Gate, &["docs/a.md"], "normal"),
            task("T-002", TaskState::Gate, &["docs/guides/README.md"], "normal"),
            task("T-003", TaskState::Gate, &["src/x.rs"], "path"),
            task("T-004", TaskState::Ready, &["docs/guides/README.md"], "normal"),
        ];
        let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0), gate(3, "T-003", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        assert_eq!(ranked.iter().map(|r| r.entry.id).collect::<Vec<_>>(), [3, 2, 1], "priority, blocked, id");
        assert_eq!(ranked[1].blocked, 1, "T-002 blocks the ready task");

        // A promoted entry goes first; an old Improve entry gains one band, not more.
        let promoted: HashSet<i64> = [1].into();
        let ranked = rank_waiting(&entries, &tasks, &promoted, NOW, false, LeasePolicy::Legacy);
        assert_eq!(ranked[0].entry.id, 1, "sibling-loss promotion comes first");
        let pair = vec![
            task("T-001", TaskState::Gate, &["docs/a.md"], "improve"),
            task("T-002", TaskState::Gate, &["docs/b.md"], "normal"),
        ];
        let old = vec![gate(10, "T-001", NOW - AGE_PROMOTE_MS - 1), gate(11, "T-002", NOW)];
        let serial = rank_waiting(&old, &pair, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        assert_eq!(serial[0].entry.id, 11, "without aging, normal beats improve");
        let aged = rank_waiting(&old, &pair, &HashSet::new(), NOW, true, LeasePolicy::Legacy);
        assert_eq!(
            aged.iter().map(|r| r.entry.id).collect::<Vec<_>>(),
            [10, 11],
            "aged improve ties normal, id breaks it"
        );
        let control = vec![task("T-003", TaskState::Gate, &["src/x.rs"], "control")];
        let entries = vec![gate(1, "T-003", NOW - AGE_PROMOTE_MS - 1)];
        let ranked = rank_waiting(&entries, &control, &HashSet::new(), NOW, true, LeasePolicy::Legacy);
        assert_eq!(ranked[0].entry.id, 1, "control stays control");
    }

    #[test]
    fn select_entries_picks_pairwise_disjoint_non_empty_leases_only() {
        let tasks = vec![
            task("T-001", TaskState::Gate, &["src/a.rs"], "normal"),
            task("T-002", TaskState::Gate, &["docs/b.md"], "normal"),
            task("T-003", TaskState::Gate, &["src/**"], "normal"),
            task("T-004", TaskState::Gate, &[], "normal"),
        ];
        let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0), gate(3, "T-003", 0), gate(4, "T-004", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0)];
        let free = [0, 1, 2];
        let blocked = HashSet::new();
        let (out, _, _) = picks_for(&ranked, &tasks, &workers, &free, 0, false, &blocked, 1);
        assert_eq!(out.picks.len(), 2, "two workers take two disjoint attempts");
        assert_eq!(out.picks.iter().map(|p| p.worker.as_str()).collect::<Vec<_>>(), ["w-01", "w-02"]);
        assert_eq!(out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>(), [1, 2]);
        assert!(out.skips.iter().any(|(id, reason)| *id == 3 && *reason == SkipReason::OverlapSelected));
        assert_eq!(
            out.skips.iter().find(|(id, _)| *id == 4).map(|(_, reason)| *reason),
            Some(SkipReason::EmptyLease),
            "{:?}",
            out.skips
        );

        // An empty/any-file lease runs alone even with a free slot and another worker.
        let only_tasks = vec![tasks[1].clone(), tasks[3].clone()];
        let only_empty = vec![gate(1, "T-004", 0), gate(2, "T-002", 0)];
        let ranked = rank_waiting(&only_empty, &only_tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        let (out, _, _) = picks_for(&ranked, &only_tasks, &workers, &[0, 1], 0, false, &blocked, 1);
        assert_eq!(out.picks.len(), 1);
        assert_eq!(ranked[out.picks[0].entry_index].entry.id, 1);
        assert!(out.skips.iter().any(|(id, reason)| *id == 2 && *reason == SkipReason::EmptyLease));
    }

    #[test]
    fn select_entries_serializes_exclusive_resources_and_optimistic_overlaps() {
        let mut t1 = task("T-001", TaskState::Gate, &["src/a.rs"], "normal");
        t1.data.exclusive = vec!["resource:db".into()];
        let mut t2 = task("T-002", TaskState::Gate, &["src/b.rs"], "normal");
        t2.data.exclusive = vec!["resource:db".into()];
        let tasks = vec![t1, t2];
        let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0)];
        let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0, 1], 0, false, &HashSet::new(), 1);
        assert_eq!(out.picks.len(), 1, "exclusive resources are hard conflicts: {:?}", out.skips);

        let mut o1 = task("T-001", TaskState::Gate, &["src/**"], "normal");
        o1.data.lease_mode = LeaseMode::Optimistic;
        let mut o2 = task("T-002", TaskState::Gate, &["src/a.rs"], "normal");
        o2.data.lease_mode = LeaseMode::Optimistic;
        let tasks = vec![o1, o2];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Optimistic);
        let paused = no_set();
        let working = no_set();
        let input = SelectionInput {
            ranked: &ranked,
            tasks: &tasks,
            paused_agents: &paused,
            working: &working,
            policy: LeasePolicy::Optimistic,
            workers: &workers,
            free_slots: &[0, 1],
            reserve: 0,
            serial: false,
            retry_blocked: &HashSet::new(),
            pooled: false,
        };
        let out = select_entries(&input, |_| 1);
        assert_eq!(out.picks.len(), 1, "optimistic overlapping writes are never checked in parallel");
    }

    #[test]
    fn select_entries_is_policy_aware_for_paused_owners_live_sessions_and_read_only_work() {
        let mut running = task("T-009", TaskState::Running, &["docs/a.md"], "normal");
        running.owner = Some("builder-01".into());
        let candidate = task("T-001", TaskState::Gate, &["docs/a.md"], "normal");
        let tasks = vec![running.clone(), candidate.clone()];
        let entries = vec![gate(1, "T-001", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        let workers = vec![worker("w-01", 4, 0)];
        let paused: HashSet<String> = ["builder-01".to_owned()].into();
        let none = HashSet::new();
        let mut input = SelectionInput {
            ranked: &ranked,
            tasks: &tasks,
            paused_agents: &paused,
            working: &none,
            policy: LeasePolicy::Legacy,
            workers: &workers,
            free_slots: &[0],
            reserve: 0,
            serial: false,
            retry_blocked: &HashSet::new(),
            pooled: false,
        };
        let out = select_entries(&input, |_| 1);
        assert_eq!(out.picks.len(), 1, "a paused owner's running task holds nothing");
        let live: HashSet<String> = ["T-009".to_owned()].into();
        input.working = &live;
        let out = select_entries(&input, |_| 1);
        assert!(out.picks.is_empty(), "a live session still occupies the lease");
        assert_eq!(out.skips[0].1, SkipReason::LeaseOverlapInFlight);

        let mut research = task("T-010", TaskState::Running, &[], "normal");
        research.kind = "research".into();
        research.owner = Some("builder-02".into());
        let candidate = task("T-001", TaskState::Gate, &["docs/a.md"], "normal");
        let tasks = vec![research, candidate];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        let out = picks_for(&ranked, &tasks, &workers, &[0], 0, false, &HashSet::new(), 1);
        assert_eq!(out.0.picks.len(), 1, "read-only research never blocks");
    }

    fn optimistic_task(id: &str, state: TaskState, files: &[&str]) -> TaskRow {
        let mut t = task(id, state, files, "normal");
        t.data.lease_mode = LeaseMode::Optimistic;
        t
    }

    #[test]
    fn optimistic_running_writer_does_not_block_gate_entry_but_hard_conflicts_do() {
        // A running optimistic writer overlaps `tests/`; the gate entry must still be admitted.
        let mut writer = optimistic_task("T-009", TaskState::Running, &["tests/test_core_lint.py"]);
        writer.owner = Some("builder-01".into());
        let tasks = vec![
            writer.clone(),
            optimistic_task("T-001", TaskState::Gate, &["tests/**"]),
            optimistic_task("T-002", TaskState::Gate, &["tests/foo.py"]),
            optimistic_task("T-003", TaskState::Gate, &["site/x"]),
        ];
        let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0), gate(3, "T-003", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Optimistic);
        let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0), worker("w-03", 4, 0)];
        let paused = no_set();
        let working = no_set();
        let input = SelectionInput {
            ranked: &ranked,
            tasks: &tasks,
            paused_agents: &paused,
            working: &working,
            policy: LeasePolicy::Optimistic,
            workers: &workers,
            free_slots: &[0, 1, 2],
            reserve: 0,
            serial: false,
            retry_blocked: &HashSet::new(),
            pooled: false,
        };
        let out = select_entries(&input, |_| 1);
        let picked: Vec<i64> = out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect();
        assert_eq!(picked, [1, 3], "T-001 overlaps the writer only in optimistic merge risk; T-002 overlaps T-001");
        assert!(
            !out.skips.iter().any(|(_, r)| matches!(
                r,
                SkipReason::LeaseOverlapInFlight | SkipReason::LeaseOverlapInFlightMergeRisk
            )),
            "the running writer never blocks in flight: {:?}",
            out.skips
        );
        assert_eq!(
            out.skips.iter().find(|(id, _)| *id == 2).map(|(_, r)| *r),
            Some(SkipReason::OverlapSelected),
            "the gate entry overlapping another selected gate entry waits for it: {:?}",
            out.skips
        );

        // Hard conflict with a non-gate occupant (exclusive resource) still blocks.
        let mut holder = optimistic_task("T-009", TaskState::Running, &["tests/test_core_lint.py"]);
        holder.owner = Some("builder-01".into());
        holder.data.exclusive = vec!["resource:db".into()];
        let mut candidate = optimistic_task("T-001", TaskState::Gate, &["tests/foo.py"]);
        candidate.data.exclusive = vec!["resource:db".into()];
        let tasks = vec![holder, candidate];
        let entries = vec![gate(1, "T-001", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Optimistic);
        let out = select_entries(
            &SelectionInput {
                ranked: &ranked,
                tasks: &tasks,
                paused_agents: &paused,
                working: &working,
                policy: LeasePolicy::Optimistic,
                workers: &workers,
                free_slots: &[0],
                reserve: 0,
                serial: false,
                retry_blocked: &HashSet::new(),
                pooled: false,
            },
            |_| 1,
        );
        assert!(out.picks.is_empty());
        assert_eq!(out.skips[0].1, SkipReason::LeaseOverlapInFlight, "exclusive is hard in every policy");
    }

    #[test]
    fn active_gate_attempt_merge_risk_still_serializes_and_is_distinguished() {
        let holder = optimistic_task("T-009", TaskState::Gate, &["tests/**"]);
        let candidate = optimistic_task("T-001", TaskState::Gate, &["tests/foo.py"]);
        let tasks = vec![holder, candidate];
        let entries = vec![gate(1, "T-001", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Optimistic);
        let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0)];
        let paused = no_set();
        let working = no_set();
        let input = SelectionInput {
            ranked: &ranked,
            tasks: &tasks,
            paused_agents: &paused,
            working: &working,
            policy: LeasePolicy::Optimistic,
            workers: &workers,
            free_slots: &[0, 1],
            reserve: 0,
            serial: false,
            retry_blocked: &HashSet::new(),
            pooled: false,
        };
        let out = select_entries(&input, |_| 1);
        assert!(out.picks.is_empty(), "two gate attempts never check overlapping optimistic leases in parallel");
        assert_eq!(out.skips[0].1, SkipReason::LeaseOverlapInFlightMergeRisk);

        // Same gate-attempt overlap via an exclusive resource is a hard in-flight skip.
        let mut holder = optimistic_task("T-009", TaskState::Gate, &["docs/a.md"]);
        holder.data.exclusive = vec!["resource:db".into()];
        let mut candidate = optimistic_task("T-001", TaskState::Gate, &["tests/foo.py"]);
        candidate.data.exclusive = vec!["resource:db".into()];
        let tasks = vec![holder, candidate];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Optimistic);
        let out = select_entries(
            &SelectionInput {
                ranked: &ranked,
                tasks: &tasks,
                paused_agents: &paused,
                working: &working,
                policy: LeasePolicy::Optimistic,
                workers: &workers,
                free_slots: &[0, 1],
                reserve: 0,
                serial: false,
                retry_blocked: &HashSet::new(),
                pooled: false,
            },
            |_| 1,
        );
        assert!(out.picks.is_empty());
        assert_eq!(out.skips[0].1, SkipReason::LeaseOverlapInFlight);
    }

    #[test]
    fn skipped_any_lease_does_not_head_of_line_block_later_entries() {
        // The any-file entry conflicts hard with the running serial holder and is skipped in
        // flight; it must not become a universal head-of-line blocker for disjoint later work.
        let mut holder = task("T-009", TaskState::Running, &["docs/a.md"], "normal");
        holder.owner = Some("builder-01".into());
        let tasks = vec![
            holder,
            task("T-001", TaskState::Gate, &[], "normal"),
            task("T-002", TaskState::Gate, &["site/x"], "normal"),
        ];
        let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0)];
        let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0, 1], 0, false, &HashSet::new(), 1);
        assert_eq!(out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>(), [2]);
        assert_eq!(out.skips.iter().find(|(id, _)| *id == 1).map(|(_, r)| *r), Some(SkipReason::LeaseOverlapInFlight));
        assert!(!out.skips.iter().any(|(id, r)| *id == 2 || *r == SkipReason::HeadOfLine), "{:?}", out.skips);
    }

    #[test]
    fn head_of_line_does_not_chain_through_head_of_line_skips() {
        // Capacity 2 with reserve 1: the head needs 3 (width 2) and waits for headroom; a
        // lower disjoint width-1 entry needs 2 and fits. B overlaps the head and is HeadOfLine;
        // C overlaps B by wildcard prefix but not the head, and must still be considered (the
        // HoL-skipped B never becomes a blocker itself).
        let mut head = task("T-001", TaskState::Gate, &["src/a/x.rs"], "normal");
        head.data.done_test = "cargo test".into();
        let b = task("T-002", TaskState::Gate, &["src/"], "normal");
        let c = task("T-003", TaskState::Gate, &["src/b/"], "normal");
        let d = task("T-004", TaskState::Gate, &["src/a/"], "normal");
        let tasks = vec![head, b, c, d];
        let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0), gate(3, "T-003", 0), gate(4, "T-004", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        let workers = vec![worker("w-01", 2, 0)];
        let paused = no_set();
        let working = no_set();
        let input = SelectionInput {
            ranked: &ranked,
            tasks: &tasks,
            paused_agents: &paused,
            working: &working,
            policy: LeasePolicy::Legacy,
            workers: &workers,
            free_slots: &[0, 1],
            reserve: 1,
            serial: false,
            retry_blocked: &HashSet::new(),
            pooled: false,
        };
        let width = |task: &TaskRow| if task.id == "T-001" { 2 } else { 1 };
        let out = select_entries(&input, width);
        assert_eq!(out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>(), [3]);
        let reason = |id: i64| out.skips.iter().find(|(gate_id, _)| *gate_id == id).map(|(_, r)| *r);
        assert_eq!(reason(1), Some(SkipReason::WorkerHeadroom));
        assert_eq!(reason(2), Some(SkipReason::HeadOfLine), "B waits behind the head");
        assert_eq!(reason(4), Some(SkipReason::HeadOfLine), "D overlaps the head directly");
        assert!(!out.skips.iter().any(|(id, _)| *id == 3), "C is picked, not chained behind B");
    }

    #[test]
    fn head_that_fits_no_worker_does_not_block_disjoint_lower_entry() {
        let mut head = task("T-001", TaskState::Gate, &["src/a.rs"], "normal");
        head.data.done_test = "cargo test".into();
        let lower = task("T-002", TaskState::Gate, &["docs/b.md"], "normal");
        let overlapping = task("T-003", TaskState::Gate, &["src/"], "normal");
        let tasks = vec![head, lower, overlapping];
        let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0), gate(3, "T-003", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        let workers = vec![worker("w-01", 2, 0)];
        let paused = no_set();
        let working = no_set();
        let input = SelectionInput {
            ranked: &ranked,
            tasks: &tasks,
            paused_agents: &paused,
            working: &working,
            policy: LeasePolicy::Legacy,
            workers: &workers,
            free_slots: &[0, 1],
            reserve: 1,
            serial: false,
            retry_blocked: &HashSet::new(),
            pooled: false,
        };
        let width = |task: &TaskRow| if task.id == "T-001" { 2 } else { 1 };
        let out = select_entries(&input, width);
        assert_eq!(out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>(), [2]);
        let reason = |id: i64| out.skips.iter().find(|(gate_id, _)| *gate_id == id).map(|(_, r)| *r);
        assert_eq!(reason(1), Some(SkipReason::WorkerHeadroom), "head does not fit reserve + width 2");
        assert_eq!(reason(3), Some(SkipReason::HeadOfLine), "overlapping lower entry keeps its turn behind the head");

        // An unsatisfiable width on every eligible worker still admits lower work, even when it
        // overlaps the head's lease (the head can never run on this pool, so it cannot hold the
        // queue), and records a deterministic skip for the head (no hold, no silent queue freeze).
        let workers = vec![worker("w-01", 1, 0), worker("w-02", 1, 0)];
        let input = SelectionInput {
            ranked: &ranked,
            tasks: &tasks,
            paused_agents: &paused,
            working: &working,
            policy: LeasePolicy::Legacy,
            workers: &workers,
            free_slots: &[0, 1],
            reserve: 0,
            serial: false,
            retry_blocked: &HashSet::new(),
            pooled: false,
        };
        let out = select_entries(&input, width);
        assert_eq!(out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(out.skips.iter().find(|(id, _)| *id == 1).map(|(_, r)| *r), Some(SkipReason::WorkerCapacity));
    }

    #[test]
    fn universal_head_lease_that_cannot_fit_does_not_freeze_the_queue() {
        // A head with an empty (any-file) lease that cannot fit the one-slot worker would overlap
        // every later entry; it must not become the head waiter.
        let mut head = task("T-001", TaskState::Gate, &[], "normal");
        head.data.done_test = "cargo test".into();
        let lower = task("T-002", TaskState::Gate, &["site/x"], "normal");
        let tasks = vec![head, lower];
        let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        let workers = vec![worker("w-01", 1, 0)];
        let paused = no_set();
        let working = no_set();
        let input = SelectionInput {
            ranked: &ranked,
            tasks: &tasks,
            paused_agents: &paused,
            working: &working,
            policy: LeasePolicy::Legacy,
            workers: &workers,
            free_slots: &[0],
            reserve: 0,
            serial: false,
            retry_blocked: &HashSet::new(),
            pooled: false,
        };
        let width = |task: &TaskRow| if task.id == "T-001" { 2 } else { 1 };
        let out = select_entries(&input, width);
        assert_eq!(out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>(), [2]);
        assert_eq!(out.skips.iter().find(|(id, _)| *id == 1).map(|(_, r)| *r), Some(SkipReason::WorkerCapacity));
    }

    #[test]
    fn any_lease_classification_narrows_read_only_and_empty_prefix_wildcards() {
        let research = Lease::of_task(
            &{
                let mut t = task("T-009", TaskState::Gate, &[], "normal");
                t.kind = "research".into();
                t
            },
            LeasePolicy::Optimistic,
        );
        assert!(research.read_only && !is_any_lease(&research), "read-only research has no writes and never conflicts");
        let empty = Lease::of_task(&task("T-001", TaskState::Gate, &[], "normal"), LeasePolicy::Optimistic);
        assert!(is_any_lease(&empty), "empty files is any-file");
        let wildcard = Lease::of_task(&task("T-002", TaskState::Gate, &["*.py"], "normal"), LeasePolicy::Optimistic);
        assert!(!is_any_lease(&wildcard), "an empty-prefix wildcard is not literally any file");
        let other = Lease::of_task(&task("T-003", TaskState::Gate, &["site/x"], "normal"), LeasePolicy::Optimistic);
        assert!(leases_conflict(&wildcard, &other), "Scope::overlaps stays conservative for the wildcard");
        let read_only_other =
            Lease::of_task(&task("T-010", TaskState::Gate, &["site/x"], "normal"), LeasePolicy::Optimistic);
        assert!(!leases_conflict(&research, &read_only_other), "read-only research never conflicts");
    }

    #[test]
    fn select_entries_head_of_line_worker_admission_and_least_loaded_choice() {
        let tasks = vec![
            task("T-001", TaskState::Gate, &["src/a.rs"], "normal"),
            task("T-002", TaskState::Gate, &["src/b.rs"], "normal"),
            task("T-003", TaskState::Gate, &["src/b.rs"], "normal"),
        ];
        let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0), gate(3, "T-003", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        // One worker, two slots: T-001 takes the worker; T-002 cannot get another worker; T-003
        // overlaps the earlier unselected T-002, so head-of-line blocks it.
        let workers = vec![worker("w-01", 4, 0)];
        let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0, 1], 0, false, &HashSet::new(), 1);
        assert_eq!(out.picks.len(), 1);
        assert_eq!(ranked[out.picks[0].entry_index].entry.id, 1);
        assert!(out.skips.iter().any(|(id, r)| *id == 2 && *r == SkipReason::NoWorker), "{:?}", out.skips);
        assert!(out.skips.iter().any(|(id, r)| *id == 3 && *r == SkipReason::HeadOfLine), "{:?}", out.skips);

        // The head's reserve + width do not fit this worker; lower entries share the same reserve
        // and width here, so none of them fits either (no spin, deterministic skip reasons).
        let workers = vec![worker("w-01", 1, 0)];
        let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0], 1, false, &HashSet::new(), 1);
        assert!(out.picks.is_empty());
        assert!(out.skips.iter().any(|(id, r)| *id == 1 && *r == SkipReason::WorkerHeadroom), "{:?}", out.skips);
        let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0], 0, false, &HashSet::new(), 2);
        assert!(out.picks.is_empty());
        assert!(out.skips.iter().any(|(id, r)| *id == 1 && *r == SkipReason::WorkerCapacity), "{:?}", out.skips);

        // One attempt per worker (`gate_per_worker` is 1 here), and the least-loaded worker wins ties by id.
        let workers = vec![worker("w-02", 4, 2), worker("w-01", 4, 2), worker("w-03", 4, 1)];
        let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0], 0, false, &HashSet::new(), 1);
        assert_eq!(out.picks[0].worker, "w-03");
        let mut busy = workers;
        busy[0].attempts = 1;
        busy[1].attempts = 1;
        busy[2].attempts = 1;
        let (out, _, _) = picks_for(&ranked, &tasks, &busy, &[0], 0, false, &HashSet::new(), 1);
        assert!(out.picks.is_empty());
        assert_eq!(out.skips[0].1, SkipReason::WorkersFull);
    }

    /// With room for more than one attempt on a worker, the workers fill evenly: each gets one
    /// before any gets a second, and none gets more than it may or more than its slots carry.
    #[test]
    fn a_worker_with_room_checks_more_than_one_attempt() {
        let names = ["T-001", "T-002", "T-003", "T-004", "T-005"];
        let files = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"];
        let tasks: Vec<TaskRow> =
            names.iter().zip(files).map(|(id, file)| task(id, TaskState::Gate, &[file], "normal")).collect();
        let entries: Vec<GateRow> = names.iter().zip(1..).map(|(id, n)| gate(n, id, 0)).collect();
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        let two_each = |capacity: u32, busy: u32| -> Vec<WorkerView> {
            ["w-01", "w-02"].map(|id| WorkerView { max_attempts: 2, ..worker(id, capacity, busy) }).to_vec()
        };
        let slots = [0, 1, 2, 3, 4];
        let (out, _, _) = picks_for(&ranked, &tasks, &two_each(8, 0), &slots, 0, false, &HashSet::new(), 1);
        let on: Vec<&str> = out.picks.iter().map(|p| p.worker.as_str()).collect();
        assert_eq!(on, ["w-01", "w-02", "w-01", "w-02"], "one each, then a second each; the fifth waits");

        let mut workers = two_each(8, 0);
        workers[0].attempts = 1;
        let (out, _, _) = picks_for(&ranked, &tasks, &workers, &slots, 0, false, &HashSet::new(), 1);
        let on: Vec<&str> = out.picks.iter().map(|p| p.worker.as_str()).collect();
        assert_eq!(on, ["w-02", "w-01", "w-02"], "the one that runs already counts");

        // What the first pick takes is gone for the second.
        let (out, _, _) = picks_for(&ranked, &tasks, &two_each(3, 1), &slots, 0, false, &HashSet::new(), 2);
        assert_eq!(out.picks.len(), 2, "two free slots carry one attempt of width 2 each: {:?}", out.picks);
    }

    #[test]
    fn select_entries_serial_and_backoff_keep_the_head_only() {
        let tasks = vec![
            task("T-001", TaskState::Gate, &["src/a.rs"], "normal"),
            task("T-002", TaskState::Gate, &["docs/b.md"], "normal"),
        ];
        let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
        let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0)];
        let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0, 1], 0, true, &HashSet::new(), 1);
        assert_eq!(out.picks.len(), 1, "serial mode tries only the head");
        assert_eq!(out.picks[0].entry_index, 0);
        let retry: HashSet<i64> = [1].into();
        let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0, 1], 0, true, &retry, 1);
        assert!(out.picks.is_empty(), "a backed-off head is not skipped in serial mode");
        assert_eq!(out.skips[0], (1, SkipReason::RetryBackoff));
        let (out, _, _) = picks_for(&ranked, &tasks, &workers, &[0, 1], 0, false, &retry, 1);
        assert_eq!(out.picks.len(), 1);
        assert_eq!(ranked[out.picks[0].entry_index].entry.id, 2, "parallel fills other slots past a backed-off entry");
        let (out, _, _) = picks_for(&ranked, &tasks, &[], &[0], 0, true, &HashSet::new(), 1);
        assert!(out.picks.is_empty());
        assert_eq!(out.skips[0].1, SkipReason::NoWorker);

        // Serial admission honors reserve and call width like the parallel branch (P1-2).
        let one = vec![worker("w-01", 1, 0)];
        let (out, _, _) = picks_for(&ranked, &tasks, &one, &[0], 1, true, &HashSet::new(), 1);
        assert!(out.picks.is_empty(), "reserve + width 2 does not fit one slot: {:?}", out.skips);
        assert_eq!(out.skips[0], (1, SkipReason::WorkerHeadroom));
        let (out, _, _) = picks_for(&ranked, &tasks, &one, &[0], 0, true, &HashSet::new(), 2);
        assert!(out.picks.is_empty(), "call width 2 does not fit one slot: {:?}", out.skips);
        assert_eq!(out.skips[0], (1, SkipReason::WorkerCapacity));
        let two = vec![worker("w-01", 2, 0)];
        let (out, _, _) = picks_for(&ranked, &tasks, &two, &[0], 1, true, &HashSet::new(), 1);
        assert_eq!(out.picks.len(), 1, "serial head fits once reserve + width <= capacity");
        assert_eq!(out.picks[0].worker, "w-01");
        let mut busy = two;
        busy[0].attempts = 1;
        let (out, _, _) = picks_for(&ranked, &tasks, &busy, &[0], 0, true, &HashSet::new(), 1);
        assert!(out.picks.is_empty());
        assert_eq!(out.skips[0].1, SkipReason::WorkersFull);
    }

    fn agent_row(id: &str, state: AgentState, cluster: &str, worker: Option<&str>) -> AgentRow {
        AgentRow {
            id: id.into(),
            run_id: 1,
            cluster: cluster.into(),
            role: "builder".into(),
            state,
            updated_at: 0,
            worker_id: worker.map(str::to_owned),
            task_id: None,
            doing: String::new(),
            turns: 0,
            session: 0,
            paused_reason: String::new(),
            data: serde_json::json!({}),
            origin: andaime_store::AgentOrigin::Configured,
        }
    }

    #[test]
    fn call_width_and_reserve_are_helpers() {
        let mut t = task("T-001", TaskState::Gate, &["src/a.rs"], "normal");
        t.data.done_test = "cargo test".into();
        assert_eq!(call_width_for(Some("pytest -q"), &t), 2);
        assert_eq!(call_width_for(Some("cargo test"), &t), 1);
        assert_eq!(call_width_for(None, &t), 1);
        assert_eq!(call_width_for(Some("  "), &t), 1);
        let ready = task("T-002", TaskState::Ready, &["docs/a"], "normal");
        let sent = task("T-003", TaskState::SentBack, &["docs/b"], "normal");
        let online: HashSet<String> = ["w-1".to_owned()].into();
        let working = HashSet::new();
        let idle = agent_row("builder-01", AgentState::Idle, "build", Some("w-1"));
        let one_agent = [idle.clone()];
        assert_eq!(reserve_for(std::slice::from_ref(&t), &one_agent, &working, &online, LeasePolicy::Legacy), 0);
        assert_eq!(
            reserve_for(&[t.clone(), ready.clone(), sent.clone()], &one_agent, &working, &online, LeasePolicy::Legacy),
            1
        );
        // No idle assignable agent (or not on an online worker) -> nothing reserved.
        let ready_one = std::slice::from_ref(&ready);
        assert_eq!(reserve_for(ready_one, &[], &working, &online, LeasePolicy::Legacy), 0);
        let off = [agent_row("builder-01", AgentState::Idle, "build", Some("w-off"))];
        assert_eq!(reserve_for(ready_one, &off, &working, &online, LeasePolicy::Legacy), 0);
        let busy = [agent_row("builder-01", AgentState::Thinking, "build", Some("w-1"))];
        assert_eq!(reserve_for(ready_one, &busy, &working, &online, LeasePolicy::Legacy), 0);
        // A ready task hard-blocked by a gate holder is not runnable: no reserve (1-slot deadlock).
        let holder = task("T-009", TaskState::Gate, &["docs/a"], "normal");
        assert_eq!(reserve_for(&[holder, ready.clone()], &one_agent, &working, &online, LeasePolicy::Legacy), 0);
        // A task a live session works on is not runnable either.
        let live: HashSet<String> = ["T-002".to_owned()].into();
        assert_eq!(reserve_for(&[ready], &one_agent, &live, &online, LeasePolicy::Legacy), 0);
    }

    fn ready_attempt(gate_id: i64, task_id: &str, state: AttemptState) -> GateAttemptRow {
        GateAttemptRow {
            id: gate_id * 10,
            gate_id,
            run_id: 1,
            task_id: task_id.into(),
            attempt_no: 0,
            slot: 0,
            worker_id: Some("w-01".into()),
            checkout_dir: format!("gate-attempts/demo/{gate_id}.0.x"),
            gate_branch: format!("gate/{task_id}.{gate_id}.0.x"),
            base_sha: Some("main".into()),
            task_head_sha: Some("head".into()),
            merged_sha: Some("merged".into()),
            tree_sha: Some("tree".into()),
            plan_fp: "fp".into(),
            env_tag: String::new(),
            state,
            checks: Vec::new(),
            task_tests: None,
            sample: None,
            main_test: None,
            audits: 0,
            no_verdicts: 0,
            failures: 0,
            moves: 0,
            external_moves: 0,
            cause: String::new(),
            reason: String::new(),
            timings: andaime_store::AttemptTimings::default(),
            dir_clean: false,
            created_at: 0,
            started_at: None,
            ready_at: None,
            ended_at: None,
        }
    }

    /// The task `task_id` with a ready attempt, which has ten times the entry's id.
    pub(in crate::run::gate) fn ready_entry(gate_id: i64, task: &TaskRow) -> ReadyEntry {
        let mut entry = gate(gate_id, &task.id, 0);
        entry.state = GateState::Checking;
        ReadyEntry { attempt: ready_attempt(gate_id, &task.id, AttemptState::Ready), entry, task: task.clone() }
    }

    /// The gate ids of the batch picked from `tasks`, which are ready in this order, as 1, 2, ...
    fn batch_of(tasks: &[&TaskRow], max: usize, policy: LeasePolicy) -> Vec<i64> {
        let ready: Vec<ReadyEntry> = (1..).zip(tasks).map(|(id, task)| ready_entry(id, task)).collect();
        select_batch(&ready, max, policy).into_iter().map(|i| ready[i].entry.id).collect()
    }

    #[test]
    fn a_batch_takes_whatever_is_ready_and_has_no_hard_conflict() {
        let t1 = task("T-001", TaskState::Gate, &["src/a.rs"], "normal");
        let t2 = task("T-002", TaskState::Gate, &["docs/b.md"], "normal");
        let same = task("T-003", TaskState::Gate, &["src/a.rs"], "normal");
        let any = task("T-004", TaskState::Gate, &[], "normal");
        let legacy = LeasePolicy::Legacy;
        assert_eq!(batch_of(&[], 8, legacy), Vec::<i64>::new());
        assert_eq!(batch_of(&[&t1], 8, legacy), [1], "one is a batch too");
        assert_eq!(batch_of(&[&t2, &t1], 8, legacy), [1, 2], "in the order they are given");
        assert_eq!(batch_of(&[&t1, &t2], 1, legacy), [1], "it stops at max");
        // The legacy policy knows no optimistic writes: what overlaps goes one after the other.
        assert_eq!(batch_of(&[&t1, &same, &t2], 8, legacy), [1, 3]);
        assert_eq!(batch_of(&[&any, &t1], 8, legacy), [1], "a task without declared files may change any");
        assert_eq!(batch_of(&[&t1, &any], 8, legacy), [1]);

        let optimistic = |t: &TaskRow| {
            let mut t = t.clone();
            t.data.lease_mode = LeaseMode::Optimistic;
            t
        };
        let [t1, t2, same, any] = [&t1, &t2, &same, &any].map(optimistic);
        let all = [&t1, &t2, &same, &any];
        assert_eq!(batch_of(&all, 8, LeasePolicy::Optimistic), [1, 2, 3, 4], "git and the checks decide");
        let mut db = [t1.clone(), t2.clone()];
        for t in &mut db {
            t.data.exclusive = vec!["resource:db".into()];
        }
        assert_eq!(batch_of(&[&db[0], &db[1], &same], 8, LeasePolicy::Optimistic), [1, 3], "one user of it at a time");
    }

    /// What passes stays passed when main moves, so two attempts that overlap lose nothing.
    #[test]
    fn overlap_keeps_attempts_apart_only_where_the_second_would_lose_its_checks() {
        let on = |id: &str, files: &[&str]| {
            let mut t = task(id, TaskState::Gate, files, "normal");
            t.data.lease_mode = LeaseMode::Optimistic;
            t
        };
        // T-009 is being checked; T-001 overlaps it, and T-002 overlaps T-001.
        let mut tasks = [on("T-009", &["src/a.rs"]), on("T-001", &["src/**"]), on("T-002", &["src/b.rs"])];
        let picked = |tasks: &[TaskRow], pooled: bool| {
            let entries = [gate(1, "T-001", NOW), gate(2, "T-002", NOW)];
            let policy = LeasePolicy::Optimistic;
            let ranked = rank_waiting(&entries, tasks, &HashSet::new(), NOW, false, policy);
            let input = SelectionInput {
                ranked: &ranked,
                tasks,
                paused_agents: &no_set(),
                working: &no_set(),
                policy,
                workers: &[worker("w-01", 4, 0), worker("w-02", 4, 0)],
                free_slots: &[0, 1],
                reserve: 0,
                serial: false,
                retry_blocked: &HashSet::new(),
                pooled,
            };
            let picks = select_entries(&input, |_| 1).picks;
            picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>()
        };
        assert_eq!(picked(&tasks, false), [2]);
        assert_eq!(picked(&tasks, true), [1, 2]);
        for t in &mut tasks[..2] {
            t.data.exclusive = vec!["resource:db".into()];
        }
        assert_eq!(picked(&tasks, true), [2], "a hard conflict still does");
    }

    #[test]
    fn ready_attempts_land_by_losses_then_priority_then_how_long_they_are_ready() {
        let normal = task("T-001", TaskState::Gate, &["src/a.rs"], "normal");
        let path = task("T-002", TaskState::Gate, &["src/b.rs"], "path");
        let ready = |gate_id: i64, moves: u32, external: u32, at: i64| {
            let mut a = ready_attempt(gate_id, "T-001", AttemptState::Ready);
            (a.moves, a.external_moves, a.ready_at) = (moves, external, Some(at));
            a
        };
        let mut order = [
            (ready(1, 0, 0, 10), &path),
            (ready(2, 1, 0, 40), &normal),
            (ready(3, 3, 3, 5), &normal),
            (ready(4, 3, 1, 50), &normal),
            (ready(5, 0, 0, 3), &normal),
            (ready(6, 0, 0, 3), &normal),
        ];
        order.sort_by_key(|(a, t)| landing_order(a, t));
        // Only losses to this run's own landings count: an external move says nothing about whose
        // turn it is.
        assert_eq!(order.map(|(a, _)| a.gate_id), [4, 2, 1, 5, 6, 3]);
    }

    /// Seen live: the repair of what broke for five outcomes stood behind 47 others for three hours.
    #[test]
    fn what_is_urgent_goes_before_all_others() {
        let mut tasks = [
            task("T-001", TaskState::Gate, &["a.py"], "control"),
            task("T-002", TaskState::Gate, &["b.py"], "normal"),
            task("T-003", TaskState::Gate, &["c.py"], "path"),
            task("T-009", TaskState::Gate, &["b.py"], "path"),
        ];
        (tasks[1].data.mends, tasks[2].data.mends) = (4, 1);
        let entries = [gate(1, "T-001", 0), gate(2, "T-002", NOW), gate(3, "T-003", NOW)];
        let promoted = HashSet::from([1]);
        let ranked = rank_waiting(&entries, &tasks, &promoted, NOW, true, LeasePolicy::Optimistic);
        assert_eq!(
            ranked.iter().map(|r| r.entry.id).collect::<Vec<_>>(),
            [2, 3, 1],
            "the more wait for it, the sooner"
        );
        assert_eq!(choose_next(entries.to_vec(), &tasks, LeasePolicy::Optimistic).unwrap().id, 2);

        // It takes the place that is kept free for an agent, and no other does.
        let picked = |tasks: &[TaskRow], workers: &[WorkerView]| {
            let (out, _, _) = picks_for(&ranked, tasks, workers, &[0, 1, 2], 1, false, &HashSet::new(), 1);
            out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>()
        };
        let one = |id| worker(id, 1, 0);
        assert_eq!(picked(&tasks[..3], &[one("w-01"), one("w-02"), one("w-03")]), [2, 3]);

        let ready = |gate_id: i64, moves: u32| GateAttemptRow { moves, ..ready_entry(gate_id, &tasks[0]).attempt };
        let mut order = [(ready(1, 5), &tasks[0]), (ready(2, 0), &tasks[1]), (ready(3, 0), &tasks[2])];
        order.sort_by_key(|(a, t)| landing_order(a, t));
        assert_eq!(order.map(|(a, _)| a.gate_id), [2, 3, 1]);
    }

    #[test]
    fn an_entry_passed_over_for_long_keeps_its_turn() {
        // T-009 is being checked. T-001 overlaps it and waits; T-002 overlaps T-001 only.
        let tasks = [
            task("T-009", TaskState::Gate, &["tests/unit/test_a.py"], "normal"),
            task("T-001", TaskState::Gate, &["tests/**/*.py"], "normal"),
            task("T-002", TaskState::Gate, &["tests/web/test_b.py"], "normal"),
            task("T-003", TaskState::Gate, &["docs/a.md"], "normal"),
        ];
        let workers = [worker("w-01", 4, 0), worker("w-02", 4, 0)];
        let picked = |entered_at: i64, tasks: &[TaskRow]| {
            let entries = [gate(1, "T-001", entered_at), gate(2, "T-002", NOW), gate(3, "T-003", NOW)];
            let ranked = rank_waiting(&entries, tasks, &HashSet::new(), NOW, false, LeasePolicy::Legacy);
            let (out, _, _) = picks_for(&ranked, tasks, &workers, &[0, 1], 0, false, &HashSet::new(), 1);
            out.picks.iter().map(|p| ranked[p.entry_index].entry.id).collect::<Vec<_>>()
        };
        assert_eq!(picked(NOW, &tasks), [2, 3], "a fresh entry lets others go meanwhile");
        assert_eq!(picked(NOW - PASSED_OVER_MS, &tasks), [3], "then nothing that overlaps it starts before it");
        // However broad: with an any-file lease the gate empties, and then it runs.
        let mut any = tasks.clone();
        any[1].data.files.clear();
        assert_eq!(picked(NOW, &any), [2, 3]);
        assert_eq!(picked(NOW - PASSED_OVER_MS, &any), Vec::<i64>::new());
        let mut urgent = tasks.clone();
        urgent[1].data.mends = 1;
        assert_eq!(picked(NOW, &urgent), [3], "what is urgent does not let others go first");
        // An agent's running task may hold its files for hours: the queue does not wait for that.
        let mut held = tasks;
        held[0].state = TaskState::Running;
        assert_eq!(picked(NOW - PASSED_OVER_MS, &held), [2, 3]);
    }

    #[test]
    fn carry_for_next_keeps_only_consecutive_streaks() {
        let mut row = ready_attempt(1, "T-001", AttemptState::Superseded);
        row.cause = "infra".into();
        row.failures = 4;
        row.no_verdicts = 1;
        row.moves = 3;
        row.audits = 2;
        let carry = carry_for_next(Some(&row));
        assert_eq!((carry.failures, carry.no_verdicts, carry.moves, carry.audits), (4, 1, 3, 2));

        // A non-infra terminal attempt breaks the infra failure streak; move/audit totals stay.
        row.cause = "main_moved_sibling".into();
        let carry = carry_for_next(Some(&row));
        assert_eq!((carry.failures, carry.no_verdicts, carry.moves, carry.audits), (0, 1, 3, 2));

        // An audit verdict breaks the no-verdict streak.
        row.cause = "infra".into();
        row.checks =
            vec![andaime_store::GateCheck { name: "audit".into(), state: "pass".into(), ..Default::default() }];
        let carry = carry_for_next(Some(&row));
        assert_eq!((carry.failures, carry.no_verdicts), (4, 0));
        // A hold caused by audits ending without a verdict is not a verdict.
        row.state = AttemptState::Held;
        row.cause = "audit_no_verdict".into();
        row.no_verdicts = 2;
        row.checks =
            vec![andaime_store::GateCheck { name: "audit".into(), state: "fail".into(), ..Default::default() }];
        let carry = carry_for_next(Some(&row));
        assert_eq!((carry.failures, carry.no_verdicts), (0, 2));
        assert_eq!(carry_for_next(None), AttemptCarry::default());
    }

    #[test]
    fn read_only_research_entries_can_be_selected_together_and_never_conflict() {
        let mut r1 = task("T-001", TaskState::Gate, &[], "normal");
        r1.kind = "research".into();
        let mut r2 = task("T-002", TaskState::Gate, &[], "normal");
        r2.kind = "research".into();
        let tasks = vec![r1, r2];
        let entries = vec![gate(1, "T-001", 0), gate(2, "T-002", 0)];
        let ranked = rank_waiting(&entries, &tasks, &HashSet::new(), NOW, false, LeasePolicy::Optimistic);
        let workers = vec![worker("w-01", 4, 0), worker("w-02", 4, 0)];
        let paused = no_set();
        let working = no_set();
        let input = SelectionInput {
            ranked: &ranked,
            tasks: &tasks,
            paused_agents: &paused,
            working: &working,
            policy: LeasePolicy::Optimistic,
            workers: &workers,
            free_slots: &[0, 1],
            reserve: 0,
            serial: false,
            retry_blocked: &HashSet::new(),
            pooled: false,
        };
        let out = select_entries(&input, |_| 1);
        assert_eq!(out.picks.len(), 2, "read-only work holds no lease and never conflicts: {:?}", out.skips);
    }
}
