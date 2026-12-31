//! Successful streams: what goes out, what comes back.

use crate::mock::*;
use andaime_core::{ChatMessage, FinishReason, ToolChoice, ToolSpec};
use andaime_provider::Provider;
use futures::StreamExt;
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn the_fixture_becomes_events_however_the_server_splits_it() {
    let cases = vec![
        ("one write", Reply::sse([FIXTURE], End::Close)),
        ("byte by byte", Reply::sse(pieces(FIXTURE, 1), End::Close)),
        ("7-byte pieces", Reply::sse(pieces(FIXTURE, 7), End::Close)),
        ("300-byte pieces", Reply::sse(pieces(FIXTURE, 300), End::Close)),
        ("CRLF line ends", Reply::sse([FIXTURE.replace('\n', "\r\n")], End::Close)),
        ("JSON content type", Reply::sse([FIXTURE], End::Close).header("content-type", "application/json")),
    ];
    let names: Vec<&str> = cases.iter().map(|(name, _)| *name).collect();
    let mock = Mock::start(cases.into_iter().map(|(_, reply)| reply).collect()).await;
    let client = mock.client();
    for name in names {
        let events = ok_events(within(run(&client)).await.unwrap());
        assert_eq!(events, fixture_events(), "{name}");
    }
}

#[tokio::test]
async fn the_request_carries_the_key_the_headers_and_an_openai_body() {
    let mock = Mock::start(vec![Reply::sse([FIXTURE], End::Close)]).await;
    within(run(&mock.client())).await.unwrap();
    let [seen] = mock.requests().try_into().unwrap();
    assert_eq!(seen.path, "/v1/chat/completions");
    assert_eq!(seen.header("authorization"), Some(format!("Bearer {KEY}").as_str()));
    assert_eq!(seen.header("content-type"), Some("application/json"));
    assert_eq!(seen.header("accept"), Some("text/event-stream"));
    assert!(seen.header("user-agent").is_some_and(|ua| ua.starts_with("andaime/")), "{:?}", seen.header("user-agent"));
    assert_eq!(
        seen.body,
        json!({
            "model": "test-model",
            "messages": [
                {"role": "system", "content": "You are terse."},
                {"role": "user", "content": "Read a.txt and b.txt."}
            ],
            "tools": [{"type": "function", "function": {
                "name": "read",
                "description": "Read a file.",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}
            }}],
            "max_tokens": 256,
            "temperature": 0.5,
            "stream": true,
            "stream_options": {"include_usage": true}
        })
    );
}

#[tokio::test]
async fn reasoning_pass_back_through_the_client_sends_every_assistant_turn_only_with_tools() {
    let mock = Mock::start(vec![Reply::sse([FIXTURE], End::Close), Reply::sse([FIXTURE], End::Close)]).await;
    let client = mock.client_with(|c| c.send_reasoning = true);
    let ask = |with_tools: bool| {
        let mut req = request();
        req.messages.extend([
            ChatMessage::Assistant {
                reasoning: Some("stored thought".into()),
                text: Some("answer".into()),
                tool_calls: Vec::new(),
            },
            ChatMessage::Assistant { reasoning: None, text: Some("another".into()), tool_calls: Vec::new() },
        ]);
        if !with_tools {
            req.tools.clear();
        }
        req
    };
    for with_tools in [true, false] {
        let stream = within(client.stream(ask(with_tools), CancellationToken::new())).await.unwrap();
        assert_eq!(ok_events(within(stream.collect::<Vec<_>>()).await), fixture_events());
    }
    let seen = mock.requests();
    let assistant_messages = |body: &serde_json::Value| {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "assistant")
            .cloned()
            .collect::<Vec<_>>()
    };
    let with_tools = assistant_messages(&seen[0].body);
    let reasoning: Vec<&serde_json::Value> = with_tools.iter().map(|m| &m["reasoning_content"]).collect();
    assert_eq!(reasoning, [&json!("stored thought"), &json!("")]);
    let without_tools = assistant_messages(&seen[1].body);
    assert!(without_tools.iter().all(|message| message.get("reasoning_content").is_none()), "{without_tools:?}");
}

