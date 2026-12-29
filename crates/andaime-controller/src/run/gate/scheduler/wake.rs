//! When the gate looks again: something it acts on changed, or its next deadline came.

use super::{AttemptDone, BatchDone, GateScheduler};
use crate::hub::HubEvent;
use crate::run::RunEvent;
use crate::run::gate::{Gate, GateWorker};
use andaime_store::{AgentRow, AgentState};
use std::collections::HashSet;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::task::{Id as TaskId, JoinError};
use tokio::time::Instant;

/// The least time between two passes that an event or a deadline asks for. A busy run emits
/// hundreds of events a minute, and one pass answers them all.
pub(super) const TICK_GAP: Duration = Duration::from_millis(250);

enum Wake {
    Shutdown,
    Event,
    Join(Option<Result<(TaskId, Box<AttemptDone>), JoinError>>),
    BatchJoin(Option<Result<(TaskId, Box<BatchDone>), JoinError>>),
    Timeout,
}

/// How one scheduler tick ended after settling was attempted.
pub(super) enum SettleEnd {
    Done,
    Stopped,
    Continue,
}

impl GateScheduler {
    /// Begins a pass: takes in every event so far, which this pass answers, and drops the
    /// deadlines that have passed. One left behind would end every wait at once, for as long as
    /// nothing uses the entry it belongs to (all slots full, say).
    pub(super) fn begin_tick(
        &mut self,
        events: &mut broadcast::Receiver<RunEvent>,
        workers: &mut Option<broadcast::Receiver<HubEvent>>,
    ) {
        let now = Instant::now();
        self.last_tick = now;
        while let Some(event) = drain(events) {
            self.settle_due |= event.is_none_or(|e| concerns_gate(&e));
        }
        if let Some(workers) = workers {
            while drain(workers).is_some() {}
        }
        // After the drain: a change from here on is an event the next wait still hears.
        let set = worker_set(&self.gate);
        self.settle_due |= set != self.seen_workers;
        self.seen_workers = set;
        self.retry_after.retain(|_, at| *at > now);
        self.batch_cleanup_retry_after.retain(|_, at| *at > now);
        self.resting.look(now);
        self.batch_retry_after = self.batch_retry_after.filter(|at| *at > now);
        if let Some(red) = &mut self.red_batch {
            red.until = red.until.filter(|at| *at > now);
        }
        self.room_retry = None;
    }

    /// Whether the run is paused now; a store read error counts as paused for claim/settle
    /// decisions so a transient failure never starts work during a pause.
    pub(super) async fn paused_now(&self) -> bool {
        match self.gate.run_paused().await {
            Ok(paused) => paused,
            Err(e) => {
                tracing::warn!(error = %e, "could not read whether the run is paused; treating it as paused");
                true
            }
        }
    }

