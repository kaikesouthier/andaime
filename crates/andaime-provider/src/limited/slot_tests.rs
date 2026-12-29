//! Only a request that can go out holds a slot.

use super::*;
use crate::Provider;
use crate::limited::LimitedProvider;
use crate::limited::testkit::{OneSlot, SlotLog};
use crate::limited::tests::{Scripted, between, fast, limiter, ok_turn, req, status};
use crate::limiter::{Lane, Limits};
use andaime_core::{ChatRequest, StreamEvent};
use async_trait::async_trait;
use futures::StreamExt;
use tokio::time::Instant;

/// A wrapper that keeps the default slot handling, like a provider wrapped for budgeting.
struct Wrapper(Arc<dyn Provider>);

#[async_trait]
impl Provider for Wrapper {
    fn id(&self) -> &str {
        self.0.id()
    }

    async fn stream(&self, req: ChatRequest, cancel: CancellationToken) -> Result<EventStream, ProviderError> {
        self.0.stream(req, cancel).await
    }
}

#[tokio::test(start_paused = true)]
async fn a_slot_is_held_from_before_the_start_until_the_stream_ends() {
    let limiter = limiter(Limits { max_concurrency: 4, max_rps: 1.0, ..Limits::default() });
    drop(limiter.acquire(Lane::Bulk, 0).await); // the next start waits one second
    let inner = Scripted::new(vec![Ok(ok_turn())]);
    let p = LimitedProvider::new(inner, limiter, Lane::Bulk, 1);
    let log = SlotLog::default();
    let mut call = Box::pin(p.stream_with_slot(req(), CancellationToken::new(), Some(log.source())));
    assert!(tokio::time::timeout(Duration::from_millis(1), call.as_mut()).await.is_err());
    assert_eq!(log.counts(), (1, 1, 0), "the slot comes first, then the wait for the start");
    let mut stream = call.await.unwrap();
    assert_eq!(log.counts(), (1, 1, 0), "one slot for the attempt");
    assert!(matches!(stream.next().await, Some(Ok(StreamEvent::TextDelta { .. }))));
    assert_eq!(log.counts(), (1, 1, 0), "the slot is held while the response streams");
    assert!(matches!(stream.next().await, Some(Ok(StreamEvent::Usage { .. }))));
    assert_eq!(log.counts(), (1, 1, 0));
    assert!(matches!(stream.next().await, Some(Ok(StreamEvent::Finish { .. }))));
    assert_eq!(log.counts(), (1, 1, 0), "held at Finish until the stream ends");
    assert!(stream.next().await.is_none());
    assert_eq!(log.counts(), (0, 1, 1), "the slot is released when the stream ends");
}

#[tokio::test(start_paused = true)]
async fn a_slot_is_released_during_backoff_and_retaken_for_the_retry() {
    let inner = Scripted::new(vec![Err(status(503, None)), Ok(ok_turn())]);
    let p = LimitedProvider::new(inner, limiter(fast()), Lane::Bulk, 2);
    let log = SlotLog::default();
    let mut call = Box::pin(p.stream_with_slot(req(), CancellationToken::new(), Some(log.source())));
    assert!(tokio::time::timeout(Duration::from_millis(1), call.as_mut()).await.is_err());
    assert_eq!(log.counts(), (0, 1, 1), "the failed attempt's slot is released while backing off");
    let mut stream = call.await.unwrap();
    assert_eq!(log.counts(), (1, 2, 1));
    while stream.next().await.is_some() {}
    assert_eq!(log.counts(), (0, 2, 2));
}

