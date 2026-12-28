//! Shared helpers: a client for a fake, requests, and reading answers.

use andaime_agent::{Bad, Reply as AgentReply, classify, classify_start, collect};
use andaime_core::{ChatMessage, ChatRequest, StreamEvent, ToolChoice, ToolSpec};
use andaime_fake::{FakeHandle, FakeServer, Outcome, Reply, Rule, Script};
use andaime_provider::{OpenAiClient, OpenAiConfig, Provider, ProviderError, Secret};
use futures::StreamExt;
use serde_json::json;
use std::future::Future;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Starts a fake on a free loopback port.
pub(crate) async fn fake(script: Script) -> FakeHandle {
    FakeServer::start(script).await.unwrap().1
}

/// A fake whose one rule answers `reply`, with `fault` on every request when given.
pub(crate) async fn answering(reply: Reply, fault: Option<andaime_fake::Fault>) -> FakeHandle {
    let mut rule = Rule::new("main").reply(reply);
    rule.faults.extend(fault.map(|f| f.every(1)));
    fake(Script { rules: vec![rule], ..Script::default() }).await
}

pub(crate) fn config(fake: &FakeHandle) -> OpenAiConfig {
    OpenAiConfig {
        api_key: Some(Secret::new(fake.key())),
        idle_timeout: Duration::from_secs(30),
        ..OpenAiConfig::new("fake", fake.base_url())
    }
}

pub(crate) fn client(fake: &FakeHandle) -> OpenAiClient {
    OpenAiClient::new(config(fake)).unwrap()
}

fn tool(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: format!("The {name} tool."),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    }
}

/// A builder's request: a system prompt, one user message, and the read and write tools.
pub(crate) fn request(user: &str) -> ChatRequest {
    ChatRequest {
        model: "fake-large".into(),
        system: "You are a builder on the linkshort project.".into(),
        messages: vec![ChatMessage::user_text(user)],
        tools: vec![tool("read"), tool("write")],
        max_tokens: Some(1024),
        temperature: None,
        tool_choice: ToolChoice::Auto,
    }
}

/// Every event of one completion, or the error that kept it from starting.
pub(crate) async fn events(
    provider: &dyn Provider,
    req: ChatRequest,
) -> Result<Vec<Result<StreamEvent, ProviderError>>, ProviderError> {
    let stream = within(provider.stream(req, CancellationToken::new())).await?;
    Ok(within(stream.collect()).await)
}

/// The error that kept a completion from starting.
pub(crate) async fn start_error(provider: &dyn Provider, req: ChatRequest) -> ProviderError {
    match within(provider.stream(req, CancellationToken::new())).await {
        Ok(_) => panic!("expected the request to fail"),
        Err(e) => e,
    }
}

/// The answer as an agent classifies it: a good turn, or why it is bad.
pub(crate) async fn turn(provider: &dyn Provider, req: ChatRequest) -> Result<AgentReply, Bad> {
    match within(provider.stream(req, CancellationToken::new())).await {
        Err(e) => Err(classify_start(&e)),
        Ok(stream) => classify(within(collect(stream, |_| {})).await),
    }
}

/// The text deltas joined.
pub(crate) fn text_of(events: &[Result<StreamEvent, ProviderError>]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            Ok(StreamEvent::TextDelta { text }) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Bounds a wait, so a broken test fails instead of hanging.
pub(crate) async fn within<F: Future>(f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(20), f).await.expect("the fake did not answer in 20 s")
}

/// The outcomes of the requests the fake has seen, oldest first.
pub(crate) fn outcomes(fake: &FakeHandle) -> Vec<Outcome> {
    fake.stats().recent.iter().map(|s| s.outcome).collect()
}
