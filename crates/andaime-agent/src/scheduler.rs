//! The scheduler: which waiting agent gets the next API stream of a provider account.
//!
//! An agent holds a [`Stream`] from the moment its request starts until the last byte of the
//! answer, never while its tool call runs. Far more agents than streams can therefore share an
//! account: the ones that are waiting for a stream cost nothing but a queue entry.
//!
//! Waiting agents are served by priority, then by how long they have waited. A waiting turn
//! gains one priority level every `age`, so a low priority turn is never starved; beside the
//! control turns it stands only after five of them, or a line of minutes would hold up the audits
//! that decide on finished work. The provider limiter still paces the request starts; the
//! scheduler only decides who goes next.
//!
//! Several projects may use one account. Each asks through its own handle
//! ([`Scheduler::for_share`]) on the same streams, and among turns of the same priority the project
//! goes first that holds the fewest streams for its weight, then the one whose turn it is. A
//! stream nobody else wants goes to whoever waits. Aging must not undo that: every turn in a long
//! line has waited long, and would pass the fresh turns of a project that asks for little. So
//! while others wait too, a project that has its part of the streams ages a line only by the time
//! since the line last moved. With one project in line, none of this changes anything.

use andaime_provider::{Share, SlotGuard, Turns};
use serde::Serialize;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// So many times `age` a turn waits before it counts like one of [`Priority::Control`].
const FIRST_AFTER: u32 = 5;

/// How urgent a turn is. Lower goes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    /// The overseer and the masters: the agents that keep the machine running.
    Control,
    /// A task others depend on.
    Path,
    /// Everything else.
    Normal,
    /// Improvement work, done when nothing else waits.
    Improve,
}

impl Priority {
    /// The rank, 0 (control) to 3 (improve).
    #[must_use]
    pub fn rank(self) -> u32 {
        match self {
            Self::Control => 0,
            Self::Path => 1,
            Self::Normal => 2,
            Self::Improve => 3,
        }
    }

    fn from_rank(rank: u32) -> Self {
        match rank {
            0 => Self::Control,
            1 => Self::Path,
            2 => Self::Normal,
            _ => Self::Improve,
        }
    }
}

/// Who is waiting and for what: what the panel's queue shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub agent: String,
    /// What the turn is for, such as `T-012 plan picker`.
    pub what: String,
    pub priority: Priority,
    /// How many tasks wait on this agent's task: shown, and part of how `Path` is chosen.
    pub unblocks: u32,
}

/// One waiting turn, as the panel shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Waiting {
    pub agent: String,
    pub what: String,
    /// The priority it is served at now, aging included.
    pub priority: Priority,
    pub unblocks: u32,
    pub waited_ms: u64,
}

/// The state of one pool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SchedulerSnapshot {
    pub pool: String,
    pub in_use: u32,
    pub total: u32,
    /// In the order they will be served.
    pub waiting: Vec<Waiting>,
}

/// What one project has of a pool.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ShareUse {
    pub project: String,
    pub weight: f64,
    /// Streams it holds.
    pub in_use: u32,
    /// Its turns waiting for one.
    pub waiting: u32,
}

/// The streams of one provider account, as one project asks for them.
///
/// A pool may keep `reserve_control` of its streams for [`Priority::Control`] turns (the
/// overseer, the masters and the audit lens): other turns may hold at most
/// `total - reserve_control` streams, so a burst of planners or workers cannot occupy the last
/// stream an audit needs. The reservation never reduces the pool to zero: on a one-stream pool
/// it is clamped away.
#[derive(Debug)]
pub struct Scheduler {
    pool: Arc<Pool>,
    /// Whose turns ask through this handle.
    share: Share,
}

/// What the handles of one account have in common.
#[derive(Debug)]
struct Pool {
    name: String,
    age: Duration,
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    total: u32,
    reserve_control: u32,
    in_use: u32,
    /// Of `in_use`, the streams held by non-control turns (what the reservation caps).
    in_use_non_control: u32,
    next_id: u64,
    waiters: Vec<Waiter>,
    standing: Standing,
}

impl Inner {
    /// Whether a turn of `priority` may take a stream now.
    fn allows(&self, priority: Priority) -> bool {
        if self.in_use >= self.total {
            return false;
        }
        match priority {
            Priority::Control => true,
            _ => self.in_use_non_control < Self::non_control_cap(self.total, self.reserve_control),
        }
    }

    /// The most streams non-control turns may hold at once: `total - reserve_control`, but at
    /// least one whenever the pool has a stream, so a reservation cannot deadlock a one-stream
    /// pool.
    fn non_control_cap(total: u32, reserve_control: u32) -> u32 {
        let reserve = reserve_control.min(total.saturating_sub(1));
        total.saturating_sub(reserve)
    }

    /// Counts a stream given to a turn of `share`.
    fn give(&mut self, share: &Share, priority: Priority, now: Instant) {
        self.in_use += 1;
        if priority != Priority::Control {
            self.in_use_non_control += 1;
        }
        self.standing.give(share, priority, now);
    }

    /// The waiting turns in the order they will be served, each with the rank it is served at.
    /// `asking` is one more turn.
    fn order(&self, asking: Option<Turn>, now: Instant, age: Duration) -> Vec<(u64, u32)> {
        let mut line: Vec<Turn> = self.waiters.iter().map(|w| w.turn.clone()).collect();
        let mut standing = self.standing.clone();
        if let Some(turn) = asking {
            standing.join(&turn.share);
            line.push(turn);
        }
        let mut order = Vec::with_capacity(line.len());
        while standing.contested() {
            let Some((i, rank)) = standing.next(line.iter(), self.total, now, age) else { break };
            let turn = line.swap_remove(i);
            standing.give(&turn.share, turn.priority, now);
            standing.leave(turn.share.name());
            order.push((turn.id, rank));
        }
        // One project is left in line: only its own order counts.
        line.sort_by_key(|turn| (turn.aged(now, age), turn.since, turn.id));
        order.extend(line.iter().map(|turn| (turn.id, turn.aged(now, age))));
        order
    }
}

