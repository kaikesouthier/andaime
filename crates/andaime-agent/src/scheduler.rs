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

mod order;
mod pool;

pub use pool::Stream;

use andaime_provider::Share;
use order::{Standing, Turn};
use pool::{Inner, Leave, Pool, Waiter};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// How urgent a turn is. Lower goes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    /// The overseer and the masters: the agents that keep the machine running.
    Control,
    /// Urgent work for a goal of the project that does not work. The machine finds that out itself: nobody can ask
    /// for it.
    #[serde(skip_deserializing)]
    Goal,
    /// A task others depend on.
    Path,
    /// Everything else.
    Normal,
    /// Improvement work, done when nothing else waits.
    Improve,
}

impl Priority {
    /// The rank, 0 (control) to 4 (improve).
    #[must_use]
    pub fn rank(self) -> u32 {
        match self {
            Self::Control => 0,
            Self::Goal => 1,
            Self::Path => 2,
            Self::Normal => 3,
            Self::Improve => 4,
        }
    }

    fn from_rank(rank: u32) -> Self {
        match rank {
            0 => Self::Control,
            1 => Self::Goal,
            2 => Self::Path,
            3 => Self::Normal,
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

#[cfg(test)]
#[path = "scheduler_tests.rs"]
mod tests;
