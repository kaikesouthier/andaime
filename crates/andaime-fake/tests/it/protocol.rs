//! The protocol: streamed and whole answers, tool calls in pieces, the models list, the key,
//! the bounds, the stats and replacing the script.

use crate::common::*;
use andaime_core::{FinishReason, StreamEvent};
use andaime_fake::{FakeOptions, FakeServer, Fault, FaultKind, Outcome, Reply, Rule, Script, StreamShape, TEST_KEY};
use andaime_provider::{OpenAiClient, OpenAiConfig, ProviderError, Secret};
use futures::StreamExt;
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const TEXT: &str = "Hello from the fake provider, in pieces – with ünïcode.";

#[tokio::test]
async fn a_text_answer_streams_in_pieces_and_ends_with_usage_and_finish() {
    let mut script = Script { rules: vec![Rule::new("hello").reply(Reply::text(TEXT))], ..Script::default() };
    script.stream.chunk_chars = 8;
    let fake = fake(script).await;
    let items = events(&client(&fake), request("Say hello.")).await.unwrap();
    assert_eq!(text_of(&items), TEXT);
    let pieces = items.iter().filter(|e| matches!(e, Ok(StreamEvent::TextDelta { .. }))).count();
    assert_eq!(pieces, TEXT.chars().count().div_ceil(8));
    let [.., Ok(StreamEvent::Usage { usage }), Ok(StreamEvent::Finish { reason })] = items.as_slice() else {
        panic!("{items:?}")
    };
    assert_eq!(*reason, FinishReason::Stop);
    assert_eq!(usage.output_tokens, u64::try_from(TEXT.chars().count().div_ceil(4)).unwrap());
    assert!(usage.input_tokens > 20, "{usage:?}");
}

