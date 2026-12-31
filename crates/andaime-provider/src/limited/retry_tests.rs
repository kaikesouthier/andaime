//! What is tried again, how often, and after how long.

use super::tests::{Scripted, between, collect, fast, limiter, model_limited, ok_turn, req, status, usage};
use super::*;
use crate::limiter::{Limits, MAX_JITTER};
use tokio::time::Instant;

#[tokio::test(start_paused = true)]
async fn an_account_429_is_retried_right_after_its_retry_after() {
    let inner = Scripted::new(vec![Err(status(429, Some(Duration::from_secs(1)))), Ok(ok_turn())]);
    let limiter = limiter(Limits { max_rps: 10.0, ..Limits::default() });
    let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 3);
    let events = collect(&p).await.unwrap();
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(Result::is_ok));
    let gaps = inner.gaps();
    let one = Duration::from_secs(1);
    assert!(
        between(gaps[0], one, one + MAX_JITTER + Duration::from_millis(2)),
        "no backoff beyond Retry-After: {gaps:?}"
    );
    let s = limiter.snapshot();
    assert_eq!((s.rate_limited, s.requests, s.in_use), (1, 2, 0));
    assert_eq!(s.rps, 8.0, "the 429 cut the rate gently");
    assert_eq!(s.tokens_used, 42, "real usage, not the estimate");
}

#[tokio::test(start_paused = true)]
async fn a_429_as_the_first_event_counts_like_a_429_status() {
    let first = vec![Err(ProviderError::Api { status: Some(429), message: "busy".into() })];
    let inner = Scripted::new(vec![Ok(first), Ok(ok_turn())]);
    let limiter = limiter(Limits::default());
    let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 2);
    assert!(collect(&p).await.unwrap().iter().all(Result::is_ok));
    assert_eq!(inner.calls(), 2);
    assert_eq!(limiter.snapshot().rate_limited, 1);
}

#[tokio::test(start_paused = true)]
async fn a_model_limit_is_returned_at_once_for_the_caller_to_switch_models() {
    let inner = Scripted::new(vec![
        Err(model_limited(Duration::from_secs(20))),
        Err(model_limited(Duration::from_secs(20))),
        Ok(ok_turn()),
    ]);
    let limiter = limiter(Limits::default());
    let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 3);
    let started = tokio::time::Instant::now();
    assert!(collect(&p).await.unwrap_err().is_model_limited());
    assert_eq!(inner.calls(), 1, "no hidden retry before the caller can choose another model");
    assert_eq!(started.elapsed(), Duration::ZERO, "no 20 s wait when another route may answer");
    let s = limiter.snapshot();
    assert_eq!((s.rate_limited, s.rps, s.paused_ms), (0, 2.0, 0), "the account was not slowed down");
}

#[tokio::test(start_paused = true)]
async fn empty_replies_are_retried_at_most_twice() {
    let empty = || Ok(vec![Ok(usage(90, 10)), Err(ProviderError::EmptyReply)]);
    let inner = Scripted::new(vec![empty(), Ok(ok_turn())]);
    let limiter = limiter(fast());
    let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 5);
    assert!(collect(&p).await.unwrap().iter().all(Result::is_ok));
    assert_eq!(inner.calls(), 2);
    assert_eq!(limiter.snapshot().tokens_used, 100 + 42, "the empty reply's usage is booked");

    let inner = Scripted::new(vec![empty(), empty(), empty()]);
    let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 5);
    assert_eq!(collect(&p).await.unwrap_err(), ProviderError::EmptyReply);
    assert_eq!(inner.calls(), 1 + MAX_EMPTY_RETRIES as usize);
    assert_eq!(limiter.snapshot().rate_limited, 0);
}