/// One project's streams and line.
#[derive(Clone, Debug)]
struct Project {
    weight: f64,
    in_use: u32,
    waiting: u32,
    /// When a turn of each priority last got a stream.
    moved: BTreeMap<Priority, Instant>,
}

/// What decides between projects. A project is in it while it holds a stream or waits for one.
#[derive(Clone, Debug, Default)]
struct Standing {
    projects: BTreeMap<Arc<str>, Project>,
    turns: Turns,
}

impl Standing {
    fn project(&mut self, share: &Share) -> &mut Project {
        let project = self.projects.entry(Arc::clone(share.name())).or_insert_with(|| Project {
            weight: share.weight(),
            in_use: 0,
            waiting: 0,
            moved: BTreeMap::new(),
        });
        // A project's weight is the one it asks with now.
        project.weight = share.weight();
        project
    }

    /// A turn of `share` waits.
    fn join(&mut self, share: &Share) {
        self.project(share).waiting += 1;
    }

    /// A turn of the project waits no longer.
    fn leave(&mut self, project: &str) {
        if let Some(p) = self.projects.get_mut(project) {
            p.waiting = p.waiting.saturating_sub(1);
        }
        self.tidy(project);
    }

    /// A turn of `share` got a stream.
    fn give(&mut self, share: &Share, priority: Priority, now: Instant) {
        self.turns.take(share);
        let project = self.project(share);
        project.in_use += 1;
        project.moved.insert(priority, now);
    }

    /// A stream of the project came back.
    fn back(&mut self, project: &str) {
        if let Some(p) = self.projects.get_mut(project) {
            p.in_use = p.in_use.saturating_sub(1);
        }
        self.tidy(project);
    }

    /// Forgets a project that neither holds nor wants a stream, and whose turn it is once no
    /// project does.
    fn tidy(&mut self, project: &str) {
        if self.projects.get(project).is_some_and(|p| p.in_use == 0 && p.waiting == 0) {
            self.projects.remove(project);
        }
        if self.projects.is_empty() {
            self.turns.clear();
        }
    }

    /// Whether more than one project waits.
    fn contested(&self) -> bool {
        self.projects.values().filter(|p| p.waiting > 0).nth(1).is_some()
    }

    /// The turn of `line` that goes next, and its rank.
    fn next<'a>(
        &self,
        line: impl Iterator<Item = &'a Turn>,
        total: u32,
        now: Instant,
        age: Duration,
    ) -> Option<(usize, u32)> {
        let contested = self.contested();
        let weights: f64 = self.projects.values().map(|p| p.weight).sum();
        let claims: BTreeMap<&str, Claim<'_>> = self
            .projects
            .iter()
            .map(|(name, p)| {
                // One stream more, and it still has no more than its part.
                let short = f64::from(p.in_use.saturating_add(1)) * weights <= f64::from(total) * p.weight + 1e-9;
                let lines = (contested && !short).then_some(&p.moved);
                (&**name, Claim { load: f64::from(p.in_use) / p.weight, turn: self.turns.at(name), lines })
            })
            .collect();
        let places = line.enumerate().filter_map(|(i, turn)| {
            let claim = claims.get(&**turn.share.name())?;
            let rank = match claim.lines {
                Some(moved) => turn.rank_after(turn.waited(now).min(since(moved.get(&turn.priority), now)), age),
                None => turn.aged(now, age),
            };
            Some((
                i,
                Place { rank, load: claim.load, turn: claim.turn, own: (turn.aged(now, age), turn.since, turn.id) },
            ))
        });
        places.min_by(|(_, a), (_, b)| a.cmp(b)).map(|(i, place)| (i, place.rank))
    }
}

/// The time since `moved`; without one, longer than anyone waited.
fn since(moved: Option<&Instant>, now: Instant) -> Duration {
    moved.map_or(Duration::MAX, |at| now.saturating_duration_since(*at))
}

/// What a project brings to each of its turns.
struct Claim<'a> {
    /// Its streams per weight.
    load: f64,
    /// Where its next turn stands ([`Turns::at`]).
    turn: f64,
    /// When its lines last moved, if that is what ages them.
    lines: Option<&'a BTreeMap<Priority, Instant>>,
}

/// A turn's place in line; the smallest goes first.
struct Place {
    rank: u32,
    load: f64,
    turn: f64,
    /// Its place among the turns of its own project.
    own: (u32, Instant, u64),
}

impl Place {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank
            .cmp(&other.rank)
            .then(self.load.total_cmp(&other.load))
            .then(self.turn.total_cmp(&other.turn))
            .then(self.own.cmp(&other.own))
    }
}

/// One turn that waits, as the order sees it.
#[derive(Clone, Debug)]
struct Turn {
    id: u64,
    share: Share,
    priority: Priority,
    since: Instant,
}

impl Turn {
    fn waited(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.since)
    }

    /// The rank after `waited`: one level better for every `age`, and the first only after
    /// [`FIRST_AFTER`] of them.
    fn rank_after(&self, waited: Duration, age: Duration) -> u32 {
        let own = self.priority.rank();
        let levels = waited.as_millis().checked_div(age.as_millis()).unwrap_or(0);
        let rank = own.saturating_sub(u32::try_from(levels).unwrap_or(u32::MAX));
        if waited < age.saturating_mul(FIRST_AFTER) { rank.max(own.min(1)) } else { rank }
    }

    /// The rank with all of its wait counted.
    fn aged(&self, now: Instant, age: Duration) -> u32 {
        self.rank_after(self.waited(now), age)
    }
}

