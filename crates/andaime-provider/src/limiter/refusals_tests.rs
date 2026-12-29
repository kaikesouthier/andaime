//! A refusal slows the account down as much as it says, and not for longer.

use super::*;
use crate::ProviderError;
use crate::limiter::limits::Limits;
use crate::limiter::seen::Bound;
use crate::limiter::tests::{between, limits, ready};
use crate::limiter::{Lane, MAX_JITTER};
use std::sync::{Arc, Mutex};

#[tokio::test(start_paused = true)]
async fn a_429_cuts_the_rate_gently_and_pauses_for_exactly_retry_after_plus_jitter() {
    let l = Limiter::new("p", limits(10, 2.0)).unwrap();
    drop(l.acquire(Lane::Bulk, 0).await); // the bucket is empty
    l.on_rate_limited(Some(Duration::from_secs(1)));
    l.on_rate_limited(Some(Duration::from_secs(1))); // the same burst: no second cut
    let s = l.snapshot();
    assert_eq!((s.rps, s.rate_limited), (1.6, 2));
    assert!(between(Duration::from_millis(s.paused_ms), 1000, 1250), "{}", s.paused_ms);
    let cut = s.last_cut.unwrap();
    assert_eq!((cut.from_rps, cut.to_rps), (2.0, 1.6));

    let start = Instant::now();
    let mut first = Box::pin(l.acquire(Lane::Control, 0));
    assert!(ready(first.as_mut()).await.is_none());
    assert_eq!(l.snapshot().bound, Some(Bound::Paused));
    drop(first.await);
    assert!(between(start.elapsed(), 1000, 1250), "the retry goes right after the pause: {:?}", start.elapsed());
    let resumed = Instant::now();
    drop(l.acquire(Lane::Control, 0).await);
    assert!(between(resumed.elapsed(), 624, 626), "then one start per 1/1.6 s: {:?}", resumed.elapsed());
}

