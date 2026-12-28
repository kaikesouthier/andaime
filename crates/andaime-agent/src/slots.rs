//! The stream a request takes from a route's scheduler before it goes out, and the way out of a long line.
//!
//! A turn is planned once and may then wait for minutes: turns of projects that are tied to one server
//! stand in its line, and nobody of them can go anywhere else. One that can looks around while it
//! waits. The first other route with a free stream gets it ([`SchedulerSlots::left_for`]).

use crate::scheduler::{Scheduler, Stream, Ticket};
use crate::session::{Gate, ModelRoute, RouteKey, route_key};
use andaime_provider::{SlotGuard, SlotSource};
use async_trait::async_trait;
use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The gate is read again for a turn that waited this long for its stream; before, it was just read.
const GATE_AGE: Duration = Duration::from_secs(1);
/// A turn stays in its line for this long before it looks at other routes, and then looks this often.
const LOOK_AFTER: Duration = Duration::from_secs(3);
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// A route that would start it later than this is not free.
const START_WAIT_MS: u64 = 2000;

/// Takes a stream from a route's scheduler pool for each attempt of a request, from before the
/// provider limiter paces its start until its answer ends, not while it backs off between attempts.
pub(crate) struct SchedulerSlots {
    scheduler: Arc<Scheduler>,
    ticket: Ticket,
    stop: CancellationToken,
    /// The session's [`Ctl::gate`](crate::Ctl).
    gate: Option<Arc<dyn Gate>>,
    /// The routes the request may go to instead, the best one first.
    others: Vec<ModelRoute>,
    /// A stream it holds already, for its first attempt.
    held: Mutex<Option<Stream>>,
    left: Mutex<Option<(RouteKey, Stream)>>,
}

impl SchedulerSlots {
    pub(crate) fn new(
        scheduler: Arc<Scheduler>,
        ticket: Ticket,
        stop: CancellationToken,
        gate: Option<Arc<dyn Gate>>,
    ) -> Self {
        let (held, left) = (Mutex::new(None), Mutex::new(None));
        Self { scheduler, ticket, stop, gate, others: Vec::new(), held, left }
    }

    /// With a stream of its route that it holds already, and `others` to go to when it has to wait.
    pub(crate) fn or_elsewhere(mut self, held: Option<Stream>, others: Vec<ModelRoute>) -> Self {
        self.held = Mutex::new(held);
        self.others = others;
        self
    }

    /// The route the request left its line for, with a stream there. It did not start then.
    pub(crate) fn left_for(&self) -> Option<(RouteKey, Stream)> {
        self.left.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// A stream of the route; none when the request leaves the line for another one.
    async fn stream(&self) -> Option<Stream> {
        // It keeps its place meanwhile.
        let mut waiting = pin!(self.scheduler.acquire(self.ticket.clone()));
        let mut look = pin!(tokio::time::sleep(LOOK_AFTER));
        loop {
            tokio::select! {
                biased;
                stream = &mut waiting => return Some(stream),
                () = &mut look, if !self.others.is_empty() => {
                    if let Some(found) = self.others.iter().find_map(|route| self.free(route)) {
                        *self.left.lock().unwrap_or_else(PoisonError::into_inner) = Some(found);
                        return None;
                    }
                    look.as_mut().reset(Instant::now() + LOOK_EVERY);
                }
            }
        }
    }

    /// A stream of `route`, if it could send the request at once.
    fn free(&self, route: &ModelRoute) -> Option<(RouteKey, Stream)> {
        let load = route.provider.load();
        let full = load.capacity > 0 && load.in_use.saturating_add(load.queued) >= load.capacity;
        if full || load.start_wait_ms > START_WAIT_MS || !route.breaker.blocked_for().is_zero() {
            return None;
        }
        let stream = route.scheduler.try_acquire(self.ticket.priority)?;
        Some((route_key(route), stream))
    }
}

#[async_trait]
impl SlotSource for SchedulerSlots {
    async fn acquire(&self, cancel: &CancellationToken) -> Option<Box<dyn SlotGuard>> {
        loop {
            let asked = Instant::now();
            // It waited for this one in another route's line.
            let held = self.held.lock().unwrap_or_else(PoisonError::into_inner).take();
            let waited = held.is_some();
            let stream = tokio::select! {
                biased;
                () = cancel.cancelled() => return None,
                () = self.stop.cancelled() => return None,
                stream = async { if held.is_some() { held } else { self.stream().await } } => stream?,
            };
            let gate = self.gate.as_ref().filter(|_| waited || asked.elapsed() >= GATE_AGE);
            let Some(gate) = gate else { return Some(Box::new(stream)) };
            if !gate.is_closed().await {
                return Some(Box::new(stream));
            }
            // The run was paused while this turn waited: the stream is for the next in line.
            drop(stream);
            if !gate.wait(&self.stop, cancel).await {
                // It ends with its session, which is told by one of these.
                tokio::select! {
                    () = cancel.cancelled() => {}
                    () = self.stop.cancelled() => {}
                }
                return None;
            }
        }
    }

    /// A stop ends the wait for a start too: nothing is out yet.
    async fn withdrawn(&self) {
        self.stop.cancelled().await;
    }
}
