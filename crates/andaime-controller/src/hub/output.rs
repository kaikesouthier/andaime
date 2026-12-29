//! What the calls on their way print, as far as the panel shows it, and who waits for them.

use super::Flight;
use andaime_store::ExecRow;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// Live output kept for the panel: the tail of each exec, for this many execs.
pub(super) const LIVE_OUTPUT_BYTES: usize = 64 * 1024;
pub(super) const LIVE_OUTPUT_EXECS: usize = 64;

/// What is known of the execs on their way, and the tails of their output, for the panel. Bounded
/// in both directions.
#[derive(Default)]
pub(super) struct LiveOutput {
    pub(super) tails: HashMap<String, String>,
    pub(super) order: VecDeque<String>,
    /// The sent execs. Only the worker one went to may stream its output or answer it.
    pub(super) flights: HashMap<String, Flight>,
    /// Who waits for each exec to end. They get the row it ended with, or are told to look.
    pub(super) waiting: HashMap<String, Vec<oneshot::Sender<Option<ExecRow>>>>,
    /// By when the worker said it ends a call that first waits for its tools.
    pub(super) ends_by: HashMap<String, Instant>,
}

/// Sent execs that are remembered, at most.
const MAX_FLIGHTS: usize = 65_536;

impl LiveOutput {
    pub(super) fn sent(&mut self, row: Arc<ExecRow>, run: Option<i64>) {
        if self.flights.len() >= MAX_FLIGHTS && !self.flights.contains_key(&row.id) {
            // Rare: forget everything; output of older execs is then dropped, never misfiled, and
            // what else is asked about them is read from the store.
            self.flights.clear();
            self.ends_by.clear();
        }
        let known = self.flights.get(&row.id).and_then(|f| f.run);
        self.flights.insert(row.id.clone(), Flight { row, run: run.or(known) });
    }

    pub(super) fn owned_by(&self, exec_id: &str, worker_id: &str) -> bool {
        self.flights.get(exec_id).is_some_and(|f| f.row.worker_id == worker_id)
    }

    /// Hears when `exec_id` ends. Also whether it is on its way: if so its end is still to come, and
    /// otherwise it may have been before.
    pub(super) fn wait_for(&mut self, exec_id: &str) -> (oneshot::Receiver<Option<ExecRow>>, bool) {
        let (tell, told) = oneshot::channel();
        let waiting = self.waiting.entry(exec_id.to_owned()).or_default();
        waiting.retain(|w| !w.is_closed());
        waiting.push(tell);
        (told, self.flights.contains_key(exec_id))
    }

    /// Drops what nobody listens to any more of those who waited for `exec_id`.
    pub(super) fn gave_up(&mut self, exec_id: &str) {
        if let Some(waiting) = self.waiting.get_mut(exec_id) {
            waiting.retain(|w| !w.is_closed());
            if waiting.is_empty() {
                self.waiting.remove(exec_id);
            }
        }
    }

    pub(super) fn push(&mut self, exec_id: &str, chunk: &str) {
        if !self.tails.contains_key(exec_id) {
            if self.order.len() >= LIVE_OUTPUT_EXECS
                && let Some(oldest) = self.order.pop_front()
            {
                self.tails.remove(&oldest);
            }
            self.order.push_back(exec_id.to_owned());
        }
        let tail = self.tails.entry(exec_id.to_owned()).or_default();
        tail.push_str(chunk);
        if tail.len() > LIVE_OUTPUT_BYTES {
            let mut cut = tail.len() - LIVE_OUTPUT_BYTES;
            while !tail.is_char_boundary(cut) {
                cut += 1;
            }
            tail.drain(..cut);
        }
    }

    /// `exec_id` ended: forgets it. Returns what was known of it and who waits for it.
    pub(super) fn remove(&mut self, exec_id: &str) -> (Option<Flight>, Vec<oneshot::Sender<Option<ExecRow>>>) {
        self.ends_by.remove(exec_id);
        if self.tails.remove(exec_id).is_some() {
            self.order.retain(|id| id != exec_id);
        }
        (self.flights.remove(exec_id), self.waiting.remove(exec_id).unwrap_or_default())
    }
}
