//! Every fault, as Andaime's client and the agent's classifier see it.

use crate::common::*;
use andaime_agent::{BadKind, PathRules, util::parse_arguments};
use andaime_core::{FinishReason, StreamEvent};
use andaime_fake::{Fault, FaultKind, Outcome, Reply, Rule, Script, StartLimit, StreamShape};
use andaime_provider::{Lane, LimitedProvider, Limiter, Limits, ProviderError};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn write_reply() -> Reply {
    Reply::text("Writing the store now; it is a small file with its tests.")
        .and_call("write", json!({"path": "store.py", "content": "class Store:\n    pass\n"}))
}

async fn with_fault(fault: Fault) -> andaime_fake::FakeHandle {
    answering(write_reply(), Some(fault)).await
}

#[tokio::test]
async fn a_rate_limit_is_a_429_with_retry_after_in_seconds() {
    let fake = with_fault(Fault { retry_after_secs: Some(2.0), ..Fault::new(FaultKind::RateLimit) }).await;
    let e = start_error(&client(&fake), request("x")).await;
    assert_eq!(e.status(), Some(429));
    assert!(e.is_rate_limited() && e.is_retryable() && !e.is_model_limited(), "{e:?}");
    assert_eq!(e.retry_after(), Some(Duration::from_secs(2)));
    assert!(e.to_string().contains("rate_limit_exceeded"), "{e}");
}

#[tokio::test]
async fn a_rate_limit_can_say_retry_after_as_an_http_date() {
    let fault = Fault { retry_after_secs: Some(3.0), retry_after_date: true, ..Fault::new(FaultKind::RateLimit) };
    let fake = with_fault(fault).await;
    let e = start_error(&client(&fake), request("x")).await;
    let wait = e.retry_after().unwrap();
    // A date has whole seconds: the wait left is between 2 and 3 seconds.
    assert!((Duration::from_secs(2)..=Duration::from_secs(3)).contains(&wait), "{wait:?}");
}

#[tokio::test]
async fn a_model_limit_is_its_own_kind_and_spares_the_account() {
    let fake = with_fault(Fault { retry_after_secs: Some(7.0), ..Fault::new(FaultKind::ModelLimit) }).await;
    let e = start_error(&client(&fake), request("x")).await;
    assert!(e.is_model_limited() && e.is_retryable(), "{e:?}");
    assert!(!e.is_rate_limited(), "the account's rate must not be cut");
    assert_eq!(e.retry_after(), Some(Duration::from_secs(7)), "the wait the provider named");
    assert_eq!(turn(&client(&fake), request("x")).await.unwrap_err().kind, BadKind::ModelLimited);
}

#[tokio::test]
async fn server_errors_are_retryable_and_a_proxy_page_is_reduced_to_its_title() {
    for (status, html, message) in [
        (500, false, "HTTP 500: The server had an error while processing your request. Sorry about that!"),
        (502, true, "HTTP 502: fake.andaime.test | 502: Bad gateway"),
        (503, false, "HTTP 503: The engine is currently overloaded, please try again later."),
    ] {
        let fake = with_fault(Fault { html, ..Fault::http(status) }).await;
        let e = start_error(&client(&fake), request("x")).await;
        assert_eq!(e.to_string(), message);
        assert!(e.is_retryable() && !e.is_rate_limited(), "{e:?}");
        assert_eq!(fake.stats().count(Outcome::HttpError), 1);
    }
}

#[tokio::test]
async fn an_empty_answer_is_an_empty_reply() {
    let fake = with_fault(Fault::new(FaultKind::Empty)).await;
    let items = events(&client(&fake), request("x")).await.unwrap();
    assert!(matches!(items.as_slice(), [Ok(StreamEvent::Usage { .. }), Err(ProviderError::EmptyReply)]), "{items:?}");
    assert_eq!(turn(&client(&fake), request("x")).await.unwrap_err().kind, BadKind::Empty);
}

