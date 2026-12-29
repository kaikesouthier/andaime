//! The streams of one account: who holds them, who waits, and who gets one that comes back.

use super::order::{Standing, Turn};
use super::{Priority, SchedulerSnapshot, Ticket, Waiting};
use andaime_provider::{Share, SlotGuard};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// What the handles of one account have in common.
#[derive(Debug)]
pub(super) struct Pool {
    pub(super) name: String,
    pub(super) age: Duration,
    pub(super) inner: Mutex<Inner>,
}

#[derive(Debug)]
pub(super) struct Inner {
    pub(super) total: u32,
    pub(super) reserve_control: u32,
    pub(super) in_use: u32,
    /// Of `in_use`, the streams held by non-control turns (what the reservation caps).
    pub(super) in_use_non_control: u32,
    pub(super) next_id: u64,
    pub(super) waiters: Vec<Waiter>,
    pub(super) standing: Standing,
}

impl Inner {
    /// Whether a turn of `priority` may take a stream now.
    pub(super) fn allows(&self, priority: Priority) -> bool {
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
    pub(super) fn non_control_cap(total: u32, reserve_control: u32) -> u32 {
        let reserve = reserve_control.min(total.saturating_sub(1));
        total.saturating_sub(reserve)
    }

    /// Counts a stream given to a turn of `share`.
    pub(super) fn give(&mut self, share: &Share, priority: Priority, now: Instant) {
        self.in_use += 1;
        if priority != Priority::Control {
            self.in_use_non_control += 1;
        }
        self.standing.give(share, priority, now);
    }

    /// The waiting turns in the order they will be served, each with the rank it is served at.
    /// `asking` is one more turn.
    pub(super) fn order(&self, asking: Option<Turn>, now: Instant, age: Duration) -> Vec<(u64, u32)> {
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

#[derive(Debug)]
pub(super) struct Waiter {
    pub(super) turn: Turn,
    pub(super) ticket: Ticket,
    pub(super) tx: oneshot::Sender<Stream>,
}

impl Pool {
    pub(super) fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn snapshot(&self, shown: impl Fn(&Turn) -> bool) -> SchedulerSnapshot {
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

    pub(super) fn stream(self: &Arc<Self>, share: &Share, priority: Priority) -> Stream {
        Stream { pool: Arc::clone(self), project: Arc::clone(share.name()), control: priority == Priority::Control }
    }

    /// Changes the pool and serves whoever may go now.
    pub(super) fn change(self: &Arc<Self>, change: impl FnOnce(&mut Inner)) {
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
pub(super) struct Leave {
    pub(super) pool: Arc<Pool>,
    pub(super) id: u64,
    pub(super) rx: oneshot::Receiver<Stream>,
}

impl Leave {
    pub(super) async fn wait(mut self) -> Option<Stream> {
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
