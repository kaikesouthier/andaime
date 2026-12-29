//! Who goes first, and that nobody waits for ever.

use super::*;
use crate::limiter::Limiter;
use crate::limiter::tests::{between, limits, ready};
use std::sync::{Arc, Mutex};

/// Seen live: with a line of a minute and more, audits waited as long as everything else.
#[tokio::test(start_paused = true)]
async fn what_is_urgent_goes_first_in_a_line_of_minutes_too() {
    let l = Limiter::new("p", Limits { max_rps: 0.5, ..limits(100, 0.5) }).unwrap();
    drop(l.acquire(Lane::Bulk, 0).await);
    let ask = |rank: u32| {
        let l = Arc::clone(&l);
        tokio::spawn(crate::at_rank(rank, async move {
            let asked = Instant::now();
            drop(l.acquire(Lane::Bulk, 0).await);
            asked.elapsed()
        }))
    };
    let builders: Vec<_> = (0..90).map(|_| ask(2)).collect();
    tokio::time::sleep(Duration::from_secs(100)).await;
    let audit = ask(0).await.unwrap();
    assert!(audit <= Duration::from_secs(4), "{audit:?}");
    builders.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(start_paused = true)]
async fn urgent_requests_start_first_in_their_projects_line_and_none_is_starved() {
    let l = Limiter::new("p", Limits { max_rps: 1.0, ..limits(100, 1.0) }).unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    drop(l.acquire(Lane::Bulk, 0).await);
    let ask = |project: &str, rank: u32, name: &'static str| {
        let (l, log) = (Arc::clone(&l), Arc::clone(&log));
        tokio::spawn(crate::on_share(
            Share::new(project.to_owned(), 1.0),
            crate::at_rank(rank, async move {
                drop(l.acquire(Lane::Bulk, 0).await);
                log.lock().unwrap().push(name);
            }),
        ))
    };
    let wait_at =
        |rank| crate::with_share(Share::new("a", 1.0), || crate::with_rank(rank, || l.start_wait(Lane::Bulk)));
    let mut asked = vec![ask("a", 2, "a-builder"), ask("a", 2, "a-builder"), ask("b", 3, "b-improves")];
    assert!(ready(std::future::pending::<()>()).await.is_none());
    assert!(wait_at(0) < wait_at(2), "{:?} {:?}", wait_at(0), wait_at(2));
    asked.push(ask("a", 0, "a-audit"));
    for request in asked {
        request.await.unwrap();
    }
    // The other project keeps its turn, however little its request matters: the audit goes first, but took none.
    let order = std::mem::take(&mut *log.lock().unwrap());
    assert_eq!(order.iter().position(|n| *n == "a-audit"), order.iter().position(|n| n.starts_with("a-")), "{order:?}");
    assert!(order.iter().take(3).any(|n| *n == "b-improves"), "{order:?}");

    // A line of ever new audits passes one that improves things only for so long.
    let start = Instant::now();
    let improves = ask("a", 3, "a-improves");
    let audits: Vec<_> = (0..1_500)
        .map(|n| {
            let (l, at) = (Arc::clone(&l), start + Duration::from_millis(900 * n));
            tokio::spawn(crate::on_share(
                Share::new("a", 1.0),
                crate::at_rank(0, async move {
                    tokio::time::sleep_until(at).await;
                    drop(l.acquire(Lane::Bulk, 0).await);
                }),
            ))
        })
        .collect();
    improves.await.unwrap();
    let most = LAST_AGE + RANK_AGE * 2;
    assert!(start.elapsed() >= most && start.elapsed() < most + Duration::from_secs(5), "{:?}", start.elapsed());
    audits.iter().for_each(tokio::task::JoinHandle::abort);
}

