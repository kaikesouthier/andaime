//! Failures: HTTP statuses, broken streams, unreachable servers.

use crate::mock::*;
use andaime_core::{FinishReason, StreamEvent};
use andaime_provider::{OpenAiClient, OpenAiConfig, Provider, ProviderError, Secret};
use futures::StreamExt;
use serde_json::json;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

async fn first_error(reply: Reply) -> ProviderError {
    let mock = Mock::start(vec![reply]).await;
    expect_err(within(mock.client().stream(request(), CancellationToken::new())).await)
}

#[tokio::test]
async fn an_account_429_carries_its_retry_after() {
    let body = json!({"error": {"message": "Rate limit exceeded", "type": "requests", "code": "rate_limit_exceeded"}});
    let e = first_error(Reply::status(429, body.to_string()).header("retry-after", "1")).await;
    assert_eq!(
        e,
        ProviderError::Status {
            status: 429,
            message: "Rate limit exceeded (rate_limit_exceeded)".into(),
            retry_after: Some(Duration::from_secs(1))
        }
    );
    assert!(e.is_rate_limited() && e.is_retryable() && !e.is_model_limited());

    let e = first_error(Reply::status(429, "").header("retry-after-ms", "1500").header("retry-after", "9")).await;
    assert_eq!(e.retry_after(), Some(Duration::from_millis(1500)), "retry-after-ms wins");
}

#[tokio::test]
async fn a_model_limit_is_told_apart_from_the_account_rate() {
    let body = json!({"error": {
        "message": "This model's shared usage limit is temporarily reached. This is short-lived.",
        "code": "provider_usage_limit_exceeded"
    }});
    let e = first_error(Reply::status(429, body.to_string()).header("retry-after", "1")).await;
    assert!(e.is_model_limited() && e.is_retryable(), "{e:?}");
    assert!(!e.is_rate_limited(), "must not cut the account's rate");
    assert_eq!(e.status(), Some(429));
    assert_eq!(e.retry_after(), Some(Duration::from_secs(1)), "the wait the server names");

    let e = first_error(Reply::status(429, body.to_string())).await;
    assert_eq!(e.retry_after(), Some(Duration::from_secs(20)), "none named: the usual wait of a shared limit");
}

#[tokio::test]
async fn server_errors_are_retryable_and_client_errors_are_not() {
    let e = first_error(Reply::status(500, "upstream exploded")).await;
    assert_eq!(e.to_string(), "HTTP 500: upstream exploded");
    assert!(e.is_retryable() && !e.is_rate_limited());

    let e = first_error(Reply::status(503, "")).await;
    assert_eq!(e.to_string(), "HTTP 503: Service Unavailable");
    assert!(e.is_retryable());

    let e = first_error(Reply::status(529, "")).await;
    assert!(e.is_rate_limited(), "529 means overloaded");

    let body = json!({"error": {"message": "Invalid model", "type": "invalid_request_error"}});
    let e = first_error(Reply::status(400, body.to_string())).await;
    assert_eq!(e.to_string(), "HTTP 400: Invalid model");
    assert!(!e.is_retryable());
}

#[tokio::test]
async fn a_proxy_error_page_is_retryable_and_reduced_to_its_title() {
    let page = "<!DOCTYPE html><html><head><title>api.example.com | 502: Bad gateway</title></head>\
                <body><h1>Bad gateway</h1><p>Lots of markup.</p></body></html>";
    let e = first_error(Reply::status(502, page).header("content-type", "text/html")).await;
    assert_eq!(e.to_string(), "HTTP 502: api.example.com | 502: Bad gateway");
    assert!(e.is_retryable());
}

#[tokio::test]
async fn an_echoed_key_is_scrubbed_from_error_messages() {
    let body = json!({"error": {"message": format!("Incorrect API key provided: {KEY}.")}});
    let e = first_error(Reply::status(401, body.to_string())).await;
    assert!(!e.to_string().contains(KEY) && !format!("{e:?}").contains(KEY), "{e}");
    assert!(e.to_string().contains("<redacted>"), "{e}");
}

#[tokio::test]
async fn a_huge_error_body_is_cut() {
    let e = first_error(Reply::status(502, "x".repeat(1 << 20))).await;
    let ProviderError::Status { message, .. } = &e else { panic!("{e:?}") };
    assert!(message.chars().count() <= 501 && message.ends_with('…'), "{} chars", message.chars().count());
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let e = first_error(Reply::status(307, "").header("location", "http://127.0.0.1:9/elsewhere")).await;
    assert_eq!(e.status(), Some(307));
    assert!(!e.is_retryable());
}

