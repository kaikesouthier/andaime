//! Property tests of the limiter's rules on a paused clock: arbitrary limits and arrivals are
//! simulated, then every recorded grant is checked against each rule.

use super::refusals::CUT_SPACING;
use super::seen::secs_since;
use super::state::{CAREFUL_WAIT, NEAR_PACE};
use super::*;
use crate::share::Share;
use proptest::prelude::*;
use std::collections::BTreeSet;

/// One simulated request.
#[derive(Clone, Debug)]
struct Req {
    /// Time after the previous request's arrival (at least 1 ms, so arrivals are ordered).
    gap_ms: u64,
    lane: Lane,
    est: u64,
    /// Time from the start until the server accepts or refuses it.
    latency_ms: u64,
    /// How long an accepted stream holds its permit.
    hold_ms: u64,
    /// The server refused the start with a 429, with this `Retry-After` in milliseconds.
    rate_limited: Option<Option<u64>>,
}

/// What the simulation saw, in the order it happened.
#[derive(Clone, Copy, Debug)]
enum Ev {
    /// Logged right before `acquire` is first polled, which is when the request joins the queue.
    Enqueue(usize),
    /// Logged right after `acquire` returned, with the time since the start.
    Grant(usize, Duration),
    /// Logged right after a 429 was reported, with the time and the `Retry-After`.
    Refused(Duration, Option<Duration>),
    /// Logged right before the permit is dropped.
    Release(usize),
}

fn paused_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap()
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap()
}

fn limits_strategy() -> impl Strategy<Value = Limits> {
    (
        1u32..=6,
        0u32..=5,
        prop::sample::select(vec![0.5, 1.0, 2.0, 3.0, 7.5, 20.0]),
        0u32..=4,
        prop::option::of(100u64..=5_000),
        0.05f64..=1.0,
        0.05f64..=0.95,
    )
        .prop_map(|(max_concurrency, reserve, max_rps, burst, max_tpm, min_fraction, decrease_factor)| Limits {
            max_concurrency,
            reserve_for_control: reserve.min(max_concurrency - 1),
            max_rps,
            burst,
            max_tpm: max_tpm.unwrap_or(0),
            min_rps: max_rps * min_fraction,
            decrease_factor,
            ..Limits::default()
        })
}

fn req_strategy(max_est: u64) -> impl Strategy<Value = Req> {
    (
        1u64..=400,
        prop::bool::weighted(0.3),
        0..=max_est,
        0u64..=300,
        0u64..=2_000,
        prop::option::weighted(0.1, prop::option::of(0u64..=3_000)),
    )
        .prop_map(|(gap_ms, control, est, latency_ms, hold_ms, rate_limited)| Req {
            gap_ms,
            lane: if control { Lane::Control } else { Lane::Bulk },
            est,
            latency_ms,
            hold_ms,
            rate_limited,
        })
}

fn scenario() -> impl Strategy<Value = (Limits, Vec<Req>)> {
    limits_strategy().prop_flat_map(|limits| {
        // Estimates never exceed the budget, so "within the budget" is well defined.
        let max_est = if limits.max_tpm > 0 { limits.max_tpm } else { 1_000 };
        (Just(limits), prop::collection::vec(req_strategy(max_est), 1..40))
    })
}

