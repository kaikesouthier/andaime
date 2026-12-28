//! Which of its routes a session's next request goes to: the preferred one whose answer is
//! expected first.
//!
//! Routes that must not be used now (an open breaker, a cooldown, a long pause) come last, then
//! routes that failed this turn, then routes without a free stream. Among the others the owner's
//! order decides ([`Outlook::rank`]): a quick small model is no reason to leave the role's own. Where
//! all of them are full, a long line is ([`LONG_LINE`]).
//! Within one rank the expected finish decides: the wait for a start, and for a stream, plus the
//! time the route lately took for an answer. Routes about as fast as the best one count as equal
//! and share the load.

use std::time::Duration;

/// A rate pause up to this long only delays a route's next start. A longer one is a hard block,
/// like an open breaker's.
const LONG_PAUSE: Duration = Duration::from_secs(10);
/// Of routes that are all full, one whose answer is expected this much later than another's comes after it,
/// whatever the owner's order: a hundred turns may wait there for work that is tied to it, and a stream of the
/// other is free in a moment.
const LONG_LINE: Duration = Duration::from_secs(15);
/// The pace assumed while no candidate has a measured one: it only sets how much a wait weighs.
const USUAL_PACE: Duration = Duration::from_secs(10);
/// A session stays on the route it used last, whose prompt cache holds its conversation, unless
/// that route is expected to finish this much later than the routes that count as equal.
const STICKY_FINISH_MARGIN: Duration = Duration::from_secs(2);
/// ... or its load is this much above the least loaded of them, in permille of its capacity.
const STICKY_LOAD_MARGIN_PERMILLE: u64 = 100;

/// What is known of one route when a request is about to go out.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Outlook {
    /// The owner's preference, 0 first: routes with the role's main model share rank 0, the
    /// others are overflow in the order they are listed.
    pub rank: usize,
    /// The longer of the breaker's wait until its next probe and the route's cooldown.
    pub blocked: Duration,
    /// What is left of the limiter's pause after a rate limit; `start_wait` includes it.
    pub paused: Duration,
    /// Failed attempts on the route this turn, and its penalty for bad answers.
    pub failures: u32,
    /// The wait for a start token, everyone queued ahead included.
    pub start_wait: Duration,
    /// The answers that must end before a stream is free for this turn, per stream of the route:
    /// zero when one is free now.
    pub rounds: f64,
    /// How long the route lately took for a 1,000-token answer; `None` when nobody measured it.
    pub pace: Option<Duration>,
    /// Requests at the provider or waiting for it, in permille of its capacity, and their number.
    pub load_permille: u64,
    pub active: u64,
    /// The share of bad turns in the breaker's window, in permille.
    pub health_permille: u64,
    /// Requests started so far, and the round-robin distance: the last tie-breaks.
    pub requests: u64,
    pub rr: usize,
    /// Whether the session's last answer came from this route.
    pub sticky: bool,
}

impl Outlook {
    fn blocked(&self) -> Duration {
        if self.paused > LONG_PAUSE { self.blocked.max(self.paused) } else { self.blocked }
    }

    fn full(&self) -> bool {
        self.rounds > 0.0
    }

    /// When an answer asked for now is expected to be complete.
    fn finish(&self, best_pace: Duration) -> Duration {
        // Nobody measured it lately: as good as the best, so it gets tried.
        let pace = self.pace.unwrap_or(best_pace);
        let stream_wait = Duration::try_from_secs_f64(pace.as_secs_f64() * self.rounds).unwrap_or(Duration::MAX);
        self.start_wait.max(stream_wait).saturating_add(pace)
    }
}

/// The order of preference, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Score {
    blocked: Duration,
    failures: u32,
    /// A free stream goes before a queue, so a slow route still takes what the fast ones cannot.
    full: bool,
    /// Its line is much longer than another's.
    behind: bool,
    rank: usize,
    /// The expected finish, or zero for a route about as fast as the best.
    late: Duration,
    load_permille: u64,
    active: u64,
    health_permille: u64,
    requests: u64,
    rr: usize,
}

