//! Idle timeouts, cancellation and dropping: every wait on the server ends.

use crate::mock::*;
use andaime_core::StreamEvent;
use andaime_provider::{Provider, ProviderError};
use futures::StreamExt;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[tokio::test(start_paused = true)]
async fn no_response_headers_within_the_idle_timeout() {
    let mock = Mock::start(vec![Reply::Hang]).await;
    // The connect timeout is far away, so whatever the clock skips, the idle timeout fires first.
    let client = mock.client_with(|c| {
        c.idle_timeout = Duration::from_secs(5);
        c.connect_timeout = Duration::from_secs(3600);
    });
    let start = Instant::now();
    let e = expect_err(client.stream(request(), CancellationToken::new()).await);
    assert_eq!(e, ProviderError::IdleTimeout(Duration::from_secs(5)));
    assert!(start.elapsed() >= Duration::from_secs(5), "{:?}", start.elapsed());
    assert!(!e.is_retryable(), "the server may still be generating");
}

#[tokio::test]
async fn no_data_within_the_idle_timeout_mid_stream() {
    let mock = Mock::start(vec![Reply::events(&[&content("partial")], End::Stall)]).await;
    let mut stream = within(mock.client().stream(request(), CancellationToken::new())).await.unwrap();
    assert_eq!(within(stream.next()).await.unwrap(), Ok(text("partial")));
    // The server now sends nothing: from here on, time passes only when everything waits.
    tokio::time::pause();
    let start = Instant::now();
    assert_eq!(stream.next().await, Some(Err(ProviderError::IdleTimeout(Duration::from_secs(30)))));
    assert!(start.elapsed() >= Duration::from_secs(30), "{:?}", start.elapsed());
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn an_answer_that_is_only_kept_alive_ends_and_one_that_has_not_begun_may_wait() {
    let mock =
        Mock::start(vec![Reply::events(&[&content("partial")], End::KeepAlive), Reply::events(&[], End::KeepAlive)])
            .await;
    let client = mock.client();
    let mut begun = within(client.stream(request(), CancellationToken::new())).await.unwrap();
    assert_eq!(within(begun.next()).await.unwrap(), Ok(text("partial")));
    let mut thinks = within(client.stream(request(), CancellationToken::new())).await.unwrap();
    // The comments are 10 seconds apart and the idle timeout is 30: it never fires by itself.
    tokio::time::pause();
    let start = Instant::now();
    assert_eq!(begun.next().await, Some(Err(ProviderError::IdleTimeout(Duration::from_secs(90)))));
    assert!((80..=100).contains(&start.elapsed().as_secs()), "{:?}", start.elapsed());
    assert!(begun.next().await.is_none());
    assert!(tokio::time::timeout(Duration::from_secs(600), thinks.next()).await.is_err());
}

#[tokio::test]
async fn cancelling_before_the_headers_returns_cancelled() {
    let mock = Mock::start(vec![Reply::Hang]).await;
    let client = Arc::new(mock.client());
    let cancel = CancellationToken::new();
    let call = tokio::spawn({
        let (client, cancel) = (Arc::clone(&client), cancel.clone());
        async move { client.stream(request(), cancel).await.err() }
    });
    mock.wait_for_requests(1).await;
    cancel.cancel();
    assert_eq!(within(call).await.unwrap(), Some(ProviderError::Cancelled));
}

#[tokio::test]
async fn cancelling_mid_stream_ends_it_and_closes_the_connection() {
    let first = [content("one"), content("two"), content("three")];
    let mock = Mock::start(vec![Reply::sse([first.map(|c| format!("data: {c}\n\n")).concat()], End::Stall)]).await;
    let cancel = CancellationToken::new();
    let mut stream = within(mock.client().stream(request(), cancel.clone())).await.unwrap();
    assert_eq!(within(stream.next()).await.unwrap(), Ok(text("one")));
    cancel.cancel();
    assert_eq!(stream.next().await, Some(Err(ProviderError::Cancelled)), "events already decoded are not handed out");
    assert!(stream.next().await.is_none());
    mock.wait_for_bodies_ended(1).await;
}

#[tokio::test]
async fn dropping_the_stream_closes_the_connection() {
    let mock = Mock::start(vec![Reply::events(&[&content("one")], End::Stall)]).await;
    let mut stream = within(mock.client().stream(request(), CancellationToken::new())).await.unwrap();
    assert!(matches!(within(stream.next()).await, Some(Ok(StreamEvent::TextDelta { .. }))));
    drop(stream);
    mock.wait_for_bodies_ended(1).await;
}