#[tokio::test]
async fn malformed_json_mid_stream_is_a_decode_error_after_the_events_before_it() {
    let mock = Mock::start(vec![Reply::events(&[&content("a"), "{\"choices\": [", &content("b")], End::Close)]).await;
    let items = within(run(&mock.client())).await.unwrap();
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[0], Ok(text("a")));
    assert!(matches!(&items[1], Err(ProviderError::Decode(m)) if m.contains("{\"choices\": [")), "{items:?}");
    assert!(!items[1].as_ref().unwrap_err().is_retryable());
}

#[tokio::test]
async fn an_error_object_mid_stream_ends_the_stream() {
    let error = json!({"error": {"message": "overloaded", "code": 529}}).to_string();
    let mock = Mock::start(vec![Reply::events(&[&content("a"), &error], End::Stall)]).await;
    let items = within(run(&mock.client())).await.unwrap();
    assert_eq!(items, [Ok(text("a")), Err(ProviderError::Api { status: Some(529), message: "overloaded".into() })]);
}

#[tokio::test]
async fn the_end_of_the_body_without_a_finish_reason_is_incomplete() {
    let mock = Mock::start(vec![Reply::events(&[&content("half an ans")], End::Close)]).await;
    let items = within(run(&mock.client())).await.unwrap();
    assert_eq!(items, [Ok(text("half an ans")), Err(ProviderError::Incomplete)]);
}

#[tokio::test]
async fn a_stop_with_nothing_said_is_an_empty_reply() {
    let usage = json!({"choices": [], "usage": {"prompt_tokens": 50, "completion_tokens": 0}}).to_string();
    let mock =
        Mock::start(vec![Reply::events(&[&chunk(json!({"content": ""}), Some("stop")), &usage, "[DONE]"], End::Close)])
            .await;
    let items = within(run(&mock.client())).await.unwrap();
    assert!(matches!(items.as_slice(), [Ok(StreamEvent::Usage { .. }), Err(ProviderError::EmptyReply)]), "{items:?}");
}

#[tokio::test]
async fn a_cut_connection_before_the_finish_reason_is_a_transport_error() {
    let (end, cut) = End::abort();
    let mock = Mock::start(vec![Reply::events(&[&content("a")], end)]).await;
    let mut stream = within(mock.client().stream(request(), CancellationToken::new())).await.unwrap();
    assert_eq!(within(stream.next()).await, Some(Ok(text("a"))));
    cut.notify_one();
    let e = within(stream.next()).await.unwrap().unwrap_err();
    assert!(matches!(e, ProviderError::Transport(_)), "{e:?}");
    assert!(e.is_retryable());
    assert!(within(stream.next()).await.is_none());
}

#[tokio::test]
async fn a_cut_connection_after_the_finish_reason_keeps_the_answer() {
    let (end, cut) = End::abort();
    let mock = Mock::start(vec![Reply::events(&[&content("done"), &chunk(json!({}), Some("stop"))], end)]).await;
    let mut stream = within(mock.client().stream(request(), CancellationToken::new())).await.unwrap();
    assert_eq!(within(stream.next()).await, Some(Ok(text("done"))));
    // The finish reason has arrived; only the usage chunk and [DONE] would still come.
    cut.notify_one();
    assert_eq!(within(stream.next()).await, Some(Ok(finish(FinishReason::Stop))));
    assert!(within(stream.next()).await.is_none());
}

#[tokio::test]
async fn a_refused_connection_is_a_retryable_connect_error_never_billed() {
    // A port that was just free: nothing listens there.
    let addr = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let config =
        OpenAiConfig { api_key: Some(Secret::new(KEY)), ..OpenAiConfig::new("gone", format!("http://{addr}/v1")) };
    let client = OpenAiClient::new(config).unwrap();
    let e = expect_err(within(client.stream(request(), CancellationToken::new())).await);
    assert!(matches!(e, ProviderError::Connect(_)), "{e:?}");
    assert!(e.is_retryable());
    assert!(e.never_billed(), "nothing was sent");
    assert!(!e.to_string().contains(KEY));
}
