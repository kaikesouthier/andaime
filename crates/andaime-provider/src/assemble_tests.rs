use super::*;
use serde_json::json;

fn chunk(delta: serde_json::Value, finish: Option<&str>) -> String {
    let mut chunk = json!({"choices": [{"index": 0, "finish_reason": finish}], "usage": null});
    chunk["choices"][0]["delta"] = delta;
    chunk.to_string()
}

fn run(payloads: &[String], saw_done: bool) -> Result<Vec<StreamEvent>, ProviderError> {
    let mut a = Assembler::new();
    let mut out = VecDeque::new();
    for p in payloads {
        a.push(p, &mut out)?;
    }
    a.finish(saw_done, &mut out)?;
    Ok(out.into_iter().collect())
}

fn text(t: &str) -> StreamEvent {
    StreamEvent::TextDelta { text: t.into() }
}

fn start(index: u32, id: &str, name: &str) -> StreamEvent {
    StreamEvent::ToolCallStart { index, id: id.into(), name: name.into() }
}

fn args(index: u32, delta: &str) -> StreamEvent {
    StreamEvent::ToolCallArgsDelta { index, delta: delta.into() }
}

fn finish(reason: FinishReason) -> StreamEvent {
    StreamEvent::Finish { reason }
}

fn call(index: Option<u32>, id: Option<&str>, name: Option<&str>, arguments: Option<&str>) -> serde_json::Value {
    json!({"tool_calls": [{"index": index, "id": id, "type": "function", "function": {"name": name, "arguments": arguments}}]})
}

#[test]
fn the_fixture_assembles_into_the_expected_events() {
    let fixture = include_str!("../tests/fixtures/reasoning_tool_calls.sse");
    let payloads: Vec<String> = fixture
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|p| *p != "[DONE]")
        .map(str::to_owned)
        .collect();
    assert_eq!(
        run(&payloads, true).unwrap(),
        [
            StreamEvent::ReasoningDelta { text: "The user wants ".into() },
            StreamEvent::ReasoningDelta { text: "both files: read them.".into() },
            text("Reading both files – "),
            text("one moment.\n"),
            start(0, "call_a", "read"),
            args(0, "{\"path\":"),
            start(1, "call_b", "read"),
            args(1, "{\"path\":\"b.txt\"}"),
            args(0, " \"a.txt\"}"),
            StreamEvent::Usage {
                usage: Usage { input_tokens: 120, output_tokens: 40, reasoning_tokens: 12, cache_read_tokens: 64 }
            },
            finish(FinishReason::ToolCalls),
        ]
    );
}

#[test]
fn nulls_and_empty_strings_produce_nothing() {
    let got = run(
        &[
            chunk(json!({"content": null, "reasoning_content": ""}), None),
            chunk(json!({"content": "hi"}), Some("stop")),
        ],
        false,
    )
    .unwrap();
    assert_eq!(got, [text("hi"), finish(FinishReason::Stop)]);
}

#[test]
fn usage_comes_last_even_when_it_arrives_with_the_finish_reason() {
    let with_usage = json!({"choices": [{"delta": {"content": "x"}, "finish_reason": "length"}], "usage": {"prompt_tokens": 3, "completion_tokens": 1}}).to_string();
    let got = run(&[with_usage], false).unwrap();
    assert_eq!(
        got,
        [
            text("x"),
            StreamEvent::Usage { usage: Usage { input_tokens: 3, output_tokens: 1, ..Usage::default() } },
            finish(FinishReason::Length)
        ]
    );
}

#[test]
fn an_unreadable_usage_object_is_ignored() {
    let bad = json!({"choices": [], "usage": {"prompt_tokens": "many"}}).to_string();
    let got = run(&[chunk(json!({"content": "x"}), Some("stop")), bad], true).unwrap();
    assert_eq!(got, [text("x"), finish(FinishReason::Stop)]);
}

#[test]
fn the_first_finish_reason_wins() {
    let got = run(&[chunk(json!({"content": "x"}), Some("length")), chunk(json!({}), Some("stop"))], true).unwrap();
    assert_eq!(got.last(), Some(&finish(FinishReason::Length)));
}

#[test]
fn finish_reasons_are_reconciled_with_the_calls_made() {
    let got = run(&[chunk(call(Some(0), Some("c1"), Some("ls"), Some("{}")), Some("stop"))], false).unwrap();
    assert_eq!(got.last(), Some(&finish(FinishReason::ToolCalls)));
    let got = run(&[chunk(json!({"content": "x"}), Some("tool_calls"))], false).unwrap();
    assert_eq!(got.last(), Some(&finish(FinishReason::Stop)));
    let got = run(&[chunk(json!({"content": "x"}), Some("insufficient_system_resource"))], false).unwrap();
    assert_eq!(got.last(), Some(&finish(FinishReason::Other)));
}