#[tokio::test(start_paused = true)]
async fn a_wrapper_hands_the_slot_to_its_limited_provider_to_release_while_backing_off() {
    let inner = Scripted::new(vec![Err(status(503, None)), Ok(ok_turn())]);
    let limited: Arc<dyn Provider> = Arc::new(LimitedProvider::new(inner, limiter(fast()), Lane::Bulk, 2));
    let wrapped = Wrapper(limited);
    let log = SlotLog::default();
    let mut call = Box::pin(wrapped.stream_with_slot(req(), CancellationToken::new(), Some(log.source())));
    assert!(tokio::time::timeout(Duration::from_millis(1), call.as_mut()).await.is_err());
    assert_eq!(log.counts(), (0, 1, 1), "the nested provider gives the slot back while it backs off");
    let mut stream = call.await.unwrap();
    assert_eq!(log.counts(), (1, 2, 1));
    while stream.next().await.is_some() {}
    assert_eq!(log.counts(), (0, 2, 2));
}

#[tokio::test(start_paused = true)]
async fn a_request_waiting_for_a_slot_holds_no_permit_and_no_start_token() {
    let limiter = limiter(Limits { max_concurrency: 1, max_rps: 0.1, min_rps: 0.02, ..Limits::default() });
    let inner = Scripted::new(vec![Ok(ok_turn()), Ok(ok_turn())]);
    let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Control, 1);
    let slots = Arc::new(OneSlot::default());
    let source = Arc::clone(&slots) as Arc<dyn SlotSource>;
    let mut waiting = Box::pin(p.stream_with_slot(req(), CancellationToken::new(), Some(source)));
    assert!(tokio::time::timeout(Duration::from_secs(60), waiting.as_mut()).await.is_err());
    let s = limiter.snapshot();
    assert_eq!((s.in_use, s.requests, s.queued_control), (0, 0, 0), "nothing is taken from the account yet");
    // Another request, with a slot of its own, starts at once: the stream and the token are free.
    let asked = Instant::now();
    let mut other = p.stream(req(), CancellationToken::new()).await.unwrap();
    assert_eq!(asked.elapsed(), Duration::ZERO);
    while other.next().await.is_some() {}
    // The slot comes: the start is paced as usual, ten seconds after the other one.
    slots.free.cancel();
    let mut stream = waiting.await.unwrap();
    while stream.next().await.is_some() {}
    assert!(between(inner.gaps()[0], Duration::from_secs(10), Duration::from_millis(10_010)), "{:?}", inner.gaps());
    assert_eq!((slots.log.counts(), limiter.snapshot().in_use), ((0, 1, 1), 0), "everything came back");
}

#[tokio::test(start_paused = true)]
async fn a_request_cancelled_or_withdrawn_while_it_waits_gives_everything_back() {
    for (n, wait_for_slot) in [(0, true), (1, false), (2, false), (3, true), (4, false)] {
        let limiter = limiter(Limits { max_concurrency: 1, ..Limits::default() });
        let _held = limiter.acquire(Lane::Control, 0).await;
        let inner = Scripted::new(Vec::new());
        let p = LimitedProvider::new(inner.clone(), limiter.clone(), Lane::Bulk, 3);
        let slots = Arc::new(OneSlot::default());
        if !wait_for_slot {
            slots.free.cancel();
        }
        let cancel = CancellationToken::new();
        let source = Arc::clone(&slots) as Arc<dyn SlotSource>;
        let mut call = Box::pin(p.stream_with_slot(req(), cancel.clone(), Some(source)));
        assert!(tokio::time::timeout(Duration::from_secs(5), call.as_mut()).await.is_err());
        assert_eq!(limiter.snapshot().queued_bulk, u32::from(!wait_for_slot));
        match n {
            0 | 1 => {
                cancel.cancel();
                assert_eq!(call.await.err(), Some(ProviderError::Cancelled));
            }
            2 => {
                slots.withdrawn.cancel();
                assert_eq!(call.await.err(), Some(ProviderError::Cancelled));
            }
            _ => drop(call),
        }
        let s = limiter.snapshot();
        assert_eq!((s.in_use, s.queued_bulk, s.requests), (1, 0, 1), "case {n}: only the other holder is left");
        let (active, taken, released) = slots.log.counts();
        assert_eq!((active, taken), (0, released), "case {n}: the slot came back");
        assert_eq!(inner.calls(), 0);
    }
}