/// Seen live: a line of minutes, in which builders who close a hole waited longer than those who polish.
#[tokio::test(start_paused = true)]
async fn what_matters_more_waits_less_in_a_line_of_minutes() {
    let l = Limiter::new("p", Limits { max_rps: 0.05, min_rps: 0.01, ..limits(100, 0.05) }).unwrap();
    drop(l.acquire(Lane::Bulk, 0).await);
    // Each asks again half a minute after it was answered, as agents do, for three hours.
    let until = Instant::now() + Duration::from_secs(3 * 3_600);
    let agent = |rank: u32| {
        let l = Arc::clone(&l);
        tokio::spawn(crate::at_rank(rank, async move {
            let mut waits = Vec::new();
            while Instant::now() < until {
                let asked = Instant::now();
                drop(l.acquire(Lane::Bulk, 0).await);
                waits.push(asked.elapsed());
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            waits
        }))
    };
    let all: Vec<_> = [1, 3].map(|rank| (0..9).map(|_| agent(rank)).collect::<Vec<_>>()).into();
    let mut middle = Vec::new();
    for agents in all {
        let mut waits = Vec::new();
        for agent in agents {
            waits.extend(agent.await.unwrap());
        }
        waits.sort_unstable();
        assert!(*waits.last().unwrap() <= LAST_AGE + RANK_AGE * 3, "nobody waits for ever: {waits:?}");
        middle.push(waits[waits.len() / 2]);
    }
    assert!(middle[0] * 3 < middle[1], "{middle:?}");
}

/// Seen live: a project of weight 1 beside three of weight 10. Its audits waited 25 s for each question behind the
/// others' builders, about five minutes in all, and held a place at the gate meanwhile.
#[tokio::test(start_paused = true)]
async fn an_audit_of_a_small_project_passes_the_builders_of_a_big_one() {
    let l = Limiter::new("p", Limits { max_rps: 1.0, ..limits(100, 1.0) }).unwrap();
    drop(l.acquire(Lane::Bulk, 0).await);
    let ask = |project: &str, weight: f64, rank: u32| {
        let l = Arc::clone(&l);
        tokio::spawn(crate::on_share(
            Share::new(project.to_owned(), weight),
            crate::at_rank(rank, async move {
                let asked = Instant::now();
                drop(l.acquire(Lane::Bulk, 0).await);
                asked.elapsed()
            }),
        ))
    };
    let big: Vec<_> = (0..300).map(|_| ask("big", 10.0, 2)).collect();
    let small: Vec<_> = (0..3).map(|_| ask("small", 1.0, 2)).collect();
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let audit = ask("small", 1.0, 0).await.unwrap();
        assert!(audit <= Duration::from_secs(2), "{audit:?}");
    }
    // What the small one builds still has its share alone: one turn in eleven.
    let mut waits = Vec::new();
    for builder in small {
        waits.push(builder.await.unwrap().as_secs());
    }
    assert!((11..=22).contains(&waits[1]) && (22..=36).contains(&waits[2]), "{waits:?}");
    big.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(start_paused = true)]
async fn the_token_budget_reserves_and_settles() {
    // 600 tokens a minute = 10 a second.
    let l = Limiter::new("p", Limits { max_tpm: 600, ..limits(10, 100.0) }).unwrap();
    let mut p = l.acquire(Lane::Bulk, 500).await;
    p.record_tokens(100); // used far less than reserved: 400 come back
    drop(p);
    assert!((l.snapshot().tpm_available - 500.0).abs() < 1.0);
    let _q = l.acquire(Lane::Bulk, 500).await;
    let start = Instant::now();
    let mut r = Box::pin(l.acquire(Lane::Bulk, 300));
    assert!(ready(r.as_mut()).await.is_none());
    assert_eq!(l.snapshot().bound, Some(Bound::Tokens), "the head's own estimate is checked");
    drop(r.await); // 0 left: waits ~30 s for 300
    assert!(between(start.elapsed(), 29_000, 31_000), "{:?}", start.elapsed());
    assert_eq!(l.snapshot().tokens_used, 100 + 300);
}

#[tokio::test(start_paused = true)]
async fn a_late_refund_never_lifts_the_budget_above_its_cap() {
    let l = Limiter::new("p", Limits { max_tpm: 600, ..limits(10, 100.0) }).unwrap();
    let mut p = l.acquire(Lane::Bulk, 600).await;
    tokio::time::sleep(Duration::from_secs(120)).await; // the budget refills meanwhile
    p.record_tokens(0);
    drop(p);
    assert_eq!(l.snapshot().tpm_available, 600.0);
}