#[tokio::test]
async fn tool_calls_arrive_split_across_chunks_and_assemble() {
    let write = json!({"path": "store.py", "content": "class Store:\n    pass\n"});
    let read = json!({"path": "README.md"});
    let reply = Reply {
        reasoning: Some("Write the store, then read the readme.".into()),
        ..Reply::text("Writing it.").and_call("write", write.clone()).and_call("read", read.clone())
    };
    let mut script = Script { rules: vec![Rule::new("calls").reply(reply)], ..Script::default() };
    script.stream = StreamShape { chunk_chars: 5, ..StreamShape::default() };
    let fake = fake(script).await;
    let items = events(&client(&fake), request("Build it.")).await.unwrap();
    let starts: Vec<(u32, String)> = items
        .iter()
        .filter_map(|e| match e {
            Ok(StreamEvent::ToolCallStart { index, name, .. }) => Some((*index, name.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(starts, [(0, "write".to_owned()), (1, "read".to_owned())]);
    let pieces = items.iter().filter(|e| matches!(e, Ok(StreamEvent::ToolCallArgsDelta { index: 0, .. }))).count();
    assert!(pieces > 5, "the arguments come in many pieces: {pieces}");
    assert!(items.iter().any(|e| matches!(e, Ok(StreamEvent::ReasoningDelta { .. }))));
    assert_eq!(items.last(), Some(&Ok(StreamEvent::Finish { reason: FinishReason::ToolCalls })));

    let reply = turn(&client(&fake), request("Build it.")).await.unwrap();
    assert_eq!(reply.text, "Writing it.");
    assert_eq!(reply.reasoning, "Write the store, then read the readme.");
    let calls: Vec<(String, Value)> =
        reply.calls.iter().map(|c| (c.name.clone(), serde_json::from_str(&c.arguments).unwrap())).collect();
    assert_eq!(calls, [("write".to_owned(), write), ("read".to_owned(), read)]);
    assert!(reply.calls[0].id != reply.calls[1].id);
}

#[tokio::test]
async fn a_request_without_streaming_gets_one_completion_object() {
    let fake = answering(Reply::text("Thinking done.").and_call("read", json!({"path": "a.py"})), None).await;
    let body = json!({"model": "fake-large", "messages": [{"role": "user", "content": "Read a.py"}], "stream": false});
    let response = reqwest::Client::new()
        .post(format!("{}/chat/completions", fake.base_url()))
        .bearer_auth(TEST_KEY)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/json");
    let v: Value = response.json().await.unwrap();
    assert_eq!(v["object"], "chat.completion");
    assert_eq!(v["model"], "fake-large");
    let message = &v["choices"][0]["message"];
    assert_eq!(message["content"], "Thinking done.");
    assert_eq!(message["tool_calls"][0]["function"]["name"], "read");
    assert_eq!(message["tool_calls"][0]["function"]["arguments"], r#"{"path":"a.py"}"#);
    assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
    assert!(v["usage"]["prompt_tokens"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn the_models_are_listed() {
    let script = Script { models: vec!["fake-large".into(), "fake-small".into()], ..Script::default() };
    let fake = fake(script).await;
    let v: Value = reqwest::Client::new()
        .get(format!("{}/models", fake.base_url()))
        .bearer_auth(TEST_KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["object"], "list");
    let ids: Vec<&str> = v["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["fake-large", "fake-small"]);

    let mut other = request("hi");
    other.model = "gpt-imaginary".into();
    let e = start_error(&client(&fake), other).await;
    assert_eq!(e.status(), Some(404));
    assert!(e.to_string().contains("gpt-imaginary") && !e.is_retryable(), "{e}");
    assert_eq!(fake.stats().count(Outcome::UnknownModel), 1);
}

#[tokio::test]
async fn a_wrong_or_missing_key_gets_a_401_and_no_answer() {
    let fake = answering(Reply::text("secret answer"), None).await;
    let wrong = OpenAiClient::new(OpenAiConfig {
        api_key: Some(Secret::new("sk-wrong-key-0000")),
        ..OpenAiConfig::new("fake", fake.base_url())
    })
    .unwrap();
    let e = start_error(&wrong, request("hi")).await;
    assert_eq!(e.status(), Some(401));
    assert!(!e.is_retryable() && e.to_string().contains("Incorrect API key"), "{e}");
    let http = reqwest::Client::new();
    for path in ["/models", "/chat/completions"] {
        let url = format!("{}{path}", fake.base_url());
        let status = if path == "/models" { http.get(url) } else { http.post(url) }.send().await.unwrap().status();
        assert_eq!(status, 401, "{path}");
    }
    let stats = http.get(format!("http://{}/fake/stats", fake.addr())).bearer_auth("nope").send().await.unwrap();
    assert_eq!(stats.status(), 401);
    assert_eq!(fake.stats().count(Outcome::Unauthorized), 2);
    assert_eq!(fake.stats().count(Outcome::Ok), 0);
}

#[tokio::test]
async fn bad_requests_are_400s() {
    let fake = answering(Reply::text("x"), None).await;
    let http = reqwest::Client::new();
    for body in [json!({"messages": [{"role": "user", "content": "x"}]}), json!({"model": "m", "messages": []})] {
        let response = http
            .post(format!("{}/chat/completions", fake.base_url()))
            .bearer_auth(TEST_KEY)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        let v: Value = response.json().await.unwrap();
        assert_eq!(v["error"]["type"], "invalid_request_error");
    }
    let unknown = http.get(format!("http://{}/v2/everything", fake.addr())).send().await.unwrap();
    assert_eq!(unknown.status(), 404);
    assert_eq!(fake.stats().count(Outcome::BadRequest), 2);
}

#[tokio::test]
async fn a_body_over_the_limit_is_a_413() {
    let options = FakeOptions { max_request_bytes: 2048, ..FakeOptions::default() };
    let (_, fake) = FakeServer::start_with(Script::default(), options).await.unwrap();
    let e = start_error(&client(&fake), request(&"x".repeat(4096))).await;
    assert_eq!(e.status(), Some(413));
    assert!(!e.is_retryable());
    assert_eq!(fake.stats().count(Outcome::TooLarge), 1);
    assert!(events(&client(&fake), request("short")).await.is_ok());
}

#[tokio::test]
async fn streams_past_the_bound_get_a_429_until_one_ends() {
    let slow = Fault { delay_ms: Some(1500), ..Fault::new(FaultKind::SlowFirstToken) };
    let mut rule = Rule::new("slow").reply(Reply::text("finally"));
    rule.user = Some("slow".into());
    let script = Script {
        rules: vec![rule.fault(slow.on([1])), Rule::new("fast").reply(Reply::text("quick"))],
        ..Script::default()
    };
    let options = FakeOptions { max_streams: 1, ..FakeOptions::default() };
    let (_, fake) = FakeServer::start_with(script, options).await.unwrap();
    let client = client(&fake);
    // The headers come at once; the first token waits.
    let first = within(open(&client, request("slow one"))).await.unwrap();
    assert_eq!(fake.stats().in_flight, 1);
    let e = start_error(&client, request("another")).await;
    assert_eq!(e.status(), Some(429));
    assert!(e.is_rate_limited() && e.to_string().contains("concurrency_limit_exceeded"), "{e}");
    assert_eq!(e.retry_after(), Some(Duration::from_secs(1)));
    let items: Vec<_> = within(first.collect()).await;
    assert_eq!(text_of(&items), "finally");
    // The finished stream no longer counts, even before its connection is put away.
    let items = events(&client, request("another")).await.unwrap();
    assert_eq!(text_of(&items), "quick");
    assert_eq!(fake.stats().count(Outcome::Busy), 1);
}

#[tokio::test]
async fn stats_count_requests_by_outcome_rule_and_fault() {
    let mut rule = Rule::new("main").reply(Reply::text("ok"));
    rule.faults.push(Fault::new(FaultKind::Lazy).on([2]));
    rule.user = Some("please".into());
    let script =
        Script { faults: vec![Fault::new(FaultKind::RateLimit).on([3])], rules: vec![rule], ..Script::default() };
    let fake = fake(script).await;
    let client = client(&fake);
    for user in ["please", "please", "please", "other"] {
        if let Ok(stream) = within(open(&client, request(user))).await {
            let _: Vec<_> = within(stream.collect()).await;
        }
    }
    let stats: andaime_fake::Stats = reqwest::Client::new()
        .get(format!("http://{}/fake/stats", fake.addr()))
        .bearer_auth(TEST_KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stats, fake.stats());
    assert_eq!(stats.requests, 4);
    assert_eq!(outcomes(&fake), [Outcome::Ok, Outcome::Lazy, Outcome::RateLimited, Outcome::Fallback]);
    assert_eq!(stats.count(Outcome::Ok), 1);
    assert_eq!(stats.faults.get(&FaultKind::Lazy), Some(&1));
    assert_eq!(stats.rules.get("main"), Some(&3));
    assert_eq!(stats.rules.get(""), Some(&1), "the fallback");
    assert_eq!(stats.recent[2].rule.as_deref(), Some("main"));
    assert_eq!(stats.in_flight, 0);
}

#[tokio::test]
async fn the_script_can_be_replaced_while_running() {
    let fake = answering(Reply::text("before"), None).await;
    assert_eq!(text_of(&events(&client(&fake), request("x")).await.unwrap()), "before");
    let http = reqwest::Client::new();
    let url = format!("http://{}/fake/script", fake.addr());
    let toml = "[[rule]]\nname = \"after\"\n[[rule.reply]]\ntext = \"after\"\n";
    let response = http.post(&url).bearer_auth(TEST_KEY).body(toml).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap(), json!({"ok": true, "rules": 1, "faults": 0}));
    assert_eq!(text_of(&events(&client(&fake), request("x")).await.unwrap()), "after");

    // An invalid script is refused with where the problem is, and the old one stays.
    let bad = "[[rule]]\nname = \"r\"\nuser_regex = '('\n[[rule.reply]]\ntext = \"x\"\n";
    let response = http.post(&url).bearer_auth(TEST_KEY).body(bad).send().await.unwrap();
    assert_eq!(response.status(), 400);
    let message = response.json::<Value>().await.unwrap()["error"]["message"].as_str().unwrap().to_owned();
    assert!(message.starts_with("rule[0] \"r\".user_regex:"), "{message}");
    let json = json!({"rule": [{"name": "json", "reply": [{"text": "from json"}]}]});
    let response = http.post(&url).bearer_auth(TEST_KEY).json(&json).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(text_of(&events(&client(&fake), request("x")).await.unwrap()), "from json");
    assert_eq!(http.post(&url).body(toml).send().await.unwrap().status(), 401);

    fake.set_script(&Script { rules: vec![Rule::new("code").reply(Reply::text("from code"))], ..Script::default() })
        .unwrap();
    assert_eq!(text_of(&events(&client(&fake), request("x")).await.unwrap()), "from code");
    assert!(fake.set_script(&Script { rules: vec![Rule::new("empty")], ..Script::default() }).is_err());
}

#[tokio::test]
async fn shutting_down_cuts_open_streams() {
    let slow = Fault { delay_ms: Some(30_000), ..Fault::new(FaultKind::SlowFirstToken) };
    let fake = answering(Reply::text("never"), Some(slow)).await;
    let client = client(&fake);
    let mut stream = within(open(&client, request("x"))).await.unwrap();
    within(fake.shutdown()).await;
    let next = within(stream.next()).await.unwrap();
    assert!(matches!(next, Err(ProviderError::Transport(_))), "{next:?}");
}

/// Opens a completion with a fresh cancellation token.
async fn open(
    client: &OpenAiClient,
    req: andaime_core::ChatRequest,
) -> Result<andaime_provider::EventStream, ProviderError> {
    andaime_provider::Provider::stream(client, req, CancellationToken::new()).await
}