fn simulate(limits: &Limits, reqs: &[Req]) -> Vec<Ev> {
    paused_runtime().block_on(async {
        let limiter = Limiter::new("p", limits.clone()).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let start = Instant::now();
        let mut arrival = Duration::ZERO;
        let mut tasks = Vec::new();
        for (i, req) in reqs.iter().cloned().enumerate() {
            arrival += Duration::from_millis(req.gap_ms);
            let (limiter, log) = (Arc::clone(&limiter), Arc::clone(&log));
            tasks.push(tokio::spawn(async move {
                tokio::time::sleep_until(start + arrival).await;
                log.lock().unwrap().push(Ev::Enqueue(i));
                let mut permit = limiter.acquire(req.lane, req.est).await;
                log.lock().unwrap().push(Ev::Grant(i, start.elapsed()));
                tokio::time::sleep(Duration::from_millis(req.latency_ms)).await;
                if let Some(retry_after) = req.rate_limited {
                    let retry_after = retry_after.map(Duration::from_millis);
                    limiter.on_rate_limited(retry_after);
                    log.lock().unwrap().push(Ev::Refused(start.elapsed(), retry_after));
                    permit.record_tokens(0);
                } else {
                    limiter.on_success();
                    tokio::time::sleep(Duration::from_millis(req.hold_ms)).await;
                    permit.record_tokens(req.est);
                }
                log.lock().unwrap().push(Ev::Release(i));
                drop(permit);
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        log.lock().unwrap().clone()
    })
}

fn check_rules(limits: &Limits, reqs: &[Req], log: &[Ev]) -> Result<(), TestCaseError> {
    let lane = |i: usize| reqs[i].lane;
    let grants: Vec<(usize, f64)> = log
        .iter()
        .filter_map(|e| match *e {
            Ev::Grant(i, t) => Some((i, t.as_secs_f64())),
            _ => None,
        })
        .collect();
    prop_assert_eq!(grants.len(), reqs.len(), "every request is granted once");

    // Never more permits than max_concurrency; the bulk lane never takes the reserved ones.
    let (mut in_use, mut in_use_bulk) = (0u32, 0u32);
    for ev in log {
        match *ev {
            Ev::Grant(i, _) => {
                in_use += 1;
                in_use_bulk += u32::from(lane(i) == Lane::Bulk);
            }
            Ev::Release(i) => {
                in_use -= 1;
                in_use_bulk -= u32::from(lane(i) == Lane::Bulk);
            }
            Ev::Enqueue(_) | Ev::Refused(..) => {}
        }
        prop_assert!(in_use <= limits.max_concurrency, "{} permits out of {}", in_use, limits.max_concurrency);
        prop_assert!(
            in_use_bulk <= limits.max_concurrency - limits.reserve_for_control,
            "bulk holds {} with {} reserved of {}",
            in_use_bulk,
            limits.reserve_for_control,
            limits.max_concurrency
        );
    }

    // Within a lane, a later request may start before an earlier one only while the earlier one
    // is blocked on its own token estimate: the later request's estimate must fit the budget
    // that could not fit the earlier one. Without a token budget the order is strict FIFO.
    for l in [Lane::Control, Lane::Bulk] {
        let arrived: Vec<usize> = log
            .iter()
            .filter_map(|e| match *e {
                Ev::Enqueue(i) if lane(i) == l => Some(i),
                _ => None,
            })
            .collect();
        let granted: Vec<usize> = grants.iter().map(|&(i, _)| i).filter(|&i| lane(i) == l).collect();
        let mut a_sorted = arrived.clone();
        let mut g_sorted = granted.clone();
        a_sorted.sort_unstable();
        g_sorted.sort_unstable();
        prop_assert_eq!(a_sorted, g_sorted, "{:?} lane every request is granted once", l);
        for (pos, &j) in granted.iter().enumerate() {
            let Some(j_arrival) = arrived.iter().position(|&x| x == j) else { continue };
            for &i in &arrived[..j_arrival] {
                let Some(i_granted) = granted.iter().position(|&x| x == i) else { continue };
                if i_granted > pos {
                    prop_assert!(limits.max_tpm > 0, "{:?} lane: {} overtook {} without a token budget", l, j, i);
                    prop_assert!(
                        reqs[i].est > reqs[j].est,
                        "{:?} lane: {} (est {}) overtook {} (est {})",
                        l,
                        j,
                        reqs[j].est,
                        i,
                        reqs[i].est
                    );
                }
            }
        }
    }

    // The control lane still goes first: a bulk request is granted while a control request waits
    // only when the control request's own estimate cannot fit the token budget the bulk's does.
    let mut waiting_control = BTreeSet::new();
    for ev in log {
        match *ev {
            Ev::Enqueue(i) if lane(i) == Lane::Control => {
                waiting_control.insert(i);
            }
            Ev::Grant(i, _) if lane(i) == Lane::Control => {
                waiting_control.remove(&i);
            }
            Ev::Grant(i, _) => {
                for &c in &waiting_control {
                    prop_assert!(
                        limits.max_tpm > 0 && reqs[c].est > reqs[i].est,
                        "bulk {} (est {}) granted while control {} (est {}) waited",
                        i,
                        reqs[i].est,
                        c,
                        reqs[c].est
                    );
                }
            }
            _ => {}
        }
    }

    // Nobody starts during a pause: after a 429 at t, no grant before t + Retry-After (or the
    // default pause without one), capped by the provider's max pause.
    let mut not_before = 0.0f64;
    for ev in log {
        match *ev {
            Ev::Refused(at, retry_after) => {
                let wait = retry_after
                    .unwrap_or_else(|| Duration::from_secs_f64(limits.default_pause_secs))
                    .min(Duration::from_secs_f64(limits.max_pause_secs))
                    .min(MAX_PAUSE);
                not_before = not_before.max((at + wait).as_secs_f64());
            }
            Ev::Grant(i, at) => {
                prop_assert!(
                    at.as_secs_f64() >= not_before - 1e-9,
                    "request {} started at {:?}, inside a pause",
                    i,
                    at
                );
            }
            _ => {}
        }
    }

    let refused = log.iter().any(|e| matches!(e, Ev::Refused(..)));
    if !refused {
        // In any window, starts never exceed the burst plus max_rps times its width.
        for a in 0..grants.len() {
            for b in a..grants.len() {
                let width = grants[b].1 - grants[a].1;
                let count = (b - a + 1) as f64;
                let allowed = limits.burst() + limits.max_rps * width + 1e-6;
                prop_assert!(count <= allowed, "{} starts in {:.3} s; at most {:.3} allowed", count, width, allowed);
            }
        }
        // When every request used exactly its estimate, the tokens granted in any window never
        // exceed the budget's capacity plus its refill over the window.
        if limits.max_tpm > 0 {
            let cap = limits.tpm_cap();
            for a in 0..grants.len() {
                let mut sum = 0u64;
                for b in a..grants.len() {
                    sum += reqs[grants[b].0].est;
                    let width = grants[b].1 - grants[a].1;
                    let allowed = cap + cap / 60.0 * width + 1e-6;
                    prop_assert!(
                        sum as f64 <= allowed,
                        "{} tokens in {:.3} s; at most {:.1} allowed",
                        sum,
                        width,
                        allowed
                    );
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
enum Op {
    Wait(u64),
    RateLimited(Option<u64>),
    Success,
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0u64..=20_000).prop_map(Op::Wait),
        prop::option::of(0u64..=5_000).prop_map(Op::RateLimited),
        Just(Op::Success),
    ]
}

fn aimd_limits() -> impl Strategy<Value = Limits> {
    (
        prop::sample::select(vec![1.0, 2.0, 4.0, 10.0, 25.0]),
        0.01f64..=1.0,
        0.05f64..=0.95,
        0.0f64..=10.0,
        0.0f64..=5.0,
        prop::option::of(0.1f64..=5.0),
    )
        .prop_map(|(max_rps, min_fraction, decrease_factor, recover_after_secs, increase_every_secs, step)| {
            Limits {
                max_rps,
                min_rps: max_rps * min_fraction,
                decrease_factor,
                recover_after_secs,
                increase_every_secs,
                increase_step: step.unwrap_or(0.0),
                max_concurrency: 1,
                ..Limits::default()
            }
        })
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

/// When each request of several projects starts: `(project, its place among the project's own, at)`.
fn starts_of_projects(limits: &Limits, reqs: &[(usize, u64)]) -> Vec<(usize, usize, Duration)> {
    paused_runtime().block_on(async {
        let limiter = Limiter::new("p", limits.clone()).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let start = Instant::now();
        let mut tasks = Vec::new();
        let mut places = [0; 3];
        for (i, &(project, hold_ms)) in reqs.iter().enumerate() {
            let place = places[project];
            places[project] += 1;
            let (limiter, log) = (Arc::clone(&limiter), Arc::clone(&log));
            tasks.push(tokio::spawn(crate::on_share(Share::new(format!("p{project}"), 1.0), async move {
                tokio::time::sleep_until(start + Duration::from_micros(i as u64)).await;
                let permit = limiter.acquire(Lane::Bulk, 0).await;
                log.lock().unwrap().push((project, place, start.elapsed()));
                tokio::time::sleep(Duration::from_millis(hold_ms)).await;
                drop(permit);
            })));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert!(limiter.lock().turns.is_empty(), "nothing is kept once nobody waits");
        log.lock().unwrap().clone()
    })
}

proptest! {
    /// Several projects on one account start no faster than one would, each in its own order, and
    /// as long as two of them wait neither gets more than the worth of two turns ahead of the other (one of
    /// them the first start of all, before the others had asked). A request holds its place for up to two
    /// seconds here and a turn is worth one at least, so one may have twice as many as another.
    #[test]
    fn projects_share_one_rate_and_take_turns(
        max_rps in prop::sample::select(vec![1.0, 2.0, 7.5]),
        max_concurrency in 1u32..=6,
        reqs in prop::collection::vec((0usize..3, 0u64..=2_000), 1..60),
    ) {
        let limits = Limits { max_concurrency, max_rps, burst: 1, ..Limits::default() };
        let starts = starts_of_projects(&limits, &reqs);
        prop_assert_eq!(starts.len(), reqs.len());
        for (a, (_, _, from)) in starts.iter().enumerate() {
            for (b, (_, _, to)) in starts.iter().enumerate().skip(a) {
                let allowed = limits.burst() + max_rps * (*to - *from).as_secs_f64() + 1e-6;
                prop_assert!((b - a + 1) as f64 <= allowed, "{} starts, {allowed} allowed", b - a + 1);
            }
        }
        let total = |project: usize| reqs.iter().filter(|(p, _)| *p == project).count();
        let mut had = [0usize; 3];
        for (n, (project, place, _)) in starts.iter().enumerate() {
            prop_assert_eq!(*place, had[*project], "a project's own requests keep their order");
            had[*project] += 1;
            for other in (0..3).filter(|other| had[*other] < total(*other)) {
                prop_assert!(had[*project] <= 2 * had[other] + 4, "{:?} after {} starts", had, n + 1);
            }
        }
    }
}

proptest! {
    #[test]
    fn scheduling_rules_hold_for_any_arrivals((limits, reqs) in scenario()) {
        let log = simulate(&limits, &reqs);
        check_rules(&limits, &reqs, &log)?;
    }

    #[test]
    fn aimd_cuts_gently_pauses_exactly_and_recovers(limits in aimd_limits(), ops in prop::collection::vec(op_strategy(), 1..60)) {
        paused_runtime().block_on(async {
            let l = Limiter::new("p", limits.clone()).unwrap();
            let mut before = l.snapshot();
            prop_assert!(close(before.rps, limits.max_rps));
            let (mut last_decrease, mut last_increase, mut last_429): (Option<Instant>, Option<Instant>, Option<Instant>) =
                (None, None, None);
            for op in &ops {
                match op {
                    Op::Wait(ms) => tokio::time::sleep(Duration::from_millis(*ms)).await,
                    Op::RateLimited(retry_after) => l.on_rate_limited(retry_after.map(Duration::from_millis)),
                    Op::Success => l.on_success(),
                }
                let now = Instant::now();
                let after = l.snapshot();
                let after_pace = l.lock().pace;
                let (old, new) = (before.rps, after.rps);
                prop_assert!(new >= limits.min_rps - 1e-9, "{} fell below min_rps {}", new, limits.min_rps);
                prop_assert!(new <= limits.max_rps + 1e-9, "{} rose above max_rps {}", new, limits.max_rps);
                if new < old {
                    prop_assert!(matches!(op, Op::RateLimited(_)), "only a 429 lowers the rate");
                    let expected = (old * limits.decrease_factor).max(limits.min_rps);
                    prop_assert!(close(new, expected), "{} -> {} is not one cut by {}", old, new, limits.decrease_factor);
                    if let Some(t) = last_decrease {
                        prop_assert!(now - t >= CUT_SPACING, "two cuts {:?} apart", now - t);
                    }
                    last_decrease = Some(now);
                } else if new > old {
                    prop_assert!(matches!(op, Op::Success), "only an accepted start raises the rate");
                    // Up to what is known to work a whole step; nothing waits, so none beyond.
                    let known = after_pace.map_or(limits.max_rps, |pace: f64| (pace * NEAR_PACE).min(limits.max_rps));
                    prop_assert!(close(new, (old + limits.step()).min(known)), "{} -> {} is not one step", old, new);
                    if let Some(t) = last_429 {
                        prop_assert!(secs_since(now, t) >= limits.recover_after_secs - 1e-9, "raised {:?} after a 429", now - t);
                    }
                    if let Some(t) = last_increase {
                        prop_assert!(secs_since(now, t) >= limits.increase_every_secs - 1e-9, "raised twice {:?} apart", now - t);
                    }
                    last_increase = Some(now);
                }
                if let Op::RateLimited(Some(ms)) = op {
                    // Exactly Retry-After plus at most the jitter (a longer pause already running
                    // is kept).
                    let wait = (*ms).min(millis(MAX_PAUSE));
                    prop_assert!(after.paused_ms >= wait, "paused {} ms for a {} ms Retry-After", after.paused_ms, ms);
                    prop_assert!(
                        after.paused_ms <= (wait + millis(MAX_JITTER)).max(before.paused_ms),
                        "paused {} ms for a {} ms Retry-After", after.paused_ms, ms
                    );
                }
                if matches!(op, Op::RateLimited(_)) {
                    last_429 = Some(now);
                }
                before = after;
            }
            // While requests wait, a quiet stretch of accepted starts climbs all the way back. Careful
            // steps are at least 0.025, for a fifth of the pace, and the others 0.1: 500 always suffice.
            let _out = l.acquire(Lane::Bulk, 0).await;
            let mut waits = Box::pin(l.acquire(Lane::Bulk, 0));
            prop_assert!(futures::poll!(waits.as_mut()).is_pending());
            let every = limits.increase_every_secs * CAREFUL_WAIT;
            let period = Duration::from_secs_f64(limits.recover_after_secs.max(every) + 1.0);
            for _ in 0..500 {
                if close(l.snapshot().rps, limits.max_rps) {
                    break;
                }
                tokio::time::sleep(period).await;
                l.on_success();
            }
            prop_assert!(close(l.snapshot().rps, limits.max_rps), "stuck at {}", l.snapshot().rps);
            Ok(())
        })?;
    }
}