#[test]
fn without_a_finish_reason_the_stream_is_incomplete_unless_done_followed_output() {
    assert_eq!(run(&[chunk(json!({"content": "x"}), None)], false), Err(ProviderError::Incomplete));
    assert_eq!(run(&[], true), Err(ProviderError::Incomplete), "[DONE] alone is not an answer");
    assert_eq!(run(&[chunk(json!({"content": "x"}), None)], true).unwrap(), [text("x"), finish(FinishReason::Stop)]);
    let got = run(&[chunk(call(Some(0), Some("c1"), Some("ls"), None), None)], true).unwrap();
    assert_eq!(got.last(), Some(&finish(FinishReason::ToolCalls)));
}

#[test]
fn arguments_before_the_name_are_held_until_the_call_is_announced() {
    let got = run(
        &[
            chunk(call(Some(0), Some("c1"), None, Some("{\"a\":")), None),
            chunk(call(Some(0), None, None, Some("1}")), None),
            chunk(call(Some(0), None, Some("calc"), None), None),
            chunk(call(Some(0), None, None, Some(" ")), Some("tool_calls")),
        ],
        false,
    )
    .unwrap();
    assert_eq!(got, [start(0, "c1", "calc"), args(0, "{\"a\":1}"), args(0, " "), finish(FinishReason::ToolCalls)]);
}

#[test]
fn a_call_without_an_id_gets_one_at_the_end_and_a_nameless_call_is_dropped() {
    let got = run(
        &[
            chunk(call(Some(0), None, Some("ls"), Some("{}")), None),
            chunk(call(Some(1), None, None, Some("{\"x\":1}")), Some("tool_calls")),
        ],
        false,
    )
    .unwrap();
    assert_eq!(got, [start(0, "call_0", "ls"), args(0, "{}"), finish(FinishReason::ToolCalls)]);
}

#[test]
fn calls_without_an_index_follow_their_id() {
    let got = run(
        &[
            chunk(call(None, Some("a"), Some("ls"), Some("{")), None),
            chunk(call(None, None, None, Some("}")), None),
            chunk(call(None, Some("b"), Some("cat"), Some("{}")), None),
            chunk(call(None, Some("a"), None, Some(" ")), Some("tool_calls")),
        ],
        false,
    )
    .unwrap();
    assert_eq!(
        got,
        [
            start(0, "a", "ls"),
            args(0, "{"),
            args(0, "}"),
            start(1, "b", "cat"),
            args(1, "{}"),
            args(0, " "),
            finish(FinishReason::ToolCalls)
        ]
    );
}

#[test]
fn parallel_calls_sharing_one_wire_index_are_kept_apart() {
    let got = run(
        &[
            chunk(call(Some(0), Some("a"), Some("ls"), Some("{\"p\":1}")), None),
            chunk(call(Some(0), Some("b"), Some("cat"), Some("{\"p\":")), None),
            chunk(call(Some(0), None, None, Some("2}")), Some("tool_calls")),
        ],
        false,
    )
    .unwrap();
    assert_eq!(
        got,
        [
            start(0, "a", "ls"),
            args(0, "{\"p\":1}"),
            start(1, "b", "cat"),
            args(1, "{\"p\":"),
            args(1, "2}"),
            finish(FinishReason::ToolCalls)
        ]
    );
}

#[test]
fn several_calls_in_one_chunk() {
    let both = json!({"tool_calls": [
        {"index": 0, "id": "a", "function": {"name": "ls", "arguments": "{}"}},
        {"index": 1, "id": "b", "function": {"name": "pwd", "arguments": ""}}
    ]});
    let got = run(&[chunk(both, Some("tool_calls"))], false).unwrap();
    assert_eq!(got, [start(0, "a", "ls"), args(0, "{}"), start(1, "b", "pwd"), finish(FinishReason::ToolCalls)]);
}

#[test]
fn errors_inside_the_stream_carry_their_status() {
    let e = run(&[json!({"error": {"message": "Rate limited", "code": 429}}).to_string()], false).unwrap_err();
    assert_eq!(e, ProviderError::Api { status: Some(429), message: "Rate limited".into() });
    let e = run(&[json!({"error": {"type": "server_error"}}).to_string()], false).unwrap_err();
    assert!(matches!(e, ProviderError::Api { status: None, ref message } if message.contains("server_error")), "{e:?}");
    let limit = json!({"error": {"message": "shared usage limit reached", "code": "provider_usage_limit_exceeded"}});
    let e = run(&[limit.to_string()], false).unwrap_err();
    assert!(e.is_model_limited() && !e.is_rate_limited(), "{e:?}");
}

