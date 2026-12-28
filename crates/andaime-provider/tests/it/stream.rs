//! Successful streams: what goes out, what comes back.

use crate::mock::*;
use andaime_core::FinishReason;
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
