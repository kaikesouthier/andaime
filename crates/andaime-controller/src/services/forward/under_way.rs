//! What is under way: the requests of each call, and the pieces of a request's body.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// The requests on their way to a service, by call. A place is tidied up only once those of its
/// call have been answered: one still on its way could make something in it afterwards.
#[derive(Default)]
pub(in crate::services) struct Flights {
    by_call: Arc<Mutex<HashMap<String, usize>>>,
    /// Told when the last one of a call ends, and when a call gives its place back: there may be
    /// a place to tidy up.
    pub(in crate::services) ended: Arc<Notify>,
}

pub(super) struct Flight {
    by_call: Arc<Mutex<HashMap<String, usize>>>,
    ended: Arc<Notify>,
    exec_id: String,
}

impl Flights {
    pub(super) fn begin(&self, exec_id: &str) -> Flight {
        *self.by_call.lock().unwrap_or_else(PoisonError::into_inner).entry(exec_id.to_owned()).or_default() += 1;
        Flight { by_call: Arc::clone(&self.by_call), ended: Arc::clone(&self.ended), exec_id: exec_id.to_owned() }
    }

    pub(in crate::services) fn any(&self, exec_id: &str) -> bool {
        self.by_call.lock().unwrap_or_else(PoisonError::into_inner).contains_key(exec_id)
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        let mut flights = self.by_call.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = flights.get_mut(&self.exec_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                flights.remove(&self.exec_id);
                self.ended.notify_one();
            }
        }
    }
}

/// When a piece of a request's body went by last. A long upload may take as long as it moves.
#[derive(Clone)]
pub(super) struct Moved(Arc<Mutex<Instant>>);

impl Moved {
    pub(super) fn now() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn last(&self) -> Instant {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn note(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    /// What `ask` ends with, or `None` once nothing has moved for `within`.
    pub(super) async fn wait<T>(&self, ask: impl Future<Output = T>, within: Duration) -> Option<T> {
        let mut ask = std::pin::pin!(ask);
        loop {
            let until = self.last() + within;
            if let Ok(done) = tokio::time::timeout_at(until, ask.as_mut()).await {
                return Some(done);
            }
            if self.last() + within <= Instant::now() {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[tokio::test]
    async fn a_flight_is_seen_until_it_ends() {
        let flights = Flights::default();
        let (one, two) = (flights.begin("a"), flights.begin("a"));
        drop(one);
        assert!(flights.any("a") && !flights.any("b"));
        drop(two);
        assert!(!flights.any("a"));
        flights.ended.notified().await;
    }
}
