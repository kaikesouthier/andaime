//! Each provider account's limiter, a sample a minute for the last half hour: the Providers
//! page's rate chart. The limiter counts starts and 429s since the controller started; a sample
//! keeps the counters, and each point is the difference with the sample before it.

use super::Pages;
use andaime_provider::{Limiter, LimiterSnapshot};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Points kept per account: half an hour.
pub const KEEP: usize = 30;
/// How often the limiters are sampled.
pub const EVERY: Duration = Duration::from_secs(60);

/// One minute of an account's limiter.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct RatePoint {
    /// The end of the minute, in Unix milliseconds.
    pub at: i64,
    /// The start rate the limiter allowed at that moment.
    pub rps: f64,
    /// Starts in the minute, per second.
    pub used_rps: f64,
    /// 429s (and 529s) in the minute.
    pub rate_limited: u64,
}

/// The last sample of an account and the points so far.
#[derive(Debug)]
struct Ring {
    at: i64,
    requests: u64,
    rate_limited: u64,
    points: VecDeque<RatePoint>,
}

/// Every account's recent points, by account.
#[derive(Debug, Default)]
pub struct History {
    accounts: Mutex<HashMap<String, Ring>>,
}

impl History {
    fn accounts(&self) -> MutexGuard<'_, HashMap<String, Ring>> {
        self.accounts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a sample of each limiter at `now_ms`. An account's first sample only sets where its
    /// counters start; each later one adds a point, the oldest going past [`KEEP`].
    pub fn record(&self, now_ms: i64, snapshots: &[LimiterSnapshot]) {
        let mut accounts = self.accounts();
        for s in snapshots {
            let Some(ring) = accounts.get_mut(&s.provider) else {
                let ring =
                    Ring { at: now_ms, requests: s.requests, rate_limited: s.rate_limited, points: VecDeque::new() };
                accounts.insert(s.provider.clone(), ring);
                continue;
            };
            let elapsed_ms = now_ms - ring.at;
            if elapsed_ms <= 0 {
                continue;
            }
            #[allow(clippy::cast_precision_loss)] // counts and spans far below 2^52
            let used_rps = s.requests.saturating_sub(ring.requests) as f64 * 1000.0 / elapsed_ms as f64;
            ring.points.push_back(RatePoint {
                at: now_ms,
                rps: s.rps,
                used_rps,
                rate_limited: s.rate_limited.saturating_sub(ring.rate_limited),
            });
            while ring.points.len() > KEEP {
                ring.points.pop_front();
            }
            (ring.at, ring.requests, ring.rate_limited) = (now_ms, s.requests, s.rate_limited);
        }
    }

    /// `account`'s points, oldest first.
    #[must_use]
    pub fn points(&self, account: &str) -> Vec<RatePoint> {
        self.accounts().get(account).map(|r| r.points.iter().copied().collect()).unwrap_or_default()
    }

    /// The points of the limiters named `names` added into one series, oldest first: points of the
    /// same minute have their `rps`, `used_rps` and `rate_limited` summed. A single name is the same
    /// as [`points`](Self::points), so legacy and account-scope names keep working. At most [`KEEP`]
    /// points are returned.
    #[must_use]
    pub fn points_of(&self, names: &[&str]) -> Vec<RatePoint> {
        let accounts = self.accounts();
        let mut names: Vec<&str> = names.to_vec();
        names.sort_unstable();
        names.dedup();
        let rings: Vec<&Ring> = names.iter().filter_map(|name| accounts.get(*name)).collect();
        match rings.as_slice() {
            [] => Vec::new(),
            [one] => one.points.iter().copied().collect(),
            many => {
                let mut by_at: BTreeMap<i64, RatePoint> = BTreeMap::new();
                for ring in many {
                    for point in &ring.points {
                        by_at
                            .entry(point.at)
                            .and_modify(|sum| {
                                sum.rps += point.rps;
                                sum.used_rps += point.used_rps;
                                sum.rate_limited = sum.rate_limited.saturating_add(point.rate_limited);
                            })
                            .or_insert(*point);
                    }
                }
                let mut points: Vec<RatePoint> = by_at.into_values().collect();
                if points.len() > KEEP {
                    let skip = points.len() - KEEP;
                    points.drain(..skip);
                }
                points
            }
        }
    }
}

/// Samples `limiters` into the pages' history every [`EVERY`], until `shutdown`.
pub async fn sample_loop(pages: Pages, limiters: Vec<Arc<Limiter>>, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let snapshots: Vec<LimiterSnapshot> = limiters.iter().map(|l| l.snapshot()).collect();
                pages.history().record(andaime_store::now_ms(), &snapshots);
            }
            () = shutdown.cancelled() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_provider::Limits;

    fn snapshot(account: &str, rps: f64, requests: u64, rate_limited: u64) -> LimiterSnapshot {
        let limiter = Limiter::new(account, Limits::default()).unwrap();
        LimiterSnapshot { rps, requests, rate_limited, ..limiter.snapshot() }
    }

    #[test]
    fn each_minute_adds_the_differences_of_the_counters() {
        let h = History::default();
        h.record(0, &[snapshot("a", 2.0, 100, 3)]);
        assert!(h.points("a").is_empty(), "the first sample only sets the start");
        h.record(60_000, &[snapshot("a", 1.6, 220, 5), snapshot("b", 1.0, 7, 0)]);
        assert_eq!(h.points("a"), [RatePoint { at: 60_000, rps: 1.6, used_rps: 2.0, rate_limited: 2 }]);
        assert!(h.points("b").is_empty());
        h.record(60_000, &[snapshot("a", 1.6, 300, 5)]);
        assert_eq!(h.points("a").len(), 1, "no time passed: no point");
        assert!(h.points("nobody").is_empty());
    }

    #[test]
    fn half_an_hour_is_kept() {
        let h = History::default();
        for minute in 0..=40 {
            h.record(minute * 60_000, &[snapshot("a", 2.0, u64::try_from(minute).unwrap() * 60, 0)]);
        }
        let points = h.points("a");
        assert_eq!(points.len(), KEEP);
        assert_eq!((points[0].at, points[KEEP - 1].at), (11 * 60_000, 40 * 60_000));
        assert!(points.iter().all(|p| (p.used_rps - 1.0).abs() < 1e-9));
    }

    #[test]
    fn points_of_adds_limiters_of_one_account_together() {
        let h = History::default();
        h.record(0, &[snapshot("p/k1", 2.0, 100, 3), snapshot("p/k2", 2.0, 50, 0)]);
        h.record(60_000, &[snapshot("p/k1", 1.6, 220, 5), snapshot("p/k2", 2.0, 110, 1), snapshot("other", 1.0, 0, 0)]);
        assert_eq!(
            h.points_of(&["p/k1", "p/k2"]),
            [RatePoint { at: 60_000, rps: 3.6, used_rps: 3.0, rate_limited: 3 }],
            "rates and 429s of both key limiters are added; no other limiter is"
        );
        assert_eq!(h.points_of(&["p/k1", "p/k1"]), h.points("p/k1"), "a name is counted once");
        assert_eq!(h.points_of(&["p/k2"]), h.points("p/k2"), "one name is its own points as before");
        assert_eq!(h.points_of(&["missing"]), []);
        assert_eq!(h.points_of(&[]), []);
    }

    #[tokio::test]
    async fn the_loop_stops_at_shutdown() {
        let limiter = Limiter::new("a", Limits::default()).unwrap();
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(30), sample_loop(Pages::default(), vec![limiter], shutdown))
            .await
            .unwrap();
    }
}