#[tokio::test(start_paused = true)]
async fn an_estimate_above_the_whole_budget_waits_for_a_full_bucket() {
    let l = Limiter::new("p", Limits { max_tpm: 600, ..limits(10, 100.0) }).unwrap();
    drop(l.acquire(Lane::Bulk, 300).await);
    let start = Instant::now();
    drop(l.acquire(Lane::Bulk, 10_000).await);
    assert!(between(start.elapsed(), 29_000, 31_000), "{:?}", start.elapsed());
}

#[tokio::test(start_paused = true)]
async fn a_token_blocked_head_does_not_stall_a_smaller_request_behind_it() {
    let l = Limiter::new("p", Limits { max_tpm: 600, ..limits(10, 100.0) }).unwrap();
    let _held = l.acquire(Lane::Bulk, 500).await; // 100 tokens left
    let mut large = Box::pin(l.acquire(Lane::Bulk, 500));
    assert!(ready(large.as_mut()).await.is_none());
    assert_eq!(l.snapshot().bound, Some(Bound::Tokens));
    let mut small = Box::pin(l.acquire(Lane::Bulk, 100));
    assert!(ready(small.as_mut()).await.is_some(), "the smaller request starts while the head waits");
    assert!(ready(large.as_mut()).await.is_none(), "the head still waits for its own estimate");
}

#[tokio::test(start_paused = true)]
async fn a_blocked_head_reserves_its_turn_once_its_wait_is_due() {
    let l = Limiter::new("p", Limits { max_tpm: 600, ..limits(10, 100.0) }).unwrap();
    let _held = l.acquire(Lane::Bulk, 500).await; // 100 tokens left
    let mut large = Box::pin(l.acquire(Lane::Bulk, 500));
    assert!(ready(large.as_mut()).await.is_none());
    drop(l.acquire(Lane::Bulk, 100).await); // the remaining tokens go to a smaller request
    assert!(l.snapshot().tpm_available < 1.0);

    // The head's original wait was 40 s; the smaller request used the 100 tokens it would
    // have been relying on, so after 40 s it still needs 100 more. It is now overdue and
    // later requests wait behind it instead of bypassing it again.
    tokio::time::advance(Duration::from_secs(40)).await;
    let mut later = Box::pin(l.acquire(Lane::Bulk, 100));
    assert!(ready(later.as_mut()).await.is_none(), "an overdue head is not bypassed");
    tokio::time::advance(Duration::from_secs(10)).await;
    let granted = ready(large.as_mut()).await;
    assert!(granted.is_some(), "the head gets its turn once its budget is there");
    assert!(ready(later.as_mut()).await.is_none(), "the later request waits for the head's tokens");
}