/// The order to try `routes` in, best first, as positions in `routes`.
pub(crate) fn order(routes: &[Outlook]) -> Vec<usize> {
    let best_pace = routes.iter().filter_map(|r| r.pace).min().unwrap_or(USUAL_PACE);
    // Of those that can be used at all.
    let usable = routes.iter().filter(|r| r.blocked().is_zero() && r.failures == 0);
    let soonest = usable.map(|r| r.finish(best_pace)).min();
    let behind = |r: &Outlook| {
        r.full() && soonest.is_some_and(|soonest| r.finish(best_pace) > soonest.saturating_add(LONG_LINE))
    };
    let Some(best) = routes
        .iter()
        .map(|r| (r.blocked(), r.failures, r.full(), behind(r), r.rank, r.finish(best_pace)))
        .min()
        .map(|(.., finish)| finish)
    else {
        return Vec::new();
    };
    // Within a quarter of the best: about as fast.
    let equal = best.saturating_add(best / 4);
    let mut scored: Vec<(Score, usize, &Outlook)> = routes
        .iter()
        .enumerate()
        .map(|(at, r)| {
            let finish = r.finish(best_pace);
            let score = Score {
                blocked: r.blocked(),
                failures: r.failures,
                full: r.full(),
                behind: behind(r),
                rank: r.rank,
                late: if finish <= equal { Duration::ZERO } else { finish },
                load_permille: r.load_permille,
                active: r.active,
                health_permille: r.health_permille,
                requests: r.requests,
                rr: r.rr,
            };
            (score, at, r)
        })
        .collect();
    scored.sort_by_key(|(score, ..)| *score);
    // The first route is the least loaded of those that count as equal to the best.
    if let Some((first, ..)) = scored.first().copied()
        && let Some(pos) = scored.iter().position(|(score, _, r)| {
            r.sticky
                && score.blocked.is_zero()
                && score.failures == 0
                && score.full == first.full
                && score.behind == first.behind
                && score.rank == first.rank
                && r.finish(best_pace) <= equal.saturating_add(STICKY_FINISH_MARGIN)
                && score.load_permille <= first.load_permille.saturating_add(STICKY_LOAD_MARGIN_PERMILLE)
        })
    {
        let kept = scored.remove(pos);
        scored.insert(0, kept);
    }
    scored.into_iter().map(|(_, at, _)| at).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paced(secs: f64) -> Outlook {
        Outlook { pace: Some(Duration::from_secs_f64(secs)), ..Outlook::default() }
    }

    #[test]
    fn a_slow_route_gets_work_only_when_the_fast_ones_are_behind_or_full() {
        // Idle, but three times slower: the busier fast route answers first.
        let slow = paced(17.9);
        let fast = Outlook { load_permille: 600, active: 38, requests: 900, ..paced(5.9) };
        assert_eq!(order(&[slow, fast]), [1, 0]);
        // Its starts are queued for longer than the difference: the slow one finishes first.
        let queued = Outlook { start_wait: Duration::from_secs(20), ..fast };
        assert_eq!(order(&[slow, queued]), [0, 1]);
        // No stream left on the fast one: a free stream is used before a queue is joined.
        let full = Outlook { rounds: 1.0 / 64.0, load_permille: 1000, ..fast };
        assert_eq!(order(&[slow, full]), [0, 1]);
        // Both full: the shorter queue in time, not in turns.
        let slow_full = Outlook { rounds: 0.5, ..slow };
        assert_eq!(order(&[slow_full, full]), [1, 0]);
        // Failures and hard blocks still come first.
        assert_eq!(order(&[slow, Outlook { failures: 1, ..fast }]), [0, 1]);
        assert_eq!(order(&[slow, Outlook { blocked: Duration::from_secs(1), ..fast }]), [0, 1]);
    }

    #[test]
    fn an_overflow_route_waits_until_the_ones_before_it_are_full_or_blocked() {
        // Two keys of the main model, then two overflow routes, the last one much the fastest.
        let (a, b) = (paced(12.0), paced(12.5));
        let second = Outlook { rank: 2, ..paced(9.0) };
        let last = Outlook { rank: 3, ..paced(2.0) };
        assert_eq!(order(&[last, second, a, b]), [2, 3, 1, 0], "its speed does not matter");
        let queued = Duration::from_secs(4);
        let (slow_a, slow_b) = (Outlook { start_wait: queued, ..a }, Outlook { start_wait: queued, ..b });
        assert_eq!(order(&[last, second, slow_a, slow_b])[0], 2, "nor does a short wait for a start");
        let full = Outlook { rounds: 0.5, ..a };
        assert_eq!(order(&[last, second, full, b])[..2], [3, 1], "one key has a stream");
        assert_eq!(order(&[last, second, full, full])[..2], [1, 0], "none has: overflow, in order");
        let limited = Outlook { blocked: Duration::from_secs(60), ..a };
        assert_eq!(order(&[last, second, limited, limited])[..2], [1, 0], "both are over their limit");
        // A session that overflowed comes back as soon as it can.
        assert_eq!(order(&[Outlook { sticky: true, ..last }, second, a, b])[0], 2);
    }

    #[test]
    fn of_two_full_routes_the_preferred_one_does_not_keep_a_turn_in_a_long_line() {
        // Sixteen streams and ninety turns of projects that may use no other, beside one that is just full.
        let crowded = Outlook { rounds: 90.0 / 16.0, ..paced(13.0) };
        let other = Outlook { rank: 2, rounds: 1.0 / 30.0, ..paced(20.0) };
        assert_eq!(order(&[crowded, other]), [1, 0]);
        assert_eq!(order(&[Outlook { sticky: true, ..crowded }, other]), [1, 0], "nor for its prompt cache");
        // A short line is no reason to leave it, and neither is one that is as long elsewhere.
        assert_eq!(order(&[Outlook { rounds: 1.0, ..crowded }, other]), [0, 1]);
        assert_eq!(order(&[crowded, Outlook { rounds: 3.5, ..other }]), [0, 1]);
        // One that cannot be used is no measure for the others.
        let resting = Outlook { blocked: Duration::from_secs(60), ..other };
        assert_eq!(order(&[crowded, resting, Outlook { rank: 3, rounds: 5.0, ..paced(13.0) }]), [0, 2, 1]);
    }

    #[test]
    fn routes_about_as_fast_share_the_load() {
        let a = Outlook { load_permille: 300, ..paced(10.0) };
        let b = Outlook { load_permille: 100, ..paced(12.0) };
        assert_eq!(order(&[a, b]), [1, 0], "20 % slower counts as equal: the load decides");
        let b = Outlook { load_permille: 100, ..paced(13.0) };
        assert_eq!(order(&[a, b]), [0, 1], "30 % slower does not");
        let b = Outlook { load_permille: 300, requests: 5, ..paced(10.0) };
        let a = Outlook { requests: 9, ..a };
        assert_eq!(order(&[a, b]), [1, 0], "then the number of requests");
    }

    #[test]
    fn a_route_nobody_measured_counts_as_good_as_the_best() {
        let measured = Outlook { load_permille: 100, ..paced(5.0) };
        let unknown = Outlook::default();
        assert_eq!(order(&[measured, unknown]), [1, 0], "less loaded, so it is tried");
        let unknown = Outlook { load_permille: 200, ..unknown };
        assert_eq!(order(&[measured, unknown]), [0, 1], "but it is not better than the best");
        assert_eq!(order(&[]), Vec::<usize>::new());
    }

    #[test]
    fn a_short_pause_beats_a_queue_and_a_long_one_blocks() {
        let settle = Duration::from_millis(100);
        let settling = Outlook { paused: settle, start_wait: settle, ..Outlook::default() };
        let queue = Outlook { start_wait: Duration::from_secs(12), ..Outlook::default() };
        assert_eq!(order(&[queue, settling]), [1, 0]);
        let long = Duration::from_secs(11);
        let paused = Outlook { paused: long, start_wait: long, ..Outlook::default() };
        assert_eq!(order(&[paused, queue]), [1, 0], "a long pause is a hard block");
        let probing = Outlook { blocked: Duration::from_secs(5), ..Outlook::default() };
        assert_eq!(order(&[paused, probing]), [1, 0], "the shorter of two blocks goes first");
    }

    #[test]
    fn a_session_stays_on_its_route_while_that_is_nearly_as_good() {
        let other = paced(6.0);
        let last = Outlook { sticky: true, load_permille: 90, requests: 50, ..paced(9.0) };
        assert_eq!(order(&[other, last]), [1, 0], "a little later is worth the prompt cache");
        assert_eq!(order(&[other, Outlook { sticky: true, ..paced(18.0) }]), [0, 1], "much later is not");
        assert_eq!(order(&[other, Outlook { load_permille: 150, ..last }]), [0, 1]);
        assert_eq!(order(&[other, Outlook { rounds: 0.1, ..last }]), [0, 1], "nor is a queue for a stream");
        assert_eq!(order(&[other, Outlook { failures: 1, ..last }]), [0, 1]);
        // An idle slow route does not count as the least loaded one to compare with.
        let (idle_slow, busy_last) = (paced(40.0), Outlook { load_permille: 500, ..last });
        let busy = Outlook { load_permille: 450, ..other };
        assert_eq!(order(&[idle_slow, busy, busy_last]), [2, 1, 0]);
    }
}