#[tokio::test]
async fn without_a_key_no_authorization_is_sent() {
    let mock = Mock::start(vec![Reply::sse([FIXTURE], End::Close)]).await;
    let client = mock.client_with(|c| c.api_key = None);
    within(run(&client)).await.unwrap();
    assert_eq!(mock.requests()[0].header("authorization"), None);
}

#[tokio::test]
async fn finish_reasons_reach_the_caller() {
    let cases = [
        ("stop", FinishReason::Stop),
        ("length", FinishReason::Length),
        ("content_filter", FinishReason::ContentFilter),
        ("insufficient_system_resource", FinishReason::Other),
    ];
    let replies = cases
        .iter()
        .map(|(wire, _)| Reply::events(&[&content("x"), &chunk(json!({}), Some(wire)), "[DONE]"], End::Close));
    let mock = Mock::start(replies.collect()).await;
    let client = mock.client();
    for (wire, reason) in cases {
        let events = ok_events(within(run(&client)).await.unwrap());
        assert_eq!(events, [text("x"), finish(reason)], "{wire}");
    }
}

#[tokio::test]
async fn a_finish_reason_and_a_clean_close_are_enough_without_done() {
    let usage = json!({"choices": [], "usage": {"prompt_tokens": 5, "completion_tokens": 1}}).to_string();
    let mock =
        Mock::start(vec![Reply::events(&[&content("ok"), &chunk(json!({}), Some("stop")), &usage], End::Close)]).await;
    let events = ok_events(within(run(&mock.client())).await.unwrap());
    assert_eq!(events.last(), Some(&finish(FinishReason::Stop)));
    assert!(matches!(events[1], andaime_core::StreamEvent::Usage { .. }), "{events:?}");
}

#[tokio::test]
async fn the_stream_ends_at_done_even_if_the_server_keeps_the_connection_open() {
    let mock = Mock::start(vec![Reply::events(&[&content("x"), "[DONE]", &content("after done")], End::Stall)]).await;
    let events = ok_events(within(run(&mock.client())).await.unwrap());
    assert_eq!(
        events,
        [text("x"), finish(FinishReason::Stop)],
        "the reason is inferred, and nothing after [DONE] counts"
    );
}

#[tokio::test]
async fn a_stream_is_lazy_and_ends_after_finish() {
    let mock =
        Mock::start(vec![Reply::events(&[&content("a"), &content("b"), &chunk(json!({}), Some("stop"))], End::Close)])
            .await;
    let mut stream = within(mock.client().stream(request(), CancellationToken::new())).await.unwrap();
    assert_eq!(within(stream.next()).await.unwrap().unwrap(), text("a"));
    assert_eq!(within(stream.next()).await.unwrap().unwrap(), text("b"));
    assert_eq!(within(stream.next()).await.unwrap().unwrap(), finish(FinishReason::Stop));
    assert!(within(stream.next()).await.is_none());
    assert!(within(stream.next()).await.is_none(), "an ended stream stays ended");
}

#[tokio::test]
async fn a_named_choice_of_the_only_tool_is_sent_as_required() {
    let answer = || Reply::sse([FIXTURE], End::Close);
    let mock = Mock::start(vec![answer(), answer()]).await;
    let client = mock.client();
    let mut one = request();
    one.tool_choice = ToolChoice::Tool { name: "read".into() };
    let stream = within(client.stream(one, CancellationToken::new())).await.unwrap();
    assert_eq!(ok_events(within(stream.collect::<Vec<_>>()).await), fixture_events());
    let mut several = request();
    several.tools.push(ToolSpec {
        name: "write".into(),
        description: "Write a file.".into(),
        parameters: json!({"type": "object", "properties": {}}),
    });
    several.tool_choice = ToolChoice::Tool { name: "read".into() };
    let stream = within(client.stream(several, CancellationToken::new())).await.unwrap();
    assert_eq!(ok_events(within(stream.collect::<Vec<_>>()).await), fixture_events());
    let seen = mock.requests();
    assert_eq!(seen[0].body["tool_choice"], "required");
    assert_eq!(seen[1].body["tool_choice"], json!({"type": "function", "function": {"name": "read"}}));
}

