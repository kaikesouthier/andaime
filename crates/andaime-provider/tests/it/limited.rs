//! The limited provider over the real client: retries go through the account's limiter.

use crate::mock::*;
use andaime_provider::{Lane, LimitedProvider, Limiter, Limits, Provider, ProviderError};
use futures::StreamExt;
use serde_json::json;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn limited(mock: &Mock, max_attempts: u32) -> (LimitedProvider, Arc<Limiter>) {
    let limiter = Limiter::new("account", Limits { max_rps: 50.0, ..Limits::default() }).unwrap();
    (LimitedProvider::new(Arc::new(mock.client()), Arc::clone(&limiter), Lane::Bulk, max_attempts), limiter)
}

#[tokio::test]
async fn a_429_is_retried_through_the_limiter_and_slows_the_account_down() {
    let body = json!({"error": {"message": "Rate limit exceeded", "code": "rate_limit_exceeded"}}).to_string();
    let mock =
        Mock::start(vec![Reply::status(429, body).header("retry-after-ms", "20"), Reply::sse([FIXTURE], End::Close)])
            .await;
    let (provider, limiter) = limited(&mock, 3);
    let events = ok_events(within(run(&provider)).await.unwrap());
    assert_eq!(events, fixture_events());
    assert_eq!(mock.requests().len(), 2);
    let s = limiter.snapshot();
    assert_eq!((s.rate_limited, s.requests, s.in_use), (1, 2, 0));
    assert_eq!(s.rps, 40.0, "cut by the default factor of 0.8");
    assert_eq!(s.tokens_used, 160, "booked from the usage chunk");
}

#[tokio::test]
async fn a_401_is_not_retried() {
    let mock = Mock::start(vec![Reply::status(401, "bad key"), Reply::sse([FIXTURE], End::Close)]).await;
    let (provider, limiter) = limited(&mock, 3);
    let e = within(run(&provider)).await.unwrap_err();
    assert_eq!(e.status(), Some(401));
    assert_eq!(mock.requests().len(), 1);
    assert_eq!(limiter.snapshot().in_use, 0);
}

#[tokio::test]
async fn an_empty_reply_is_asked_again() {
    let empty = chunk(json!({"content": ""}), Some("stop"));
    let mock =
        Mock::start(vec![Reply::events(&[&empty, "[DONE]"], End::Close), Reply::sse([FIXTURE], End::Close)]).await;
    let (provider, _) = limited(&mock, 3);
    assert_eq!(ok_events(within(run(&provider)).await.unwrap()), fixture_events());
    assert_eq!(mock.requests().len(), 2);
}

#[tokio::test]
async fn a_stream_that_fails_after_its_first_output_is_not_retried() {
    let (end, cut) = End::abort();
    let mock = Mock::start(vec![Reply::events(&[&content("a")], end), Reply::sse([FIXTURE], End::Close)]).await;
    let (provider, limiter) = limited(&mock, 3);
    let mut stream = within(provider.stream(request(), CancellationToken::new())).await.unwrap();
    assert_eq!(within(stream.next()).await, Some(Ok(text("a"))));
    assert_eq!(limiter.snapshot().in_use, 1);
    cut.notify_one();
    assert!(matches!(within(stream.next()).await, Some(Err(ProviderError::Transport(_)))));
    assert_eq!(limiter.snapshot().in_use, 0, "the permit went back at the error");
    assert!(within(stream.next()).await.is_none());
    assert_eq!(mock.requests().len(), 1);
}