#[tokio::test]
async fn a_dropped_stream_fails_after_some_output() {
    let mut script = Script {
        rules: vec![
            Rule::new("w")
                .reply(write_reply())
                .fault(Fault { after_chunks: Some(2), ..Fault::new(FaultKind::Drop) }.every(1)),
        ],
        ..Script::default()
    };
    script.stream.chunk_chars = 8;
    let fake = fake(script).await;
    let items = events(&client(&fake), request("x")).await.unwrap();
    assert_eq!(text_of(&items), "Writing the stor", "two chunks of eight characters");
    assert!(matches!(items.last(), Some(Err(ProviderError::Transport(_)))), "{items:?}");
    assert_eq!(turn(&client(&fake), request("x")).await.unwrap_err().kind, BadKind::Dropped);
    // Cut before any output: the stream fails with nothing said.
    let fake = with_fault(Fault { after_chunks: Some(0), ..Fault::new(FaultKind::Drop) }).await;
    let items = events(&client(&fake), request("x")).await.unwrap();
    assert!(matches!(items.as_slice(), [Err(ProviderError::Transport(_))]), "{items:?}");
}

#[tokio::test]
async fn a_lazy_answer_is_text_without_a_tool_call() {
    let fake = with_fault(Fault { text: Some("Shall I start now?".into()), ..Fault::new(FaultKind::Lazy) }).await;
    let bad = turn(&client(&fake), request("x")).await.unwrap_err();
    assert_eq!(bad.kind, BadKind::Lazy);
    let items = events(&client(&fake), request("x")).await.unwrap();
    assert_eq!(text_of(&items), "Shall I start now?");
    assert_eq!(items.last(), Some(&Ok(StreamEvent::Finish { reason: FinishReason::Stop })));
}

#[tokio::test]
async fn an_invented_absolute_path_is_refused_by_the_agent_rules() {
    let fake = with_fault(Fault::new(FaultKind::AbsolutePath)).await;
    let reply = turn(&client(&fake), request("x")).await.unwrap();
    let args: serde_json::Value = serde_json::from_str(&reply.calls[0].arguments).unwrap();
    assert_eq!(args["path"], "/home/user/project/store.py");
    let rules = PathRules::new(Some("/var/lib/andaime-worker/work/linkshort/builder-01".into()), &[]).unwrap();
    let refusal = rules.check("write", &args).unwrap_err();
    assert!(refusal.contains("outside your workspace"), "{refusal}");
    assert_eq!(fake.stats().count(Outcome::AbsolutePath), 1);
}

#[tokio::test]
async fn malformed_tool_call_json_does_not_parse() {
    let fake = with_fault(Fault::new(FaultKind::MalformedArgs)).await;
    let reply = turn(&client(&fake), request("x")).await.unwrap();
    let error = parse_arguments("write", &reply.calls[0].arguments).unwrap_err();
    assert!(!error.is_empty());
}

#[tokio::test]
async fn length_and_content_filter_finishes() {
    let fake = with_fault(Fault::new(FaultKind::Length)).await;
    let items = events(&client(&fake), request("x")).await.unwrap();
    assert_eq!(items.last(), Some(&Ok(StreamEvent::Finish { reason: FinishReason::Length })));
    assert_eq!(turn(&client(&fake), request("x")).await.unwrap_err().kind, BadKind::Truncated);

    let fake = with_fault(Fault::new(FaultKind::ContentFilter)).await;
    let items = events(&client(&fake), request("x")).await.unwrap();
    assert_eq!(items.last(), Some(&Ok(StreamEvent::Finish { reason: FinishReason::ContentFilter })));
    assert_eq!(turn(&client(&fake), request("x")).await.unwrap_err().kind, BadKind::Filtered);

    // The request's own max_tokens cuts a long answer too.
    let fake = answering(Reply::text("word ".repeat(200)), None).await;
    let mut req = request("x");
    req.max_tokens = Some(10);
    let items = events(&client(&fake), req).await.unwrap();
    assert_eq!(text_of(&items).len(), 40);
    assert_eq!(items.last(), Some(&Ok(StreamEvent::Finish { reason: FinishReason::Length })));
}