#[tokio::test(start_paused = true)]
async fn after_a_pause_starts_resume_at_the_cut_rate_not_in_a_burst() {
    let l = Limiter::new("p", Limits { burst: 4, ..limits(100, 4.0) }).unwrap();
    l.on_rate_limited(Some(Duration::from_secs(10)));
    let mut grants = Vec::new();
    for _ in 0..4 {
        drop(l.acquire(Lane::Bulk, 0).await);
        grants.push(Instant::now());
    }
    for pair in grants.windows(2) {
        let gap = pair[1] - pair[0];
        assert!(between(gap, 312, 313), "one start per 1/3.2 s after the pause: {gap:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn without_retry_after_the_pause_stays_at_default_and_a_success_resets_it() {
    let l = Limiter::new("p", Limits { default_pause_secs: 1.0, ..limits(10, 2.0) }).unwrap();
    for _ in 0..4 {
        l.on_rate_limited(None);
        let paused = l.snapshot().paused_ms;
        assert!((1000..=1250).contains(&paused), "a 429 pause is short and bounded: {paused}");
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    l.on_success();
    l.on_rate_limited(None);
    assert!(l.snapshot().paused_ms <= 1250, "an accepted start ends the run");
}

#[tokio::test(start_paused = true)]
async fn a_long_retry_after_pauses_at_most_the_cap() {
    let l = Limiter::new("p", limits(1, 10.0)).unwrap();
    l.on_rate_limited(Some(Duration::from_secs(3600)));
    let paused = Duration::from_millis(l.snapshot().paused_ms);
    assert!(paused >= MAX_PAUSE && paused <= MAX_PAUSE + MAX_JITTER, "{paused:?}");
}

#[tokio::test(start_paused = true)]
async fn a_concurrency_429_settles_briefly_without_cutting_the_rate() {
    let l = Limiter::new("p", limits(4, 10.0)).unwrap();
    drop(l.acquire(Lane::Bulk, 0).await);
    l.on_rate_limit_error(&ProviderError::Status {
        status: 429,
        message: "Temporarily limited to 1 request at a time".into(),
        retry_after: Some(Duration::from_secs(10)),
    });
    let s = l.snapshot();
    assert_eq!((s.rps, s.rate_limited), (10.0, 1), "concurrency is not the start rate");
    assert!(
        between(
            Duration::from_millis(s.paused_ms),
            100,
            100 + u64::try_from(MAX_JITTER.as_millis()).unwrap_or(u64::MAX)
        ),
        "{}",
        s.paused_ms
    );
    assert_eq!(s.last_cut, None);
}

#[tokio::test(start_paused = true)]
async fn a_concurrency_429_lowers_the_cap_to_the_stated_limit_and_serializes() {
    let l = Limiter::new("vela", limits(4, 10.0)).unwrap();
    let held = l.acquire(Lane::Bulk, 0).await;
    l.on_rate_limit_error(&ProviderError::Status {
        status: 429,
        message: "Temporarily limited to 1 request at a time (Chat and API) due to high 24-hour usage \
                  (account_concurrency)"
            .into(),
        retry_after: Some(Duration::from_secs(10)),
    });
    assert_eq!(l.effective_concurrency(), 1, "the stated cap replaces the configured one");
    // The settle pause passes; the second request still waits behind the held permit.
    tokio::time::advance(Duration::from_millis(400)).await;
    let mut second = Box::pin(l.acquire(Lane::Bulk, 0));
    assert!(ready(second.as_mut()).await.is_none(), "the lowered cap serializes requests");
    drop(held);
    let second = ready(second.as_mut()).await.expect("the second request starts once the first is released");
    drop(second);
    let t = l.telemetry();
    assert_eq!((t.effective_concurrency, t.max_concurrency), (1, 4));
    assert_eq!((t.rate_limited_15m, t.concurrency_limited_15m), (1, 1));
    assert_eq!(l.snapshot().rps, 10.0, "concurrency is not the start rate");
}

#[tokio::test(start_paused = true)]
async fn a_concurrency_429_without_a_number_lowers_the_cap_one_step() {
    let l = Limiter::new("p", limits(4, 10.0)).unwrap();
    for expected in [3, 2, 1, 1] {
        l.on_concurrency_limited();
        assert_eq!(l.effective_concurrency(), expected);
    }
    // A reservation never takes the last permit from everyone at the collapsed cap.
    let reserved = Limiter::new("p", Limits { reserve_for_control: 1, ..limits(2, 10.0) }).unwrap();
    reserved.on_concurrency_limited_with_limit(Some(1));
    tokio::time::advance(Duration::from_millis(400)).await;
    let first = ready(Box::pin(reserved.acquire(Lane::Bulk, 0))).await;
    assert!(first.is_some(), "bulk still gets the single permit at an effective cap of 1");
    drop(first);
}

#[tokio::test(start_paused = true)]
async fn a_reduced_concurrency_cap_recovers_one_step_after_a_quiet_spell() {
    let l = Limiter::new("p", limits(2, 10.0)).unwrap();
    l.on_concurrency_limited_with_limit(Some(1));
    assert_eq!(l.effective_concurrency(), 1);
    tokio::time::advance(Duration::from_secs(31)).await;
    l.on_success();
    l.on_success();
    assert_eq!(l.effective_concurrency(), 1, "not before enough accepted starts");
    l.on_success();
    assert_eq!(l.effective_concurrency(), 2, "restored after a quiet spell and three accepted starts");
}

/// Seen live: from one hour to the next a provider let 15 requests of an account run at once.
#[tokio::test(start_paused = true)]
async fn a_stated_cap_is_held_and_not_undercut() {
    let l = Limiter::new("p", Limits { burst: 64, ..limits(64, 10.0) }).unwrap();
    let mut held = Vec::new();
    for _ in 0..18 {
        held.push(l.acquire(Lane::Bulk, 0).await);
    }
    let refused = ProviderError::Status {
        status: 429,
        message: "This account already has 15 requests running, the most it can have at once. (rate_limit_exceeded)"
            .into(),
        retry_after: None,
    };
    for _ in 0..3 {
        held.pop();
        l.on_rate_limit_error(&refused);
    }
    assert_eq!(l.effective_concurrency(), 15, "three refusals of one moment are one");
    assert_eq!(l.snapshot().rps, 10.0, "it is not the start rate");

    // Later somebody else has one of the places, for a while.
    tokio::time::advance(Duration::from_secs(10)).await;
    held.pop();
    l.on_rate_limit_error(&refused);
    assert_eq!(l.effective_concurrency(), 14);
    tokio::time::advance(CONCURRENCY_RETURN_QUIET).await;
    (0..3).for_each(|_| l.on_success());
    assert_eq!(l.effective_concurrency(), 15, "back at the stated cap soon");
    tokio::time::advance(CONCURRENCY_RETURN_QUIET).await;
    (0..3).for_each(|_| l.on_success());
    assert_eq!(l.effective_concurrency(), 15, "past it only after a longer quiet spell");
    tokio::time::advance(CONCURRENCY_RECOVER_QUIET).await;
    l.on_success();
    assert_eq!(l.effective_concurrency(), 16, "a limit that was raised is found out");
}

#[tokio::test(start_paused = true)]
async fn an_out_of_quota_429_is_counted_but_does_not_pause_the_shared_account() {
    let l = Limiter::new("p", limits(4, 10.0)).unwrap();
    l.on_rate_limit_error(&ProviderError::Status {
        status: 429,
        message: "Rate limit reached (rate_limit_exceeded)".into(),
        retry_after: Some(Duration::from_secs(3600)),
    });
    let s = l.snapshot();
    assert_eq!((s.rps, s.rate_limited, s.paused_ms), (10.0, 1, 0), "other keys may still serve");
}

#[tokio::test(start_paused = true)]
async fn a_providers_max_pause_caps_a_long_retry_after() {
    let l = Limiter::new("p", Limits { max_pause_secs: 1.0, ..limits(1, 10.0) }).unwrap();
    l.on_rate_limited(Some(Duration::from_secs(24)));
    let paused = Duration::from_millis(l.snapshot().paused_ms);
    assert!(paused >= Duration::from_secs(1) && paused <= Duration::from_millis(1250), "{paused:?}");
}

#[tokio::test(start_paused = true)]
async fn the_rate_recovers_within_seconds_with_the_defaults() {
    let l = Limiter::new("p", Limits::default()).unwrap();
    l.on_rate_limited(Some(Duration::from_secs(1)));
    assert_eq!(l.snapshot().rps, 1.6);
    tokio::time::sleep(Duration::from_millis(2900)).await;
    l.on_success();
    assert_eq!(l.snapshot().rps, 1.6, "not before 3 s of quiet");
    tokio::time::sleep(Duration::from_millis(100)).await;
    l.on_success();
    assert!((l.snapshot().rps - 1.8).abs() < 1e-9);
    l.on_success();
    assert!((l.snapshot().rps - 1.8).abs() < 1e-9, "one step per 1.5 s");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    l.on_success();
    assert_eq!(l.snapshot().rps, 2.0, "back at max_rps 4.5 s after the 429");
    tokio::time::sleep(Duration::from_secs(10)).await;
    l.on_success();
    assert_eq!(l.snapshot().rps, 2.0, "never above max_rps");
}

/// Lets `agents` ask for one start after the other, for `secs`, at a provider that takes `pace`
/// starts in any second and refuses the others. Returns the starts it took and refused in the
/// second half of that time.
async fn taken_and_refused(limits: Limits, pace: usize, agents: usize, secs: u64) -> (usize, usize) {
    let l = Limiter::new("p", limits).unwrap();
    let begun = Instant::now();
    let taken = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let refused = Arc::new(Mutex::new(0));
    let half = Duration::from_secs(secs / 2);
    let work = (0..agents).map(|_| {
        let (l, taken, refused) = (Arc::clone(&l), Arc::clone(&taken), Arc::clone(&refused));
        async move {
            loop {
                let permit = l.acquire(Lane::Bulk, 0).await;
                let now = Instant::now();
                let lately = |at: &&Instant| now.saturating_duration_since(**at) < Duration::from_secs(1);
                let full = {
                    let mut taken = taken.lock().unwrap();
                    let full = taken.iter().rev().take_while(lately).count() >= pace;
                    if !full {
                        taken.push(now);
                    }
                    full
                };
                tokio::time::sleep(Duration::from_millis(200)).await;
                if full {
                    if begun.elapsed() > half {
                        *refused.lock().unwrap() += 1;
                    }
                    drop(permit);
                    l.on_rate_limited(Some(Duration::from_secs(1)));
                    continue;
                }
                l.on_success();
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    });
    let work = futures::future::join_all(work);
    assert!(tokio::time::timeout(Duration::from_secs(secs), work).await.is_err());
    let taken = taken.lock().unwrap().iter().filter(|at| **at - begun > half).count();
    let refused = *refused.lock().unwrap();
    (taken, refused)
}

#[tokio::test(start_paused = true)]
async fn the_rate_stays_just_below_a_pace_it_has_run_into() {
    // The provider takes 3 a second, the settings allow 6: running into it every few seconds
    // would cost a pause each time.
    let limits = Limits { max_rps: 6.0, ..Limits::default() };
    let (taken, refused) = taken_and_refused(limits, 3, 25, 1200).await;
    assert!(taken > 1500, "{taken} of the 1800 starts there were in 10 minutes");
    assert!(refused < 40, "{refused} refused");
}

#[tokio::test(start_paused = true)]
async fn the_rate_climbs_past_the_setting_while_requests_wait_and_none_is_refused() {
    let held = Limits { max_rps: 2.0, ..Limits::default() };
    let (taken, _) = taken_and_refused(held.clone(), 4, 30, 600).await;
    assert!((590..=601).contains(&taken), "without `climb_rps` the setting is the most: {taken}");
    let (taken, refused) = taken_and_refused(Limits { climb_rps: 8.0, ..held.clone() }, 4, 30, 1800).await;
    assert!(taken > 3000, "{taken} of the 3600 starts there were in 15 minutes");
    assert!(refused < 60, "{refused} refused");

    // Nobody waits: accepted starts say nothing about a higher rate.
    let l = Limiter::new("p", Limits { climb_rps: 8.0, ..held }).unwrap();
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_secs(20)).await;
        drop(l.acquire(Lane::Bulk, 0).await);
        l.on_success();
    }
    assert_eq!((l.snapshot().rps, l.snapshot().max_rps), (2.0, 2.0));
}

#[tokio::test(start_paused = true)]
async fn the_rate_never_drops_below_the_floor() {
    let l = Limiter::new("p", Limits { min_rps: 1.0, ..limits(10, 4.0) }).unwrap();
    let mut rates = Vec::new();
    for _ in 0..12 {
        l.on_rate_limited(Some(Duration::ZERO));
        rates.push(l.snapshot().rps);
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(rates.windows(2).all(|w| w[1] <= w[0]) && rates.iter().all(|r| *r >= 1.0), "{rates:?}");
    assert_eq!(rates.last(), Some(&1.0));
}