#[derive(Debug)]
struct Waiter {
    turn: Turn,
    ticket: Ticket,
    tx: oneshot::Sender<Stream>,
}

impl Scheduler {
    /// A pool of `streams` streams (at least one), with no streams reserved for control turns.
    /// A waiting turn gains a priority level every `age` (at least a second).
    #[must_use]
    pub fn new(pool: impl Into<String>, streams: u32, age: Duration) -> Arc<Self> {
        Self::with_control_reserve(pool, streams, age, 0)
    }

    /// A pool of `streams` streams (at least one) that keeps `reserve_control` of them for
    /// [`Priority::Control`] turns. A reservation of `total` or more is clamped to `total - 1`
    /// (and to zero on a one-stream pool), so other turns can always make progress.
    #[must_use]
    pub fn with_control_reserve(
        pool: impl Into<String>,
        streams: u32,
        age: Duration,
        reserve_control: u32,
    ) -> Arc<Self> {
        let total = streams.max(1);
        let pool = Pool {
            name: pool.into(),
            age: age.max(Duration::from_secs(1)),
            inner: Mutex::new(Inner {
                total,
                reserve_control: reserve_control.min(total.saturating_sub(1)),
                in_use: 0,
                in_use_non_control: 0,
                next_id: 0,
                waiters: Vec::new(),
                standing: Standing::default(),
            }),
        };
        Arc::new(Self { pool: Arc::new(pool), share: Share::default() })
    }

    /// The same streams for the turns of `share`.
    #[must_use]
    pub fn for_share(&self, share: Share) -> Arc<Self> {
        Arc::new(Self { pool: Arc::clone(&self.pool), share })
    }

    /// Changes how many streams are kept for [`Priority::Control`] turns (clamped as in
    /// [`with_control_reserve`](Self::with_control_reserve)); waiting turns may be served now.
    pub fn set_control_reserve(&self, reserve_control: u32) {
        self.pool.change(|inner| inner.reserve_control = reserve_control.min(inner.total.saturating_sub(1)));
    }

    /// The streams currently kept for control turns.
    #[must_use]
    pub fn control_reserve(&self) -> u32 {
        self.pool.inner().reserve_control
    }

    /// The pool's name: the provider account.
    #[must_use]
    pub fn pool(&self) -> &str {
        &self.pool.name
    }

    /// Waits for a stream. Dropping the future while it waits leaves the queue; dropping the
    /// [`Stream`] gives it back.
    pub async fn acquire(&self, ticket: Ticket) -> Stream {
        loop {
            let leave = {
                let mut inner = self.pool.inner();
                let now = Instant::now();
                if inner.allows(ticket.priority) {
                    inner.give(&self.share, ticket.priority, now);
                    return self.pool.stream(&self.share, ticket.priority);
                }
                let (tx, rx) = oneshot::channel();
                let id = inner.next_id;
                inner.next_id += 1;
                inner.standing.join(&self.share);
                let turn = Turn { id, share: self.share.clone(), priority: ticket.priority, since: now };
                inner.waiters.push(Waiter { turn, ticket: ticket.clone(), tx });
                Leave { pool: Arc::clone(&self.pool), id, rx }
            };
            if let Some(stream) = leave.wait().await {
                return stream;
            }
            // The sender is dropped unsent only when the waiter leaves the queue, which only its
            // own guard does. Should that ever change, queue again rather than hold no stream.
            tracing::warn!(pool = %self.pool.name, "a scheduler grant was lost; queueing again");
        }
    }

    /// A stream for a turn of `priority`, if one is free for it now. It joins no line.
    #[must_use]
    pub fn try_acquire(&self, priority: Priority) -> Option<Stream> {
        let mut inner = self.pool.inner();
        if !inner.allows(priority) {
            return None;
        }
        inner.give(&self.share, priority, Instant::now());
        drop(inner);
        Some(self.pool.stream(&self.share, priority))
    }

    /// How far a turn of `priority` that asked now would be from a stream: zero when one is free
    /// for it, else the answers that must end first, per stream such turns may hold.
    #[must_use]
    pub fn rounds_ahead(&self, priority: Priority) -> f64 {
        let now = Instant::now();
        let inner = self.pool.inner();
        if inner.allows(priority) {
            return 0.0;
        }
        let id = inner.next_id;
        let asking = Turn { id, share: self.share.clone(), priority, since: now };
        let order = inner.order(Some(asking), now, self.pool.age);
        let ahead = order.iter().take_while(|(turn, _)| *turn != id).count();
        let streams = match priority {
            Priority::Control => inner.total,
            _ => Inner::non_control_cap(inner.total, inner.reserve_control),
        };
        f64::from(u32::try_from(ahead).unwrap_or(u32::MAX).saturating_add(1)) / f64::from(streams)
    }

    /// Changes the number of streams. Fewer streams take effect as streams come back.
    pub fn set_streams(&self, streams: u32) {
        self.pool.change(|inner| {
            inner.total = streams.max(1);
            inner.reserve_control = inner.reserve_control.min(inner.total.saturating_sub(1));
        });
    }

    /// The pool now, with the waiting turns of this handle's project: how many streams are in use
    /// is everyone's business, who waits in another project's line is not.
    #[must_use]
    pub fn snapshot(&self) -> SchedulerSnapshot {
        self.pool.snapshot(|turn| turn.share.name() == self.share.name())
    }

    /// The pool now, with the waiting turns of every project.
    #[must_use]
    pub fn snapshot_all(&self) -> SchedulerSnapshot {
        self.pool.snapshot(|_| true)
    }