#[tokio::test(start_paused = true)]
async fn a_control_head_blocked_on_its_own_tokens_does_not_stall_a_smaller_bulk() {
    let l = Limiter::new("p", Limits { max_tpm: 600, ..limits(10, 100.0) }).unwrap();
    let _held = l.acquire(Lane::Bulk, 500).await; // 100 tokens left
    let mut control = Box::pin(l.acquire(Lane::Control, 500));
    assert!(ready(control.as_mut()).await.is_none());
    let mut bulk = Box::pin(l.acquire(Lane::Bulk, 100));
    assert!(ready(bulk.as_mut()).await.is_some(), "the control lane is checked first, but cannot hold the budget idle");
    assert!(ready(control.as_mut()).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_dropped_waiter_does_not_block_the_queue() {
    let l = Limiter::new("p", limits(1, 100.0)).unwrap();
    let held = l.acquire(Lane::Bulk, 0).await;
    let mut first = Box::pin(l.acquire(Lane::Bulk, 0));
    assert!(ready(first.as_mut()).await.is_none());
    let mut second = Box::pin(l.acquire(Lane::Bulk, 0));
    assert!(ready(second.as_mut()).await.is_none());
    assert_eq!(l.snapshot().queued_bulk, 2);
    drop(first);
    drop(held);
    assert!(ready(second.as_mut()).await.is_some());
    assert_eq!(l.snapshot().queued_bulk, 0);
}

/// Queues a request of `project` that notes its name in `log` when it starts.
fn queue(l: &Arc<Limiter>, project: &Share, lane: Lane, log: &Arc<Mutex<Vec<String>>>) -> tokio::task::JoinHandle<()> {
    let (l, project, log) = (Arc::clone(l), project.clone(), Arc::clone(log));
    tokio::spawn(crate::on_share(project.clone(), async move {
        drop(l.acquire(lane, 0).await);
        log.lock().unwrap().push(project.name().to_string());
    }))
}

#[tokio::test(start_paused = true)]
async fn a_long_line_of_one_project_does_not_hold_up_the_few_of_another() {
    let l = Limiter::new("p", limits(100, 2.0)).unwrap();
    let (many, few) = (Share::new("many", 1.0), Share::new("few", 1.0));
    let log = Arc::new(Mutex::new(Vec::new()));
    drop(l.acquire(Lane::Bulk, 0).await); // the burst of 2 is half gone
    let mut waiting: Vec<_> = (0..60).map(|_| queue(&l, &many, Lane::Bulk, &log)).collect();
    assert!(ready(std::future::pending::<()>()).await.is_none());
    let wait_of = |project: &Share| crate::with_share(project.clone(), || l.start_wait(Lane::Bulk));
    assert!(wait_of(&many) > Duration::from_secs(29), "behind its own line: {:?}", wait_of(&many));
    assert!(wait_of(&few) < Duration::from_secs(1), "not behind the line of another: {:?}", wait_of(&few));

    let start = Instant::now();
    let late: Vec<_> = (0..4).map(|_| queue(&l, &few, Lane::Bulk, &log)).collect();
    for request in late {
        request.await.unwrap();
    }
    assert!(start.elapsed() < Duration::from_millis(4_100), "8 turns at 2 a second: {:?}", start.elapsed());
    for request in waiting.drain(..) {
        request.await.unwrap();
    }
    // The rate is the account's: 64 starts take as long as they would for one project.
    assert!(between(start.elapsed(), 31_000, 32_100), "{:?}", start.elapsed());
    assert!(l.lock().turns.is_empty(), "nothing is kept once nobody waits");
}

#[tokio::test(start_paused = true)]
async fn a_heavier_project_starts_more_often_and_the_control_lane_still_goes_first() {
    let l = Limiter::new("p", Limits { burst: 1, ..limits(100, 2.0) }).unwrap();
    let (heavy, light) = (Share::new("heavy", 3.0), Share::new("light", 1.0));
    let log = Arc::new(Mutex::new(Vec::new()));
    drop(l.acquire(Lane::Bulk, 0).await);
    let mut requests = Vec::new();
    for _ in 0..12 {
        requests.push(queue(&l, &light, Lane::Bulk, &log));
        requests.push(queue(&l, &heavy, Lane::Bulk, &log));
    }
    assert!(ready(std::future::pending::<()>()).await.is_none());
    let control = Share::new("control", 1.0);
    requests.push(queue(&l, &control, Lane::Control, &log));
    for request in requests {
        request.await.unwrap();
    }
    let log = log.lock().unwrap();
    assert_eq!(log[0], "control");
    assert_eq!(log[1..13].iter().filter(|p| *p == "heavy").count(), 9, "three of four: {log:?}");
    assert_eq!(log.len(), 25, "and what one leaves the other gets");
}

#[tokio::test(start_paused = true)]
async fn a_request_that_leaves_the_queue_leaves_no_turn_behind() {
    let l = Limiter::new("p", Limits { burst: 1, ..limits(100, 2.0) }).unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    drop(l.acquire(Lane::Bulk, 0).await);
    let gone: Vec<_> = (0..5).map(|_| queue(&l, &Share::new("gone", 1.0), Lane::Bulk, &log)).collect();
    let stays: Vec<_> = (0..2).map(|_| queue(&l, &Share::new("stays", 1.0), Lane::Bulk, &log)).collect();
    assert!(ready(std::future::pending::<()>()).await.is_none());
    let start = Instant::now();
    for request in gone {
        request.abort();
    }
    for request in stays {
        request.await.unwrap();
    }
    assert!(start.elapsed() < Duration::from_millis(1_001), "{:?}", start.elapsed());
    assert_eq!(*log.lock().unwrap(), ["stays", "stays"]);
    assert_eq!(l.snapshot().queued_bulk, 0);
    assert!(l.lock().turns.is_empty());
}