#[test]
fn a_stop_without_text_or_tool_calls_is_an_empty_reply_after_the_usage() {
    let usage = json!({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 3}}).to_string();
    let mut a = Assembler::new();
    let mut out = VecDeque::new();
    a.push(&chunk(json!({"reasoning_content": "hmm"}), Some("stop")), &mut out).unwrap();
    a.push(&usage, &mut out).unwrap();
    assert_eq!(a.finish(true, &mut out), Err(ProviderError::EmptyReply), "reasoning alone is not an answer");
    let usage = Usage { input_tokens: 9, output_tokens: 3, ..Usage::default() };
    assert_eq!(Vec::from(out), [StreamEvent::ReasoningDelta { text: "hmm".into() }, StreamEvent::Usage { usage }]);
    assert_eq!(run(&[chunk(json!({"content": ""}), Some("stop"))], true), Err(ProviderError::EmptyReply));
    assert_eq!(run(&[chunk(json!({}), Some("tool_calls"))], false), Err(ProviderError::EmptyReply));
    // Other reasons say why there is no answer themselves.
    let got = run(&[chunk(json!({"reasoning_content": "long"}), Some("length"))], false).unwrap();
    assert_eq!(got.last(), Some(&finish(FinishReason::Length)));
}

#[test]
fn malformed_json_is_a_decode_error_quoting_the_payload() {
    let e = run(&["{\"choices\": [".to_owned()], false).unwrap_err();
    assert!(matches!(&e, ProviderError::Decode(m) if m.contains("{\"choices\": [")), "{e:?}");
    let long = format!("{{{}", "x".repeat(1000));
    let ProviderError::Decode(m) = run(&[long], false).unwrap_err() else { panic!("expected a decode error") };
    assert!(m.ends_with('…') && m.len() < 400, "{m}");
}

#[test]
fn unknown_fields_and_empty_chunks_are_ignored() {
    let got = run(
        &[
            json!({"id": "x", "object": "chat.completion.chunk", "choices": null, "system_fingerprint": "fp"})
                .to_string(),
            json!({"choices": [{"delta": {"role": "assistant", "content": "ok", "refusal": null}, "logprobs": null}]})
                .to_string(),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}).to_string(),
        ],
        false,
    )
    .unwrap();
    assert_eq!(got, [text("ok"), finish(FinishReason::Stop)]);
}

#[test]
fn runaway_tool_calls_hit_the_caps() {
    let mut a = Assembler::new();
    let mut out = VecDeque::new();
    let mut result = Ok(());
    for i in 0..=u32::try_from(MAX_TOOL_CALLS).unwrap() {
        result = a.push(&chunk(call(Some(i), Some(&format!("c{i}")), Some("ls"), None), None), &mut out);
        if result.is_err() {
            break;
        }
    }
    assert!(matches!(result, Err(ProviderError::Decode(ref m)) if m.contains("tool calls")), "{result:?}");

    let mut a = Assembler::new();
    let big = "x".repeat(MAX_PENDING_ARGS / 2 + 1);
    a.push(&chunk(call(Some(0), Some("c"), None, Some(&big)), None), &mut out).unwrap();
    let e = a.push(&chunk(call(Some(0), None, None, Some(&big)), None), &mut out).unwrap_err();
    assert!(matches!(e, ProviderError::Decode(ref m) if m.contains("before its name")), "{e:?}");
}

/// Seen live: one model behind a router, which has two ways to it. By the second its thoughts have another name.
#[test]
fn thoughts_are_read_by_either_name_and_once() {
    let thinks = |delta| run(&[chunk(delta, None), chunk(json!({"content": "Done."}), Some("stop"))], true).unwrap();
    let thought =
        |t: &str| vec![StreamEvent::ReasoningDelta { text: t.into() }, text("Done."), finish(FinishReason::Stop)];
    assert_eq!(thinks(json!({"reasoning": "hmm", "reasoning_details": [{"type": "text"}]})), thought("hmm"));
    assert_eq!(thinks(json!({"reasoning": "hmm", "reasoning_content": ""})), thought("hmm"));
    assert_eq!(
        thinks(json!({"reasoning": "hmm", "reasoning_content": "hmm"})),
        thought("hmm"),
        "both names, one thought"
    );
    let none = vec![text("Done."), finish(FinishReason::Stop)];
    assert_eq!(thinks(json!({"reasoning": {"effort": "low"}})), none, "no text, no fault");
    assert_eq!(thinks(json!({"reasoning": null})), none);
}