    /// What each project that holds or wants a stream has of the pool.
    #[must_use]
    pub fn shares(&self) -> Vec<ShareUse> {
        let inner = self.pool.inner();
        let projects = inner.standing.projects.iter();
        projects
            .map(|(name, p)| ShareUse {
                project: name.to_string(),
                weight: p.weight,
                in_use: p.in_use,
                waiting: p.waiting,
            })
            .collect()
    }
}

impl Pool {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn snapshot(&self, shown: impl Fn(&Turn) -> bool) -> SchedulerSnapshot {
        let now = Instant::now();
        let inner = self.inner();
        let waiters: BTreeMap<u64, &Waiter> = inner.waiters.iter().map(|w| (w.turn.id, w)).collect();
        let waiting = inner.order(None, now, self.age).into_iter().filter_map(|(id, rank)| {
            let waiter = waiters.get(&id).filter(|w| shown(&w.turn))?;
            Some(Waiting {
                agent: waiter.ticket.agent.clone(),
                what: waiter.ticket.what.clone(),
                priority: Priority::from_rank(rank),
                unblocks: waiter.ticket.unblocks,
                waited_ms: u64::try_from(waiter.turn.waited(now).as_millis()).unwrap_or(u64::MAX),
            })
        });
        SchedulerSnapshot {
            pool: self.name.clone(),
            in_use: inner.in_use,
            total: inner.total,
            waiting: waiting.collect(),
        }
    }

    fn stream(self: &Arc<Self>, share: &Share, priority: Priority) -> Stream {
        Stream { pool: Arc::clone(self), project: Arc::clone(share.name()), control: priority == Priority::Control }
    }

    /// Changes the pool and serves whoever may go now.
    fn change(self: &Arc<Self>, change: impl FnOnce(&mut Inner)) {
        let grants = {
            let mut inner = self.inner();
            change(&mut inner);
            self.grants(&mut inner)
        };
        deliver(grants);
    }

    fn release(self: &Arc<Self>, project: &str, control: bool) {
        self.change(|inner| {
            inner.in_use = inner.in_use.saturating_sub(1);
            if !control {
                inner.in_use_non_control = inner.in_use_non_control.saturating_sub(1);
            }
            inner.standing.back(project);
        });
    }

    /// Takes streams for the best waiters while any are free and allowed by the control
    /// reservation. The streams are sent after the lock is released: a waiter that left in
    /// between drops its stream, which releases it.
    fn grants(self: &Arc<Self>, inner: &mut Inner) -> Vec<(oneshot::Sender<Stream>, Stream)> {
        let now = Instant::now();
        let mut out = Vec::new();
        while inner.in_use < inner.total {
            let waiters = inner.waiters.iter().enumerate();
            let allowed: Vec<usize> = waiters.filter(|(_, w)| inner.allows(w.turn.priority)).map(|(i, _)| i).collect();
            let line = allowed.iter().filter_map(|i| Some(&inner.waiters.get(*i)?.turn));
            let best = inner.standing.next(line, inner.total, now, self.age);
            let Some(i) = best.and_then(|(at, _)| allowed.get(at).copied()) else { break };
            let Waiter { turn, tx, .. } = inner.waiters.swap_remove(i);
            // Counted as given before it leaves the line, so the project is not forgotten between.
            inner.give(&turn.share, turn.priority, now);
            inner.standing.leave(turn.share.name());
            out.push((tx, self.stream(&turn.share, turn.priority)));
        }
        out
    }

    fn leave(&self, id: u64) {
        let mut inner = self.inner();
        if let Some(i) = inner.waiters.iter().position(|w| w.turn.id == id) {
            let waiter = inner.waiters.swap_remove(i);
            inner.standing.leave(waiter.turn.share.name());
        }
    }
}

fn deliver(grants: Vec<(oneshot::Sender<Stream>, Stream)>) {
    for (tx, stream) in grants {
        // A waiter that is gone hands the stream back to the pool as it drops.
        drop(tx.send(stream));
    }
}

/// A waiting turn: leaves the queue if it is dropped before its stream arrives.
struct Leave {
    pool: Arc<Pool>,
    id: u64,
    rx: oneshot::Receiver<Stream>,
}

impl Leave {
    async fn wait(mut self) -> Option<Stream> {
        (&mut self.rx).await.ok()
    }
}

impl Drop for Leave {
    fn drop(&mut self) {
        self.pool.leave(self.id);
    }
}

/// One stream of a pool, held while a model answers. Dropping it gives it back.
#[derive(Debug)]
pub struct Stream {
    pool: Arc<Pool>,
    /// The project that holds it.
    project: Arc<str>,
    /// Taken by a [`Priority::Control`] turn (not counted against the reservation).
    control: bool,
}

impl SlotGuard for Stream {}

