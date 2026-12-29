//! Permits, the lanes and the start rate.

use super::state::PACE_WITHIN;
use super::*;
use crate::ProviderError;

/// Limits with a burst of `ceil(max_rps)`, so a test can take several permits at once.
pub(super) fn limits(max_concurrency: u32, max_rps: f64) -> Limits {
    Limits { max_concurrency, max_rps, burst: 0, ..Limits::default() }
}

/// Polls `f` once the runtime is idle: `Some` if it completes without time passing.
pub(super) async fn ready<F: std::future::Future>(f: F) -> Option<F::Output> {
    tokio::time::timeout(Duration::from_millis(1), f).await.ok()
}

pub(super) fn between(d: Duration, low_ms: u64, high_ms: u64) -> bool {
    d >= Duration::from_millis(low_ms) && d <= Duration::from_millis(high_ms)
}

#[test]
fn the_defaults_are_valid_and_fit_a_two_starts_per_second_account() {
    let d = Limits::default();
    assert_eq!(d.validate(), Ok(()));
    assert_eq!((d.max_rps, d.burst(), d.max_concurrency, d.max_tpm), (2.0, 1.0, 64, 0));
    assert_eq!((d.decrease_factor, d.recover_after_secs, d.increase_every_secs, d.step()), (0.8, 3.0, 1.5, 0.2));
}

#[tokio::test(start_paused = true)]
async fn concurrency_is_capped_and_released_on_drop() {
    let l = Limiter::new("p", limits(2, 100.0)).unwrap();
    let a = l.acquire(Lane::Bulk, 0).await;
    let _b = l.acquire(Lane::Bulk, 0).await;
    let mut third = Box::pin(l.acquire(Lane::Bulk, 0));
    assert!(ready(third.as_mut()).await.is_none());
    assert_eq!(l.snapshot().bound, Some(Bound::Concurrency));
    drop(a);
    let third = ready(third.as_mut()).await;
    assert!(third.is_some());
    let s = l.snapshot();
    assert_eq!((s.in_use, s.requests, s.bound), (2, 3, None));
}

#[tokio::test(start_paused = true)]
async fn reserved_permits_are_for_the_control_lane() {
    let l = Limiter::new("p", Limits { reserve_for_control: 1, ..limits(3, 100.0) }).unwrap();
    let _a = l.acquire(Lane::Bulk, 0).await;
    let _b = l.acquire(Lane::Bulk, 0).await;
    let mut bulk = Box::pin(l.acquire(Lane::Bulk, 0));
    assert!(ready(bulk.as_mut()).await.is_none());
    drop(bulk);
    let c = ready(l.acquire(Lane::Control, 0)).await;
    assert!(c.is_some(), "the control lane gets the reserved permit");
    assert_eq!(l.snapshot().in_use_control, 1);
}

#[tokio::test(start_paused = true)]
async fn control_goes_first_when_a_slot_frees() {
    let l = Limiter::new("p", limits(1, 100.0)).unwrap();
    let held = l.acquire(Lane::Bulk, 0).await;
    let mut bulk = Box::pin(l.acquire(Lane::Bulk, 0));
    assert!(ready(bulk.as_mut()).await.is_none());
    let mut control = Box::pin(l.acquire(Lane::Control, 0));
    assert!(ready(control.as_mut()).await.is_none());
    let s = l.snapshot();
    assert_eq!((s.queued_control, s.queued_bulk), (1, 1));
    drop(held);
    assert!(ready(bulk.as_mut()).await.is_none(), "bulk arrived first but waits");
    let c = ready(control.as_mut()).await.unwrap();
    drop(c);
    assert!(ready(bulk.as_mut()).await.is_some());
}

#[tokio::test(start_paused = true)]
async fn control_goes_first_for_start_tokens_too() {
    let l = Limiter::new("p", Limits::default()).unwrap();
    drop(l.acquire(Lane::Bulk, 0).await); // the bucket is empty now
    let start = Instant::now();
    let mut bulk = Box::pin(l.acquire(Lane::Bulk, 0));
    assert!(ready(bulk.as_mut()).await.is_none());
    let mut control = Box::pin(l.acquire(Lane::Control, 0));
    assert!(ready(control.as_mut()).await.is_none());
    assert_eq!(l.snapshot().bound, Some(Bound::RequestRate));
    drop(control.await);
    assert!(between(start.elapsed(), 499, 501), "{:?}", start.elapsed());
    assert!(ready(bulk.as_mut()).await.is_none(), "the bulk request waits for the next token");
    drop(bulk.await);
    assert!(between(start.elapsed(), 999, 1001), "{:?}", start.elapsed());
}

#[tokio::test(start_paused = true)]
async fn the_start_rate_spaces_out_requests() {
    let l = Limiter::new("p", Limits { burst: 2, ..limits(100, 2.0) }).unwrap();
    let start = Instant::now();
    for _ in 0..6 {
        drop(l.acquire(Lane::Bulk, 0).await);
    }
    // A burst of 2 at once, then one every half second.
    assert!(between(start.elapsed(), 1990, 2010), "{:?}", start.elapsed());
}

