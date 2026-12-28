//! Politeness: at most one request a second to each host and
//! a small number of requests in flight at once.
//!
//! A caller takes the host's turn ([`Pacer::turn`]) and holds it while its request runs: callers
//! of one host go one at a time, in the order they asked, and each starts at least the gap after
//! the one before it *ended*. So however late a program starts or a request leaves, two requests
//! never reach a host less than the gap apart. A caller whose turn is further away than it may
//! wait gets an error instead.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// The least time between two requests to one host.
pub const PER_HOST: Duration = Duration::from_secs(1);
/// Hosts remembered; past it, those no one waits for and asked long ago are forgotten.
const MAX_HOSTS: usize = 4096;
/// How long a host's last request is remembered once the map is full: past any gap a host asks.
const FORGET_AFTER: Duration = Duration::from_secs(120);

/// A host's turn is further away than the caller may wait.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("{host} was asked too often lately; its next free moment is {} s away or more", .wait.as_secs())]
pub struct Busy {
    pub host: String,
    pub wait: Duration,
}

/// When a host's last request ended (`None`: never asked, or forgotten).
type Last = Arc<tokio::sync::Mutex<Option<(Instant, Duration)>>>;

/// The pacing of one process (a worker, or the controller's search).
#[derive(Debug)]
pub struct Pacer {
    interval: Duration,
    hosts: Mutex<HashMap<String, Last>>,
    flight: Arc<Semaphore>,
}

/// A host's turn: its next request may start only once this is dropped and the gap has passed.
#[derive(Debug)]
#[must_use = "the turn ends when it is dropped: hold it while the request runs"]
pub struct Turn {
    last: OwnedMutexGuard<Option<(Instant, Duration)>>,
    gap: Duration,
}

impl Drop for Turn {
    fn drop(&mut self) {
        *self.last = Some((Instant::now(), self.gap));
    }
}

impl Pacer {
    /// At least `interval` between two requests to a host, at most `in_flight` at once.
    #[must_use]
    pub fn new(interval: Duration, in_flight: usize) -> Self {
        Self { interval, hosts: Mutex::new(HashMap::new()), flight: Arc::new(Semaphore::new(in_flight.max(1))) }
    }

    /// Waits for `host`'s turn: until the callers before it are done, then `gap` (or the
    /// pacer's interval, if longer) after the last of them ended. Gives up after `max_wait`, or
    /// at once when the gap alone is longer than what is left of it.
    ///
    /// # Errors
    /// The turn is too far away.
    pub async fn turn(&self, host: &str, gap: Duration, max_wait: Duration) -> Result<Turn, Busy> {
        let gap = gap.max(self.interval);
        let last = self.last(host);
        let deadline = Instant::now() + max_wait;
        let busy = |wait| Busy { host: host.to_owned(), wait };
        let guard = tokio::time::timeout_at(deadline, last.lock_owned()).await.map_err(|_| busy(max_wait))?;
        // The gap the last request asked for counts too: a crawl delay holds for every caller.
        let ready = guard.map_or_else(Instant::now, |(ended, then)| ended + gap.max(then));
        if ready > deadline {
            return Err(busy(ready.saturating_duration_since(Instant::now())));
        }
        tokio::time::sleep_until(ready).await;
        Ok(Turn { last: guard, gap })
    }

    /// The lock of `host`'s turn.
    fn last(&self, host: &str) -> Last {
        let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(last) = hosts.get(host) {
            return Arc::clone(last);
        }
        if hosts.len() >= MAX_HOSTS {
            let now = Instant::now();
            hosts.retain(|_, last| {
                Arc::strong_count(last) > 1
                    || last
                        .try_lock()
                        .map_or(true, |l| l.is_some_and(|(ended, _)| now.duration_since(ended) < FORGET_AFTER))
            });
        }
        let last = Last::default();
        hosts.insert(host.to_owned(), Arc::clone(&last));
        last
    }

    /// One of the requests allowed in flight at once, held until dropped. `None` only if the
    /// pacer's semaphore were closed, which it never is: the caller then goes ahead.
    pub async fn in_flight(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.flight).acquire_owned().await.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: Duration = Duration::from_secs(60);