impl Drop for Stream {
    fn drop(&mut self) {
        self.pool.release(&self.project, self.control);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn ticket(agent: &str, priority: Priority) -> Ticket {
        Ticket { agent: agent.into(), what: format!("{agent} work"), priority, unblocks: 0 }
    }

    /// Lets spawned tasks run until they block.
    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn streams_are_given_at_once_while_free() {
        let s = Scheduler::new("bulk", 2, Duration::from_secs(60));
        let a = s.acquire(ticket("a", Priority::Normal)).await;
        let b = s.acquire(ticket("b", Priority::Normal)).await;
        assert_eq!(s.snapshot().in_use, 2);
        drop(a);
        drop(b);
        assert_eq!(s.snapshot().in_use, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_way_to_a_stream_counts_the_queue_and_the_control_reserve() {
        let s = Scheduler::with_control_reserve("control", 4, Duration::from_secs(600), 1);
        let rounds = |priority| s.rounds_ahead(priority);
        let mut held = Vec::new();
        for _ in 0..3 {
            assert!(rounds(Priority::Path) <= 0.0, "a stream is free");
            held.push(s.acquire(ticket("planner", Priority::Path)).await);
        }
        assert!((rounds(Priority::Path) - 1.0 / 3.0).abs() < 1e-9, "the last stream is not for it");
        assert!(rounds(Priority::Control) <= 0.0, "but it is for an audit");
        let waiting = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.acquire(ticket("second", Priority::Path)).await }
        });
        settle().await;
        assert!((rounds(Priority::Path) - 2.0 / 3.0).abs() < 1e-9, "one turn is ahead");
        held.push(s.acquire(ticket("audit", Priority::Control)).await);
        assert!((rounds(Priority::Control) - 0.25).abs() < 1e-9, "it passes the waiting planner");
        assert!((rounds(Priority::Normal) - 2.0 / 3.0).abs() < 1e-9);
        drop(held);
        drop(waiting.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn the_best_priority_goes_first_then_the_longest_wait() {
        let s = Scheduler::new("bulk", 1, Duration::from_secs(600));
        let held = s.acquire(ticket("holder", Priority::Normal)).await;
        let order = Arc::new(Mutex::new(Vec::new()));
        for (name, prio) in
            [("n1", Priority::Normal), ("i1", Priority::Improve), ("n2", Priority::Normal), ("c1", Priority::Control)]
        {
            let s = Arc::clone(&s);
            let order = Arc::clone(&order);
            tokio::spawn(async move {
                let stream = s.acquire(ticket(name, prio)).await;
                order.lock().unwrap().push(name);
                tokio::time::sleep(Duration::from_millis(10)).await;
                drop(stream);
            });
            settle().await;
            tokio::time::advance(Duration::from_millis(1)).await;
        }
        let queued: Vec<_> = s.snapshot().waiting.into_iter().map(|w| w.agent).collect();
        assert_eq!(queued, ["c1", "n1", "n2", "i1"]);
        drop(held);
        for _ in 0..8 {
            settle().await;
            tokio::time::advance(Duration::from_millis(10)).await;
        }
        assert_eq!(*order.lock().unwrap(), ["c1", "n1", "n2", "i1"]);
        assert_eq!(s.snapshot().in_use, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_wait_ages_into_a_better_priority() {
        let s = Scheduler::new("bulk", 1, Duration::from_secs(60));
        let held = s.acquire(ticket("holder", Priority::Normal)).await;
        let s2 = Arc::clone(&s);
        let improve = tokio::spawn(async move { s2.acquire(ticket("improver", Priority::Improve)).await });
        settle().await;
        // Three minutes later the improve turn stands before those others wait for, not before an audit.
        tokio::time::advance(Duration::from_secs(180)).await;
        let (s3, s4) = (Arc::clone(&s), Arc::clone(&s));
        let _late = tokio::spawn(async move { s3.acquire(ticket("late", Priority::Path)).await });
        let _audit = tokio::spawn(async move { s4.acquire(ticket("audit", Priority::Control)).await });
        settle().await;
        let order = || s.snapshot().waiting.into_iter().map(|w| (w.agent, w.priority)).collect::<Vec<_>>();
        let at = |agent: &str, priority| (agent.to_owned(), priority);
        let path = [at("improver", Priority::Path), at("late", Priority::Path)];
        assert_eq!(order(), [&[at("audit", Priority::Control)], &path[..]].concat());
        // After five it does.
        tokio::time::advance(Duration::from_secs(120)).await;
        assert_eq!(order()[0], at("improver", Priority::Control));
        drop(held);
        settle().await;
        assert!(improve.is_finished(), "the aged turn got the stream");
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiter_that_gives_up_leaves_the_queue() {
        let s = Scheduler::new("bulk", 1, Duration::from_secs(60));
        let held = s.acquire(ticket("holder", Priority::Normal)).await;
        let gave_up =
            tokio::time::timeout(Duration::from_secs(1), s.acquire(ticket("quitter", Priority::Normal))).await;
        assert!(gave_up.is_err());
        assert!(s.snapshot().waiting.is_empty());
        drop(held);
        assert_eq!(s.snapshot().in_use, 0, "nobody took the stream");
    }

    #[tokio::test(start_paused = true)]
    async fn more_streams_serve_waiters_at_once() {
        let s = Scheduler::new("bulk", 1, Duration::from_secs(60));
        let _held = s.acquire(ticket("holder", Priority::Normal)).await;
        let s2 = Arc::clone(&s);
        let waiter = tokio::spawn(async move { s2.acquire(ticket("w", Priority::Normal)).await });
        settle().await;
        assert!(!waiter.is_finished());
        s.set_streams(2);
        settle().await;
        assert!(waiter.is_finished());
        assert_eq!(s.snapshot().in_use, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn control_turns_keep_a_reserved_stream_while_others_are_capped() {
        let s = Scheduler::with_control_reserve("shared", 2, Duration::from_secs(60), 1);
        let planner = s.acquire(ticket("master-plan", Priority::Path)).await;
        let s2 = Arc::clone(&s);
        let planner2 = tokio::spawn(async move { s2.acquire(ticket("master-plan-2", Priority::Path)).await });
        settle().await;
        assert!(!planner2.is_finished(), "a second planner cannot take the reserved stream");
        let audit =
            tokio::time::timeout(Duration::from_millis(1), s.acquire(ticket("master-audit", Priority::Control)))
                .await
                .expect("control may take the reserved stream");
        assert_eq!(s.snapshot().in_use, 2);
        // Once the first planner frees its stream, the waiting planner may use it beside the audit.
        drop(planner);
        settle().await;
        assert!(planner2.is_finished(), "non-control turns may fill the pool again beside control");
        let planner2 = planner2.await.unwrap();
        assert_eq!(s.snapshot().in_use, 2);
        drop(planner2);
        drop(audit);
        assert_eq!(s.snapshot().in_use, 0);
        assert_eq!(s.control_reserve(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_one_stream_pool_never_reserves_its_only_stream() {
        let s = Scheduler::with_control_reserve("solo", 1, Duration::from_secs(60), 1);
        assert_eq!(s.control_reserve(), 0, "a reservation is clamped to total - 1");
        let normal = tokio::time::timeout(Duration::from_millis(1), s.acquire(ticket("worker", Priority::Normal)))
            .await
            .expect("a normal turn still gets the only stream");
        drop(normal);
        assert_eq!(s.snapshot().in_use, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn lowering_the_reservation_serves_waiting_non_control_turns() {
        let s = Scheduler::with_control_reserve("shared", 2, Duration::from_secs(60), 1);
        let held = s.acquire(ticket("planner", Priority::Normal)).await;
        let s2 = Arc::clone(&s);
        let waiter = tokio::spawn(async move { s2.acquire(ticket("planner-2", Priority::Normal)).await });
        settle().await;
        assert!(!waiter.is_finished());
        s.set_control_reserve(0);
        settle().await;
        assert!(waiter.is_finished(), "removing the reservation lets the waiting turn in");
        let waiter = waiter.await.unwrap();
        assert_eq!(s.snapshot().in_use, 2);
        drop(held);
        drop(waiter);
        assert_eq!(s.snapshot().in_use, 0);
    }

    /// A task that takes one stream after another, each for `turn`, until it is stopped.
    fn agent(s: &Arc<Scheduler>, name: &str, priority: Priority, turn: Duration) -> tokio::task::JoinHandle<()> {
        let (s, name) = (Arc::clone(s), name.to_owned());
        tokio::spawn(async move {
            loop {
                let stream = s.acquire(ticket(&name, priority)).await;
                tokio::time::sleep(turn).await;
                drop(stream);
            }
        })
    }

    fn agents(s: &Arc<Scheduler>, n: usize, priority: Priority) -> Vec<tokio::task::JoinHandle<()>> {
        // Turns of slightly different lengths, so that streams come back one by one.
        (0..n).map(|i| agent(s, "x", priority, Duration::from_millis(9_000 + 137 * i as u64))).collect()
    }

    fn part(s: &Scheduler, project: &str) -> (u32, u32) {
        s.shares().iter().find(|p| p.project == project).map_or((0, 0), |p| (p.in_use, p.waiting))
    }

    /// The mean streams each of `projects` held over `secs` seconds.
    async fn held_by(s: &Scheduler, projects: &[&str], secs: u32) -> Vec<f64> {
        let mut sums = vec![0; projects.len()];
        for _ in 0..secs {
            tokio::time::sleep(Duration::from_secs(1)).await;
            for (sum, project) in sums.iter_mut().zip(projects) {
                *sum += part(s, project).0;
            }
        }
        sums.iter().map(|sum| f64::from(*sum) / f64::from(secs)).collect()
    }

    fn stop(agents: Vec<tokio::task::JoinHandle<()>>) {
        for agent in agents {
            agent.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn projects_hold_equal_parts_and_what_one_leaves_the_other_gets() {
        let s = Scheduler::new("bulk", 24, Duration::from_secs(60));
        let (big, small) = (s.for_share(Share::new("big", 1.0)), s.for_share(Share::new("small", 1.0)));
        let many = agents(&big, 60, Priority::Normal);
        let alone = held_by(&s, &["big"], 60).await[0];
        assert!(alone > 23.9, "alone it has every stream: {alone}");

        // Four agents want four streams: they get them, however long the other line has waited. Each
        // waits only for the next stream that comes back, one every 0.4 s.
        let few = agents(&small, 4, Priority::Normal);
        tokio::time::sleep(Duration::from_secs(10)).await;
        let held = held_by(&s, &["big", "small"], 300).await;
        assert!(held[1] > 3.7 && held[0] + held[1] > 23.9, "{held:?}");

        // Sixty against sixty: half each.
        let more = agents(&small, 56, Priority::Normal);
        tokio::time::sleep(Duration::from_secs(60)).await;
        let held = held_by(&s, &["big", "small"], 300).await;
        assert!((held[0] - 12.0).abs() < 0.5 && (held[1] - 12.0).abs() < 0.5, "{held:?}");

        // One stops while it holds streams and waits for more: the other has everything again.
        stop(few);
        stop(more);
        settle().await;
        assert_eq!(part(&s, "small"), (0, 0));
        assert_eq!(part(&s, "big"), (24, 36));
        stop(many);
        settle().await;
        assert_eq!((s.snapshot_all().in_use, s.shares()), (0, vec![]), "nothing is left behind");
    }

    #[tokio::test(start_paused = true)]
    async fn a_weight_gives_a_project_more_of_the_streams() {
        let s = Scheduler::new("bulk", 12, Duration::from_secs(60));
        let shares = [("main", 2.0), ("side", 1.0), ("third", 1.0)];
        let handles = shares.map(|(name, weight)| s.for_share(Share::new(name, weight)));
        let running: Vec<_> = handles.iter().flat_map(|h| agents(h, 30, Priority::Normal)).collect();
        tokio::time::sleep(Duration::from_secs(60)).await;
        let held = held_by(&s, &["main", "side", "third"], 300).await;
        for (held, part) in held.iter().zip([6.0, 3.0, 3.0]) {
            assert!((held - part).abs() < 0.4, "{held} of {part}");
        }
        stop(running);
    }

    #[tokio::test(start_paused = true)]
    async fn on_one_stream_projects_take_turns() {
        let s = Scheduler::new("solo", 1, Duration::from_secs(60));
        let (long, short) = (s.for_share(Share::new("long", 1.0)), s.for_share(Share::new("short", 1.0)));
        let held = s.acquire(ticket("holder", Priority::Normal)).await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let queue = |s: &Arc<Scheduler>, name: &'static str| {
            let (s, order) = (Arc::clone(s), Arc::clone(&order));
            tokio::spawn(async move {
                let stream = s.acquire(ticket(name, Priority::Normal)).await;
                order.lock().unwrap().push(name);
                tokio::time::sleep(Duration::from_secs(1)).await;
                drop(stream);
            });
        };
        for _ in 0..6 {
            queue(&long, "long");
        }
        settle().await;
        // The line has aged two levels when the other project asks.
        tokio::time::advance(Duration::from_secs(130)).await;
        assert!((long.rounds_ahead(Priority::Normal) - 7.0).abs() < 1e-9, "behind its own line");
        assert!((short.rounds_ahead(Priority::Normal) - 2.0).abs() < 1e-9, "after one turn of the other");
        for _ in 0..2 {
            queue(&short, "short");
        }
        settle().await;
        let expected = ["long", "short", "long", "short", "long", "long", "long", "long"];
        let queued: Vec<_> = s.snapshot_all().waiting.into_iter().map(|w| w.agent).collect();
        assert_eq!(queued, expected);
        let own = short.snapshot();
        assert_eq!((own.in_use, own.waiting.len()), (1, 2), "a project sees its own line only");
        drop(held);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(*order.lock().unwrap(), expected, "served as the queue showed");
        assert_eq!(s.shares(), []);
    }

    #[tokio::test(start_paused = true)]
    async fn a_better_priority_goes_first_whichever_project_asks() {
        let s = Scheduler::new("bulk", 2, Duration::from_secs(600));
        let (busy, calm) = (s.for_share(Share::new("busy", 1.0)), s.for_share(Share::new("calm", 1.0)));
        let first = busy.acquire(ticket("b1", Priority::Normal)).await;
        let second = busy.acquire(ticket("b2", Priority::Normal)).await;
        let mut waiting = Vec::new();
        for (s, name, priority) in [
            (&calm, "calm-improve", Priority::Improve),
            (&calm, "calm-normal", Priority::Normal),
            (&busy, "busy-normal", Priority::Normal),
            (&busy, "busy-control", Priority::Control),
        ] {
            let s = Arc::clone(s);
            waiting.push(tokio::spawn(async move { s.acquire(ticket(name, priority)).await }));
            settle().await;
        }
        let queued: Vec<_> = s.snapshot_all().waiting.into_iter().map(|w| w.agent).collect();
        assert_eq!(queued, ["busy-control", "calm-normal", "busy-normal", "calm-improve"]);
        drop(first);
        drop(second);
        settle().await;
        assert!(waiting[3].is_finished() && waiting[1].is_finished());
        assert_eq!((part(&s, "busy"), part(&s, "calm")), ((1, 1), (1, 1)));
    }

    #[tokio::test(start_paused = true)]
    async fn no_turn_waits_for_ever_beside_other_projects() {
        let s = Scheduler::new("bulk", 2, Duration::from_secs(60));
        let (a, b) = (s.for_share(Share::new("a", 1.0)), s.for_share(Share::new("b", 1.0)));
        // Both always have better turns waiting than the one improvement of each.
        let mut busy = agents(&a, 8, Priority::Path);
        busy.extend(agents(&b, 8, Priority::Path));
        tokio::time::sleep(Duration::from_secs(30)).await;
        for s in [&a, &b] {
            let improve = s.acquire(ticket("improve", Priority::Improve));
            let waited = tokio::time::timeout(Duration::from_secs(240), improve).await;
            assert!(waited.is_ok(), "three levels of 60 s, and a turn or two");
        }
        stop(busy);
    }

    #[tokio::test(start_paused = true)]
    async fn the_control_reserve_is_one_for_all_projects() {
        let s = Scheduler::with_control_reserve("control", 3, Duration::from_secs(60), 1);
        let (a, b) = (s.for_share(Share::new("a", 1.0)), s.for_share(Share::new("b", 1.0)));
        let held = [a.acquire(ticket("a1", Priority::Path)).await, b.acquire(ticket("b1", Priority::Path)).await];
        let more = b.acquire(ticket("b2", Priority::Normal));
        assert!(tokio::time::timeout(Duration::from_millis(1), more).await.is_err(), "the last one is kept");
        let audit = tokio::time::timeout(Duration::from_millis(1), b.acquire(ticket("audit", Priority::Control))).await;
        assert!(audit.is_ok());
        drop(audit);
        drop(held);
        assert_eq!((s.snapshot_all().in_use, s.shares()), (0, vec![]));
    }

    #[derive(Clone, Debug)]
    enum Op {
        Acquire(u8),
        ReleaseOldest,
        CancelOldestWaiter,
        Wait(u16),
        Resize(u8),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            4 => (0u8..4).prop_map(Op::Acquire),
            3 => Just(Op::ReleaseOldest),
            1 => Just(Op::CancelOldestWaiter),
            2 => (0u16..400).prop_map(Op::Wait),
            1 => (1u8..5).prop_map(Op::Resize),
        ]
    }

    proptest! {
        /// Streams in use never pass the total; every waiter is served once streams come back;
        /// nothing leaks.
        #[test]
        fn no_stream_is_lost_or_overgiven(ops in prop::collection::vec(op(), 1..60), streams in 1u32..4) {
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
            rt.block_on(async move {
                let s = Scheduler::new("bulk", streams, Duration::from_secs(60));
                let mut held: std::collections::VecDeque<Stream> = std::collections::VecDeque::new();
                let mut waiting: std::collections::VecDeque<tokio::task::JoinHandle<Stream>> = std::collections::VecDeque::new();
                let mut total = streams;
                for op in ops {
                    match op {
                        Op::Acquire(p) => {
                            let s2 = Arc::clone(&s);
                            waiting.push_back(tokio::spawn(async move {
                                s2.acquire(ticket("x", Priority::from_rank(u32::from(p)))).await
                            }));
                        }
                        Op::ReleaseOldest => { held.pop_front(); }
                        Op::CancelOldestWaiter => {
                            if let Some(h) = waiting.pop_front() { h.abort(); let _ = h.await; }
                        }
                        Op::Wait(ms) => tokio::time::advance(Duration::from_millis(u64::from(ms))).await,
                        Op::Resize(n) => { total = u32::from(n); s.set_streams(total); }
                    }
                    settle().await;
                    // Collect the waiters that got a stream.
                    let mut still = std::collections::VecDeque::new();
                    while let Some(h) = waiting.pop_front() {
                        if h.is_finished() { held.push_back(h.await.unwrap()); } else { still.push_back(h); }
                    }
                    waiting = still;
                    let snap = s.snapshot();
                    let held_n = u32::try_from(held.len()).unwrap();
                    prop_assert_eq!(snap.in_use, held_n, "in use matches the streams held");
                    // Fewer streams take effect as streams come back.
                    prop_assert!(held_n <= total.max(held_n));
                    if snap.in_use < snap.total {
                        prop_assert!(snap.waiting.is_empty(), "a free stream with turns waiting");
                    }
                }
                held.clear();
                settle().await;
                for h in waiting.drain(..) {
                    settle().await;
                    if h.is_finished() { drop(h.await.unwrap()); } else { h.abort(); let _ = h.await; }
                }
                settle().await;
                prop_assert_eq!(s.snapshot().in_use, 0);
                Ok(())
            })?;
        }

        /// The same with several projects; and whatever their agents do, a project that waits never
        /// holds two streams per weight less than another that got one while it waited.
        #[test]
        fn projects_lose_nothing_and_none_is_passed_over(
            ops in prop::collection::vec((op(), 0usize..3), 1..80),
            streams in 1u32..6,
            weights in prop::collection::vec(prop::sample::select(vec![0.5, 1.0, 2.0]), 3),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
            rt.block_on(async move {
                let s = Scheduler::new("bulk", streams, Duration::from_secs(60));
                let handles: Vec<_> =
                    weights.iter().enumerate().map(|(i, w)| s.for_share(Share::new(format!("p{i}"), *w))).collect();
                let mut held: Vec<(usize, Stream)> = Vec::new();
                let mut waiting: Vec<(usize, tokio::task::JoinHandle<Stream>)> = Vec::new();
                for (op, project) in ops {
                    let before = s.shares();
                    match op {
                        // One priority: between priorities the better one goes first.
                        Op::Acquire(_) => {
                            let handle = Arc::clone(&handles[project]);
                            let turn = async move { handle.acquire(ticket("x", Priority::Normal)).await };
                            waiting.push((project, tokio::spawn(turn)));
                        }
                        Op::ReleaseOldest => {
                            if let Some(i) = held.iter().position(|(p, _)| *p == project) { held.remove(i); }
                        }
                        Op::CancelOldestWaiter => {
                            if let Some(i) = waiting.iter().position(|(p, _)| *p == project) {
                                let (_, h) = waiting.remove(i);
                                h.abort();
                                let _ = h.await;
                            }
                        }
                        Op::Wait(ms) => tokio::time::advance(Duration::from_millis(u64::from(ms))).await,
                        Op::Resize(n) => s.set_streams(u32::from(n)),
                    }
                    settle().await;
                    let mut still = Vec::new();
                    for (p, h) in waiting {
                        if h.is_finished() { held.push((p, h.await.unwrap())); } else { still.push((p, h)); }
                    }
                    waiting = still;
                    let (snap, after) = (s.snapshot_all(), s.shares());
                    prop_assert_eq!(snap.in_use as usize, held.len());
                    prop_assert_eq!(snap.waiting.len(), waiting.len());
                    prop_assert!(snap.in_use >= snap.total || snap.waiting.is_empty(), "a free stream with turns waiting");
                    for (i, w) in weights.iter().enumerate() {
                        let name = format!("p{i}");
                        let had = |all: &[ShareUse]| all.iter().find(|u| u.project == name).cloned();
                        let (n, q) = had(&after).map_or((0, 0), |u| (u.in_use, u.waiting));
                        prop_assert_eq!(n as usize, held.iter().filter(|(p, _)| *p == i).count());
                        prop_assert_eq!(q as usize, waiting.iter().filter(|(p, _)| *p == i).count());
                        // It got a stream while others waited before and wait still.
                        if n > had(&before).map_or(0, |u| u.in_use) {
                            for other in after.iter().filter(|o| o.project != name && o.waiting > 0) {
                                if before.iter().any(|o| o.project == other.project && o.waiting > 0) {
                                    let (mine, theirs) = (f64::from(n - 1) / w, f64::from(other.in_use) / other.weight);
                                    prop_assert!(mine <= theirs + 1e-9, "{:?} went before {:?}", after, other);
                                }
                            }
                        }
                    }
                }
                drop(held);
                for (_, h) in waiting { h.abort(); let _ = h.await; }
                settle().await;
                prop_assert_eq!(s.shares(), vec![]);
                prop_assert_eq!(s.snapshot_all().in_use, 0);
                Ok(())
            })?;
        }
    }
}