#[tokio::test(start_paused = true)]
async fn a_rate_that_does_not_divide_a_second_evenly_does_not_spin() {
    // 1/3 s cannot be represented exactly; the waiter must still make progress.
    let l = Limiter::new("p", Limits { burst: 1, ..limits(100, 3.0) }).unwrap();
    let start = Instant::now();
    for _ in 0..10 {
        drop(l.acquire(Lane::Bulk, 0).await);
    }
    assert!(between(start.elapsed(), 2990, 3050), "{:?}", start.elapsed());
}

#[tokio::test(start_paused = true)]
async fn telemetry_counts_limit_kinds_and_prunes_old_events() {
    let l = Limiter::new("vela", limits(4, 10.0)).unwrap();
    l.on_rate_limit_error(&ProviderError::Status {
        status: 429,
        message: "1 request at a time".into(),
        retry_after: None,
    });
    l.on_rate_limit_error(&ProviderError::Status {
        status: 429,
        message: "out of quota".into(),
        retry_after: Some(Duration::from_secs(3600)),
    });
    l.on_rate_limit_error(&ProviderError::Status {
        status: 529,
        message: "overloaded".into(),
        retry_after: Some(Duration::from_secs(1)),
    });
    l.on_rate_limit_error(&ProviderError::Status {
        status: 429,
        message: "rate_limit_exceeded".into(),
        retry_after: Some(Duration::from_secs(1)),
    });
    let t = l.telemetry();
    assert_eq!((t.rate_limited_15m, t.concurrency_limited_15m, t.quota_limited_15m, t.overloaded_15m), (4, 1, 1, 1));
    assert!(t.last_limit_ago_ms.is_some());
    tokio::time::advance(Duration::from_secs(15 * 60 + 1)).await;
    let t = l.telemetry();
    assert_eq!((t.rate_limited_15m, t.concurrency_limited_15m, t.quota_limited_15m, t.overloaded_15m), (0, 0, 0, 0));
    assert_eq!(t.last_limit_ago_ms, None);
}

#[tokio::test(start_paused = true)]
async fn the_start_wait_counts_the_queue_and_a_pause() {
    // One start every two seconds, one at once.
    let l = Limiter::new("p", Limits { max_rps: 0.5, burst: 1, ..Limits::default() }).unwrap();
    let wait = |lane| l.start_wait(lane).as_secs_f64();
    assert_eq!(l.start_wait(Lane::Bulk), Duration::ZERO, "a full bucket starts at once");
    let _running = l.acquire(Lane::Bulk, 0).await;
    assert!((wait(Lane::Bulk) - 2.0).abs() < 0.01, "an empty bucket: {}", wait(Lane::Bulk));
    let mut queued = Box::pin(l.acquire(Lane::Bulk, 0));
    assert!(ready(queued.as_mut()).await.is_none());
    assert!((wait(Lane::Bulk) - 4.0).abs() < 0.01, "the queued request goes first: {}", wait(Lane::Bulk));
    assert!((wait(Lane::Control) - 2.0).abs() < 0.01, "the control lane passes it: {}", wait(Lane::Control));
    // The estimate holds: the queued request starts when it said it would.
    let asked = Instant::now();
    let _second = queued.await;
    assert!(between(asked.elapsed(), 1990, 2010), "{:?}", asked.elapsed());
    // A pause ends in one start at once; the wait is the rest of the pause.
    l.on_rate_limited(Some(Duration::from_secs(5)));
    let paused = l.start_wait(Lane::Bulk);
    assert!(between(paused, 5000, 5250), "{paused:?}");
    assert_eq!(paused.as_millis(), u128::from(l.snapshot().paused_ms));
}

#[tokio::test(start_paused = true)]
async fn a_rate_increase_wakes_a_waiter_early() {
    let l = Limiter::new(
        "p",
        Limits {
            min_rps: 0.1,
            decrease_factor: 0.1,
            increase_step: 9.9,
            recover_after_secs: 0.0,
            increase_every_secs: 0.0,
            ..limits(10, 10.0)
        },
    )
    .unwrap();
    l.on_rate_limited(Some(Duration::ZERO)); // 10 -> 1
    tokio::time::sleep(PACE_WITHIN).await;
    l.on_rate_limited(Some(Duration::ZERO)); // 1 -> 0.1
    tokio::time::sleep(Duration::from_secs(2)).await;
    drop(l.acquire(Lane::Bulk, 0).await);
    let start = Instant::now();
    let mut next = Box::pin(l.acquire(Lane::Bulk, 0));
    assert!(ready(next.as_mut()).await.is_none());
    l.on_success(); // back to 10 starts a second: the token is due in a tenth of a second
    next.await;
    assert!(start.elapsed() < Duration::from_millis(150), "{:?}", start.elapsed());
}

#[test]
fn permits_and_limiters_debug_without_internals() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
    rt.block_on(async {
        let l = Limiter::new("main", Limits::default()).unwrap();
        assert!(format!("{l:?}").contains("main"));
        assert_eq!(l.account(), "main");
        let p = l.acquire(Lane::Control, 7).await;
        assert!(format!("{p:?}").contains("est: 7"));
    });
}