    #[tokio::test(start_paused = true)]
    async fn one_host_is_asked_once_a_second_others_at_once() {
        let pacer = Pacer::new(PER_HOST, 4);
        let start = Instant::now();
        drop(pacer.turn("a.org", Duration::ZERO, MAX).await.unwrap());
        assert_eq!(start.elapsed(), Duration::ZERO);
        drop(pacer.turn("b.org", Duration::ZERO, MAX).await.unwrap());
        assert_eq!(start.elapsed(), Duration::ZERO, "another host does not wait");
        drop(pacer.turn("a.org", Duration::ZERO, MAX).await.unwrap());
        assert_eq!(start.elapsed(), Duration::from_secs(1));
        drop(pacer.turn("a.org", Duration::from_secs(3), MAX).await.unwrap());
        assert_eq!(start.elapsed(), Duration::from_secs(4), "the crawl delay asked counts from the last request");
        drop(pacer.turn("a.org", Duration::ZERO, MAX).await.unwrap());
        assert_eq!(start.elapsed(), Duration::from_secs(7), "and holds for the caller after it");
    }

    #[tokio::test(start_paused = true)]
    async fn the_gap_counts_from_the_end_of_the_last_request() {
        let pacer = Pacer::new(PER_HOST, 4);
        let start = Instant::now();
        let turn = pacer.turn("a.org", Duration::ZERO, MAX).await.unwrap();
        // A request that started late or took long: 2.5 s.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        drop(turn);
        drop(pacer.turn("a.org", Duration::ZERO, MAX).await.unwrap());
        assert_eq!(start.elapsed(), Duration::from_millis(3500));
    }

    #[tokio::test(start_paused = true)]
    async fn callers_of_one_host_go_one_at_a_time_in_order() {
        let pacer = Arc::new(Pacer::new(PER_HOST, 4));
        let start = Instant::now();
        let mut tasks = Vec::new();
        for i in 0..3u64 {
            let p = Arc::clone(&pacer);
            tasks.push(tokio::spawn(async move {
                let turn = p.turn("a.org", Duration::ZERO, MAX).await.unwrap();
                let began = start.elapsed();
                tokio::time::sleep(Duration::from_millis(100 * (i + 1))).await;
                drop(turn);
                (began, start.elapsed())
            }));
            tokio::task::yield_now().await;
        }
        let mut runs = Vec::new();
        for t in tasks {
            runs.push(t.await.unwrap());
        }
        runs.sort();
        for pair in runs.windows(2) {
            assert!(pair[1].0 >= pair[0].1 + PER_HOST, "one at a time, a second apart: {runs:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_too_far_away_is_refused() {
        let pacer = Pacer::new(Duration::from_secs(10), 4);
        drop(pacer.turn("a.org", Duration::ZERO, Duration::ZERO).await.unwrap());
        let start = Instant::now();
        let busy = pacer.turn("a.org", Duration::ZERO, Duration::from_secs(5)).await.unwrap_err();
        assert_eq!(busy.wait, Duration::from_secs(10));
        assert_eq!(start.elapsed(), Duration::ZERO, "refused at once");
        assert!(busy.to_string().contains("a.org"));
        // A caller held up behind a long request gives up after its wait.
        let held = pacer.turn("b.org", Duration::ZERO, MAX).await.unwrap();
        let busy = pacer.turn("b.org", Duration::ZERO, Duration::from_secs(5)).await.unwrap_err();
        assert_eq!((busy.wait, start.elapsed()), (Duration::from_secs(5), Duration::from_secs(5)));
        drop(held);
        // Nothing was taken: the next caller of a.org gets its turn when it comes.
        pacer.turn("a.org", Duration::ZERO, MAX).await.map(drop).unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn in_flight_requests_are_capped() {
        let pacer = Pacer::new(PER_HOST, 2);
        let a = pacer.in_flight().await;
        let _b = pacer.in_flight().await;
        assert!(tokio::time::timeout(Duration::from_millis(10), pacer.in_flight()).await.is_err());
        drop(a);
        assert!(tokio::time::timeout(Duration::from_millis(10), pacer.in_flight()).await.is_ok());
    }
}