#[tokio::test]
async fn a_slow_first_token_delays_the_answer_and_trips_a_short_idle_timeout() {
    let fake = with_fault(Fault { delay_ms: Some(400), ..Fault::new(FaultKind::SlowFirstToken) }).await;
    let started = Instant::now();
    let reply = turn(&client(&fake), request("x")).await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(400), "{:?}", started.elapsed());
    assert_eq!(reply.calls[0].name, "write");

    let fake = with_fault(Fault { delay_ms: Some(20_000), ..Fault::new(FaultKind::SlowFirstToken) }).await;
    let impatient = andaime_provider::OpenAiClient::new(andaime_provider::OpenAiConfig {
        idle_timeout: Duration::from_millis(200),
        ..config(&fake)
    })
    .unwrap();
    let items = events(&impatient, request("x")).await.unwrap();
    assert!(matches!(items.as_slice(), [Err(ProviderError::IdleTimeout(_))]), "{items:?}");
}

#[tokio::test]
async fn a_token_rate_paces_the_answer() {
    // 200 characters is 50 tokens; at 100 tokens a second the last piece is due after
    // (50 - 1) / 100 s.
    let mut script = Script {
        rules: vec![
            Rule::new("slow")
                .reply(Reply::text("abcd".repeat(50)))
                .fault(Fault { tokens_per_sec: Some(100.0), ..Fault::new(FaultKind::TokenRate) }.every(1)),
        ],
        ..Script::default()
    };
    script.stream = StreamShape { chunk_chars: 4, ..StreamShape::default() };
    let fake = fake(script).await;
    let started = Instant::now();
    let items = events(&client(&fake), request("x")).await.unwrap();
    assert_eq!(text_of(&items).len(), 200);
    assert!(started.elapsed() >= Duration::from_millis(490), "{:?}", started.elapsed());
}

#[tokio::test]
async fn the_start_limit_refuses_a_burst_as_driftwood_does() {
    let script = Script {
        start_limit: Some(StartLimit { per_sec: 0.5, burst: 1, retry_after_secs: None }),
        rules: vec![Rule::new("w").reply(write_reply())],
        ..Script::default()
    };
    let fake = fake(script).await;
    let client = client(&fake);
    let burst = futures::future::join_all((0..4).map(|_| turn(&client, request("x")))).await;
    let ok = burst.iter().filter(|r| r.is_ok()).count();
    assert_eq!(ok, 1, "{burst:?}");
    assert_eq!(fake.stats().count(Outcome::StartLimited), 3);
    let e = start_error(&client, request("x")).await;
    assert!(e.is_rate_limited(), "{e:?}");
    assert_eq!(e.retry_after(), Some(Duration::from_secs(2)), "the next start is 2 s away at 0.5 a second");
}

#[tokio::test]
async fn the_limited_provider_waits_out_the_retry_after_then_succeeds() {
    let script = Script {
        faults: vec![Fault { retry_after_secs: Some(0.3), ..Fault::new(FaultKind::RateLimit) }.on([1])],
        rules: vec![Rule::new("w").reply(write_reply())],
        ..Script::default()
    };
    let fake = fake(script).await;
    let limiter = Limiter::new("fake-account", Limits::default()).unwrap();
    let provider = LimitedProvider::new(Arc::new(client(&fake)), Arc::clone(&limiter), Lane::Bulk, 3);
    let started = Instant::now();
    let reply = turn(&provider, request("x")).await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(300), "waited {:?}", started.elapsed());
    assert_eq!(reply.calls[0].name, "write");
    assert_eq!(outcomes(&fake), [Outcome::RateLimited, Outcome::Ok]);
    assert_eq!(limiter.snapshot().rate_limited, 1);
}