#[tokio::test(start_paused = true)]
async fn each_retry_waits_for_a_permit_like_any_request() {
    let inner = Scripted::new(vec![Err(status(503, None)), Ok(ok_turn())]);
    let limiter = limiter(Limits { max_concurrency: 1, ..Limits::default() });
    let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 2);
    // Someone else takes the only slot while the first attempt backs off.
    let other = limiter.clone();
    let holder = tokio::spawn(async move {
        let permit = other.acquire(Lane::Control, 0).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        drop(permit);
    });
    let held_from = Instant::now();
    let mut stream = Box::pin(p.stream(req(), CancellationToken::new()));
    let first = tokio::time::timeout(Duration::from_secs(30), stream.as_mut()).await;
    assert!(first.is_err(), "the retry is still waiting for the slot");
    let events: Vec<_> = stream.await.unwrap().collect().await;
    assert!(events.iter().all(Result::is_ok));
    assert!(held_from.elapsed() >= Duration::from_secs(60), "{:?}", held_from.elapsed());
    assert_eq!((inner.calls(), limiter.snapshot().requests), (2, 3));
    holder.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn errors_that_are_not_retryable_are_returned_at_once() {
    for error in [
        status(401, None),
        status(400, None),
        ProviderError::Decode("x".into()),
        ProviderError::IdleTimeout(Duration::from_secs(1)),
    ] {
        let inner = Scripted::new(vec![Err(error.clone())]);
        let limiter = limiter(Limits::default());
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 5);
        assert_eq!(collect(&p).await.unwrap_err(), error);
        assert_eq!(inner.calls(), 1, "{error} is not retried");
        let s = limiter.snapshot();
        assert_eq!((s.rate_limited, s.in_use, s.tokens_used), (0, 0, 0), "{error}: reservation refunded");
    }
}

#[tokio::test(start_paused = true)]
async fn attempts_stop_at_max_attempts() {
    let inner = Scripted::new(vec![
        Err(status(500, None)),
        Err(ProviderError::Transport("reset".into())),
        Err(status(502, None)),
    ]);
    let p = LimitedProvider::new(inner.clone(), limiter(Limits::default()), Lane::Bulk, 3);
    assert_eq!(collect(&p).await.unwrap_err().status(), Some(502));
    assert_eq!(inner.calls(), 3);

    let inner = Scripted::new(vec![Err(status(429, None))]);
    let p = LimitedProvider::new(inner.clone(), limiter(Limits::default()), Lane::Bulk, 0);
    assert_eq!(collect(&p).await.unwrap_err().status(), Some(429));
    assert_eq!(inner.calls(), 1, "0 attempts means 1");
}

#[tokio::test(start_paused = true)]
async fn without_retry_after_failures_back_off_exponentially_with_a_low_cap() {
    let inner =
        Scripted::new(vec![Err(status(502, None)), Err(status(502, None)), Err(status(502, None)), Ok(ok_turn())]);
    let p = LimitedProvider::new(inner.clone(), limiter(fast()), Lane::Bulk, 4);
    collect(&p).await.unwrap();
    let gaps = inner.gaps();
    assert_eq!(gaps.len(), 3);
    for (i, gap) in gaps.iter().enumerate() {
        let ceiling = BACKOFF_BASE * (1 << i);
        assert!(between(*gap, ceiling / 2, ceiling + Duration::from_millis(2)), "gap {i}: {gap:?}");
    }
    for _ in 0..100 {
        assert!(between(backoff(1), BACKOFF_BASE / 2, BACKOFF_BASE));
        assert!(between(backoff(40), BACKOFF_CAP / 2, BACKOFF_CAP));
    }
}

#[tokio::test(start_paused = true)]
async fn a_retry_after_on_another_failure_is_waited_exactly() {
    let inner = Scripted::new(vec![Err(status(503, Some(Duration::from_secs(2)))), Ok(ok_turn())]);
    let limiter = limiter(fast());
    let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 2);
    collect(&p).await.unwrap();
    let two = Duration::from_secs(2);
    assert!(between(inner.gaps()[0], two, two + MAX_JITTER + Duration::from_millis(2)), "{:?}", inner.gaps());
    assert_eq!(limiter.snapshot().rate_limited, 0, "a 503 is not a rate limit");
}

#[tokio::test(start_paused = true)]
async fn a_retry_after_longer_than_the_limiter_pauses_is_returned_at_once() {
    let inner = Scripted::new(vec![Err(status(429, Some(Duration::from_secs(3600))))]);
    let limiter = limiter(Limits::default());
    let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 5);
    let start = Instant::now();
    assert_eq!(collect(&p).await.unwrap_err().retry_after(), Some(Duration::from_secs(3600)));
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(inner.calls(), 1);
    let s = limiter.snapshot();
    assert_eq!(s.rate_limited, 1, "the quota refusal is counted");
    assert_eq!((s.paused_ms, s.rps), (0, 2.0), "but the shared account limiter is not paused or cut");
}

