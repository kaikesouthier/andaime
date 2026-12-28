//! How long a worker rests from the gate's work after a fault of its own.
//!
//! A worker that could not merge, or on which main fails what it passed elsewhere, takes nothing new for
//! some minutes, so that it cannot use up the tries of whatever is next. Where it is no passing trouble,
//! such as a line that stays slow, each fault soon after the last rest doubles the next one: every try
//! there costs a check its whole time, two or three times over.

use std::collections::HashMap;
use std::time::Duration;
use tokio::time::Instant;

/// The first rest, and the longest.
const FIRST: Duration = Duration::from_secs(300);
const LONGEST: Duration = Duration::from_secs(3600);
/// A worker that had no fault for this long after its rest is as good as any.
const WELL_AFTER: Duration = Duration::from_secs(7200);

#[derive(Clone, Copy, Debug)]
struct Rest {
    faults: u32,
    /// When the last fault was.
    last: Instant,
    until: Instant,
}

/// The workers with faults lately.
#[derive(Debug)]
pub(super) struct Resting {
    workers: HashMap<String, Rest>,
    /// Until when it was looked who is through: what ended before is no deadline any more.
    looked: Instant,
}

impl Resting {
    pub(super) fn new() -> Self {
        Self { workers: HashMap::new(), looked: Instant::now() }
    }

    /// `worker` had a fault at `now`: how long it rests.
    pub(super) fn fault(&mut self, worker: &str, now: Instant) -> Duration {
        let faults = self.workers.get(worker).map_or(0, |rest| rest.faults).saturating_add(1);
        let times = 2_u32.saturating_pow(faults.saturating_sub(1));
        let rest = FIRST.saturating_mul(times).min(LONGEST);
        self.workers.insert(worker.to_owned(), Rest { faults, last: now, until: now + rest });
        rest
    }

    /// Forgets who has been well for long.
    pub(super) fn look(&mut self, now: Instant) {
        self.workers.retain(|_, rest| rest.until + WELL_AFTER > now);
        self.looked = now;
    }

    /// Those of `workers` that take new work. Where all rest, those whose fault is some minutes old do:
    /// a slow worker is better than none.
    pub(super) fn awake(&self, workers: Vec<String>, now: Instant) -> Vec<String> {
        let past = |worker: &String, end: fn(&Rest) -> Instant| self.workers.get(worker).is_none_or(|r| end(r) <= now);
        if workers.iter().any(|w| past(w, |rest| rest.until)) {
            return workers.into_iter().filter(|w| past(w, |rest| rest.until)).collect();
        }
        workers.into_iter().filter(|w| past(w, |rest| rest.last + FIRST)).collect()
    }

    /// When a worker may take work again.
    pub(super) fn deadlines(&self) -> impl Iterator<Item = Instant> {
        let ends = self.workers.values().flat_map(|rest| [rest.last + FIRST, rest.until]);
        ends.filter(|at| *at > self.looked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_worker_rests_longer_each_time_until_it_has_been_well() {
        let (mut resting, begun) = (Resting::new(), Instant::now());
        let two = || vec!["w-01".to_owned(), "w-02".to_owned()];
        let mut now = begun;
        for minutes in [5, 10, 20, 40, 60, 60] {
            let rest = Duration::from_secs(minutes * 60);
            assert_eq!(resting.fault("w-01", now), rest);
            assert_eq!(resting.awake(two(), now), ["w-02"]);
            assert_eq!(resting.deadlines().max(), Some(now + rest));
            now += rest;
            assert_eq!(resting.awake(two(), now), two(), "its rest is over");
            resting.look(now);
            assert_eq!(resting.deadlines().count(), 0);
        }
        resting.look(now + WELL_AFTER);
        assert_eq!(resting.fault("w-01", now + WELL_AFTER), FIRST, "it was well for long");
    }

    #[tokio::test(start_paused = true)]
    async fn where_all_rest_the_first_minutes_are_enough() {
        let (mut resting, now) = (Resting::new(), Instant::now());
        for _ in 0..3 {
            resting.fault("w-01", now);
        }
        let one = || vec!["w-01".to_owned()];
        assert!(resting.awake(one(), now).is_empty());
        assert!(resting.deadlines().any(|at| at == now + FIRST), "the gate looks again then");
        assert_eq!(resting.awake(one(), now + FIRST), one());
        assert_eq!(resting.awake(vec!["w-01".into(), "w-02".into()], now + FIRST), ["w-02"]);
    }
}