#[tokio::test]
async fn a_thinking_model_that_refuses_a_forced_choice_gets_it_omitted_after_one_refusal() {
    let refusal = json!({"error": {
        "message": "Thinking mode does not support the tool_choice parameter.",
        "type": "invalid_request_error"
    }})
    .to_string();
    let answer = || Reply::sse([FIXTURE], End::Close);
    let mock = Mock::start(vec![
        Reply::status(400, refusal),
        answer(),
        answer(),
        answer(),
        Reply::status(400, json!({"error": {"message": "Invalid tool_choice: unknown function"}}).to_string()),
        answer(),
    ])
    .await;
    let client = mock.client();
    let ask = |model: &str| {
        let mut req = request();
        req.model = model.into();
        req.tool_choice = ToolChoice::Required;
        client.stream(req, CancellationToken::new())
    };

    // Refused once in thinking mode, then asked again without the choice.
    let stream = within(ask("thinker")).await.unwrap();
    assert_eq!(ok_events(within(stream.collect::<Vec<_>>()).await), fixture_events());
    // Remembered for this model.
    let stream = within(ask("thinker")).await.unwrap();
    assert_eq!(ok_events(within(stream.collect::<Vec<_>>()).await), fixture_events());
    // Another model still gets it...
    let stream = within(ask("plain")).await.unwrap();
    assert_eq!(ok_events(within(stream.collect::<Vec<_>>()).await), fixture_events());
    // ...and a 400 that does not name the thinking mode is not asked again.
    let error = expect_err(within(ask("plain")).await);
    assert_eq!(error.status(), Some(400), "{error}");
    assert_eq!(mock.requests().len(), 5, "only the thinking-mode refusal was retried");

    let seen = mock.requests();
    let choices: Vec<_> = seen.iter().map(|r| r.body.get("tool_choice").cloned()).collect();
    assert_eq!(
        choices,
        [Some(json!("required")), None, None, Some(json!("required")), Some(json!("required"))],
        "the retry leaves out only the choice"
    );
    assert_eq!(seen[1].body["tools"], seen[0].body["tools"]);
    assert_eq!(seen[1].body["model"], "thinker");
}

#[tokio::test]
async fn a_model_that_wants_the_limit_by_its_newer_name_gets_it_so() {
    let refusal = json!({"error": {"message": "Unsupported parameter: 'max_tokens' is not supported with this model. \
        Use 'max_completion_tokens' instead.", "type": "invalid_request_error", "param": "max_tokens",
        "code": "unsupported_parameter"}})
    .to_string();
    let answer = || Reply::sse([FIXTURE], End::Close);
    let mock = Mock::start(vec![
        Reply::status(400, refusal.clone()),
        answer(),
        answer(),
        answer(),
        Reply::status(400, refusal),
    ])
    .await;
    let client = mock.client();
    let ask = |model: &str, limit: Option<u32>| {
        let req = andaime_core::ChatRequest { model: model.into(), max_tokens: limit, ..request() };
        client.stream(req, CancellationToken::new())
    };
    for (model, limit) in [("newer", Some(256)), ("newer", Some(256)), ("older", Some(256))] {
        let stream = within(ask(model, limit)).await.unwrap();
        assert_eq!(ok_events(within(stream.collect::<Vec<_>>()).await), fixture_events());
    }
    // One that asked for no limit has nothing to say another way.
    assert_eq!(within(ask("other", None)).await.err().and_then(|e| e.status()), Some(400));
    let said: Vec<_> = mock
        .requests()
        .iter()
        .map(|r| (r.body["max_tokens"].as_u64(), r.body["max_completion_tokens"].as_u64()))
        .collect();
    assert_eq!(
        said,
        [(Some(256), None), (None, Some(256)), (None, Some(256)), (Some(256), None), (None, None)],
        "refused once, then known for this model and for no other"
    );
}