/// Every fifth request was refused, and stood behind all others once more: it waited for sixteen minutes, not eight.
#[tokio::test(start_paused = true)]
async fn a_refused_request_does_not_wait_for_a_second_turn() {
    let full = ProviderError::Status {
        status: 429,
        message: "Temporarily limited to 1 request at a time (account_concurrency)".into(),
        retry_after: None,
    };
    let inner = Scripted::new(vec![Err(full), Ok(ok_turn())]);
    let limiter = limiter(Limits { max_concurrency: 1, max_rps: 100.0, ..Limits::default() });
    let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 4);
    let held = limiter.acquire(Lane::Bulk, 0).await;
    let mut asked = Box::pin(p.stream(req(), CancellationToken::new()));
    assert!(tokio::time::timeout(Duration::from_secs(1), asked.as_mut()).await.is_err());
    let others: Vec<_> = (0..3)
        .map(|_| {
            let limiter = limiter.clone();
            tokio::spawn(async move { drop(limiter.acquire(Lane::Bulk, 0).await) })
        })
        .collect();
    tokio::time::sleep(Duration::from_secs(1)).await;
    drop(held);
    let answer = asked.await.unwrap();
    assert_eq!(inner.calls(), 2, "it was refused once");
    assert_eq!(limiter.snapshot().queued_bulk, 3, "and those that came after it still wait");
    drop(answer);
    for other in others {
        other.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_concurrency_429_lowers_the_capacity_the_load_reports() {
    let inner = Scripted::new(vec![Err(ProviderError::Status {
        status: 429,
        message: "Temporarily limited to 1 request at a time (account_concurrency)".into(),
        retry_after: None,
    })]);
    let limiter = limiter(Limits { max_concurrency: 4, max_rps: 100.0, ..Limits::default() });
    let p = LimitedProvider::new(inner, limiter.clone(), Lane::Bulk, 1);
    assert_eq!(p.load().capacity, 4);
    let error = collect(&p).await.unwrap_err();
    assert!(error.is_concurrency_limited());
    assert_eq!(limiter.effective_concurrency(), 1);
    assert_eq!(p.load().capacity, 1, "route scoring sees the cap in force, not the configured one");
}

#[tokio::test(start_paused = true)]
async fn a_concurrency_429_after_output_settles_the_account_without_cutting_the_rate() {
    let inner = Scripted::new(vec![Ok(vec![
        Ok(StreamEvent::TextDelta { text: "par".into() }),
        Err(ProviderError::Api { status: Some(429), message: "1 request at a time".into() }),
    ])]);
    let limiter = limiter(Limits::default());
    let p = LimitedProvider::new(inner, limiter.clone(), Lane::Bulk, 5);
    let events = collect(&p).await.unwrap();
    assert!(matches!(events.last(), Some(Err(ProviderError::Api { .. }))));
    let s = limiter.snapshot();
    assert_eq!((s.rate_limited, s.rps, s.in_use), (1, 2.0, 0), "concurrency does not cut the start rate");
    assert!(s.paused_ms > 0, "a short settle pause");
    assert_eq!(limiter.effective_concurrency(), 1, "the mid-stream concurrency limit lowers the cap too");
}

#[tokio::test(start_paused = true)]
async fn an_error_after_the_first_output_is_passed_on_not_retried() {
    let script = vec![
        Ok(StreamEvent::TextDelta { text: "par".into() }),
        Err(ProviderError::Api { status: Some(429), message: "late".into() }),
    ];
    let inner = Scripted::new(vec![Ok(script)]);
    let limiter = limiter(Limits::default());
    let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 5);
    let events = collect(&p).await.unwrap();
    assert!(
        matches!(events.as_slice(), [Ok(StreamEvent::TextDelta { .. }), Err(ProviderError::Api { .. })]),
        "{events:?}"
    );
    assert_eq!(inner.calls(), 1);
    let s = limiter.snapshot();
    assert_eq!((s.rate_limited, s.in_use), (1, 0), "the mid-stream 429 pauses the account; no retry");
    assert_eq!(s.rps, 1.6, "the account rate is cut for a genuine rate limit");
}