    pub(super) async fn wait_paused(&mut self, events: &mut broadcast::Receiver<RunEvent>) -> bool {
        let shutdown = self.gate.ctx.shutdown.clone();
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => return false,
                ev = events.recv() => match ev {
                    Ok(RunEvent::Run | RunEvent::Gate) | Err(RecvError::Lagged(_)) => return true,
                    Ok(_) => {}
                    Err(RecvError::Closed) => {
                        shutdown.cancelled().await;
                        return false;
                    }
                },
            }
        }
    }

    /// Waits until another pass can find something new: an attempt or batch ended, an event that
    /// concerns the gate, another set of workers, or the next deadline. Returns false when the
    /// controller stops.
    pub(super) async fn wait_next(
        &mut self,
        events: &mut broadcast::Receiver<RunEvent>,
        workers: &mut Option<broadcast::Receiver<HubEvent>>,
        forced: Option<Instant>,
    ) -> bool {
        let shutdown = self.gate.ctx.shutdown.clone();
        // An attempt that ends is answered at once; everything else leaves the pause between passes.
        let rest = self.last_tick + TICK_GAP;
        let deadline = forced.or_else(|| self.next_deadline()).map(|at| at.max(rest));
        let mut heard = false;
        let has_running = !self.running.is_empty();
        let has_batch = !self.batch_running.is_empty();
        let wake = {
            let sleep = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(sleep);
            let running = &mut self.running;
            let batch_running = &mut self.batch_running;
            let run_event = async {
                gate_event(events).await;
                heard = true;
                tokio::time::sleep_until(rest).await;
            };
            tokio::pin!(run_event);
            let (gate, seen) = (&self.gate, &self.seen_workers);
            let worker_event = async {
                worker_change(workers.as_mut(), || worker_set(gate) != *seen).await;
                tokio::time::sleep_until(rest).await;
            };
            tokio::pin!(worker_event);
            let join = async {
                if has_running {
                    running.join_next_with_id().await.map(|res| res.map(|(id, done)| (id, Box::new(done))))
                } else {
                    std::future::pending::<Option<Result<(TaskId, Box<AttemptDone>), JoinError>>>().await
                }
            };
            tokio::pin!(join);
            let batch_join = async {
                if has_batch {
                    batch_running.join_next_with_id().await.map(|res| res.map(|(id, done)| (id, Box::new(done))))
                } else {
                    std::future::pending::<Option<Result<(TaskId, Box<BatchDone>), JoinError>>>().await
                }
            };
            tokio::pin!(batch_join);
            tokio::select! {
                biased;
                () = shutdown.cancelled() => Wake::Shutdown,
                () = &mut run_event => Wake::Event,
                () = &mut worker_event => Wake::Event,
                res = &mut join => Wake::Join(res),
                res = &mut batch_join => Wake::BatchJoin(res),
                () = &mut sleep => Wake::Timeout,
            }
        };
        // Heard, but overtaken by an attempt that ended: the next pass answers both.
        self.settle_due |= heard;
        match wake {
            Wake::Shutdown => false,
            Wake::Join(res) => {
                if let Some(res) = res {
                    self.on_join(res.map(|(id, done)| (id, *done))).await;
                }
                true
            }
            Wake::BatchJoin(res) => {
                if let Some(res) = res {
                    self.on_batch_join(res.map(|(id, done)| (id, *done))).await;
                }
                true
            }
            Wake::Event | Wake::Timeout => true,
        }
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut consider = |at: Instant| {
            next = Some(next.map_or(at, |current| current.min(at)));
        };
        for at in self.retry_after.values().copied() {
            consider(at);
        }
        for at in self.batch_cleanup_retry_after.values().copied() {
            consider(at);
        }
        for at in self.resting.deadlines() {
            consider(at);
        }
        let red = self.red_batch.as_ref().and_then(|red| red.until);
        for at in [self.batch_retry_after, red, self.settle_wait, self.room_retry].into_iter().flatten() {
            consider(at);
        }
        consider(self.last_cleanup + self.cleanup_every);
        consider(self.last_gc + self.gc_every);
        consider(self.last_metrics_log + self.metrics_every);
        next
    }
}

/// The ids of the agents that are paused or stopped.
pub(super) fn paused_ids(agents: &[AgentRow]) -> HashSet<String> {
    let away = |a: &&AgentRow| matches!(a.state, AgentState::Paused | AgentState::Stopped);
    agents.iter().filter(away).map(|a| a.id.clone()).collect()
}

/// Whether an event can change what the gate does next: the queue, a task, the plan or the run.
/// Agents say something every few seconds, and none of it moves the gate.
fn concerns_gate(event: &RunEvent) -> bool {
    matches!(event, RunEvent::Gate | RunEvent::Run | RunEvent::Task { .. } | RunEvent::Plan)
}

/// Waits for an event that [`concerns_gate`], or for ever once no more can come.
pub(super) async fn gate_event(events: &mut broadcast::Receiver<RunEvent>) {
    loop {
        match events.recv().await {
            Ok(event) if !concerns_gate(&event) => {}
            Ok(_) | Err(RecvError::Lagged(_)) => return,
            Err(RecvError::Closed) => std::future::pending().await,
        }
    }
}

/// Waits until `changed` says so after an event about the workers, or for ever once none can come.
pub(super) async fn worker_change(workers: Option<&mut broadcast::Receiver<HubEvent>>, changed: impl Fn() -> bool) {
    let Some(workers) = workers else { return std::future::pending().await };
    loop {
        match workers.recv().await {
            Ok(HubEvent::Workers) | Err(RecvError::Lagged(_)) => {
                if changed() {
                    return;
                }
            }
            Ok(_) => {}
            Err(RecvError::Closed) => std::future::pending().await,
        }
    }
}

/// Takes the next message that is already there: `None` when there is none, `Some(None)` when the
/// receiver fell behind and some were lost.
pub(super) fn drain<T: Clone>(rx: &mut broadcast::Receiver<T>) -> Option<Option<T>> {
    match rx.try_recv() {
        Ok(event) => Some(Some(event)),
        Err(TryRecvError::Lagged(_)) => Some(None),
        Err(TryRecvError::Empty | TryRecvError::Closed) => None,
    }
}

/// The workers that can host the gate now and what they can do. Their load is left out, but for
/// whether it is too much: every heartbeat changes it, and the gate looks for room by itself (see
/// [`ROOM_RETRY`]).
fn worker_set(gate: &Gate) -> Vec<(String, Option<GateWorker>)> {
    let mut set: Vec<_> = gate
        .eligible()
        .into_iter()
        .map(|id| {
            let info = gate.exec.worker_info(&id).map(|w| GateWorker { running: 0, ..w });
            (id, info)
        })
        .collect();
    set.sort_by(|a, b| a.0.cmp(&b.0));
    set
}
