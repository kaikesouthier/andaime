use super::*;
use andaime_core::Picture;
use serde_json::json;

fn request(messages: Vec<ChatMessage>) -> ChatRequest {
    ChatRequest {
        model: "test-model".into(),
        system: "Be brief.".into(),
        messages,
        tools: Vec::new(),
        max_tokens: None,
        temperature: None,
        tool_choice: ToolChoice::Auto,
    }
}

/// The body as the server reads it: through its bytes, as the client sends them. (A `Value`
/// built directly would widen the f32 temperature to 0.699999988079071.)
fn body(req: &ChatRequest, send_reasoning: bool) -> Value {
    serde_json::from_slice(&serde_json::to_vec(&ChatBody::new(req, send_reasoning)).unwrap()).unwrap()
}

fn tool_loop() -> ChatRequest {
    let mut req = request(vec![
        ChatMessage::user_text("Read a.txt"),
        ChatMessage::Assistant {
            reasoning: Some("I should read it.".into()),
            text: None,
            tool_calls: vec![CoreToolCall {
                id: "call_1".into(),
                name: "read".into(),
                arguments: r#"{"path":"a.txt"}"#.into(),
            }],
        },
        ChatMessage::tool_text("call_1", "hello"),
        ChatMessage::Assistant {
            reasoning: Some("Done.".into()),
            text: Some("It says hello.".into()),
            tool_calls: Vec::new(),
        },
    ]);
    req.tools = vec![ToolSpec {
        name: "read".into(),
        description: "Read a file.".into(),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
    }];
    req.max_tokens = Some(256);
    req.temperature = Some(0.7);
    req
}

#[test]
fn a_tool_loop_becomes_the_openai_body() {
    assert_eq!(
        body(&tool_loop(), false),
        json!({
            "model": "test-model",
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": "Read a.txt"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": "hello"},
                {"role": "assistant", "content": "It says hello."}
            ],
            "tools": [{"type": "function", "function": {
                "name": "read",
                "description": "Read a file.",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}
            }}],
            "max_tokens": 256,
            "temperature": 0.7,
            "stream": true,
            "stream_options": {"include_usage": true}
        })
    );
}

#[test]
fn tool_choice_is_sent_only_when_forced_and_with_tools() {
    let mut req = tool_loop();
    assert!(body(&req, false).get("tool_choice").is_none(), "auto is the default");
    req.tool_choice = ToolChoice::Required;
    assert_eq!(body(&req, false)["tool_choice"], "required");
    req.tool_choice = ToolChoice::Tool { name: "read".into() };
    assert_eq!(
        body(&req, false)["tool_choice"],
        "required",
        "the only tool, named or required, means the same and thinking modes take required"
    );
    req.tools.clear();
    assert!(body(&req, false).get("tool_choice").is_none(), "nothing to choose without tools");
}

#[test]
fn a_named_tool_choice_keeps_its_name_for_another_tool_or_several_tools() {
    let mut req = tool_loop();
    req.tool_choice = ToolChoice::Tool { name: "write".into() };
    assert_eq!(
        body(&req, false)["tool_choice"],
        json!({"type": "function", "function": {"name": "write"}}),
        "a name that is not the offered tool is not swapped for required"
    );
    req.tools.push(ToolSpec { name: "write".into(), description: "Write a file.".into(), parameters: Value::Null });
    req.tool_choice = ToolChoice::Tool { name: "read".into() };
    assert_eq!(
        body(&req, false)["tool_choice"],
        json!({"type": "function", "function": {"name": "read"}}),
        "with several tools a named choice stays named"
    );
    req.tool_choice = ToolChoice::Required;
    assert_eq!(body(&req, false)["tool_choice"], "required");
}

#[test]
fn without_tool_choice_leaves_a_forced_choice_out() {
    let mut req = tool_loop();
    req.tool_choice = ToolChoice::Required;
    let send = |omit: bool| -> Value {
        let body = ChatBody::new(&req, false).without_tool_choice(omit);
        serde_json::from_slice(&serde_json::to_vec(&body).unwrap()).unwrap()
    };
    assert!(send(true).get("tool_choice").is_none());
    assert_eq!(send(false)["tool_choice"], "required");
}

#[test]
fn reasoning_is_sent_back_only_when_asked() {
    let with = body(&tool_loop(), true);
    assert_eq!(with["messages"][2]["reasoning_content"], "I should read it.");
    assert_eq!(with["messages"][4]["reasoning_content"], "Done.");
    let without = body(&tool_loop(), false);
    assert!(without["messages"].as_array().unwrap().iter().all(|m| m.get("reasoning_content").is_none()));

    // With tools, every assistant turn carries the field; one without stored reasoning gets "".
    let mut mixed = tool_loop();
    mixed.messages.push(ChatMessage::Assistant {
        reasoning: None,
        text: Some("No stored thought.".into()),
        tool_calls: Vec::new(),
    });
    let with = body(&mixed, true);
    assert_eq!(with["messages"][5]["reasoning_content"], "", "a missing reasoning is sent empty");
    let without = body(&mixed, false);
    assert!(without["messages"].as_array().unwrap().iter().all(|m| m.get("reasoning_content").is_none()));

    // Without tools, the field is left out even when asked for and reasoning is stored.
    let mut no_tools = tool_loop();
    no_tools.tools.clear();
    let unasked = body(&no_tools, true);
    assert!(unasked["messages"].as_array().unwrap().iter().all(|m| m.get("reasoning_content").is_none()));
    let no_tools_mixed = body(&mixed_no_tools(&mixed), true);
    assert!(no_tools_mixed["messages"].as_array().unwrap().iter().all(|m| m.get("reasoning_content").is_none()));

    // Empty stored reasoning with tools is sent as "".
    let mut empty = tool_loop();
    empty.messages =
        vec![ChatMessage::Assistant { reasoning: Some(String::new()), text: Some("x".into()), tool_calls: Vec::new() }];
    assert_eq!(body(&empty, true)["messages"][1]["reasoning_content"], "");
}

fn mixed_no_tools(mixed: &ChatRequest) -> ChatRequest {
    let mut req = mixed.clone();
    req.tools.clear();
    req
}

#[test]
fn the_replay_flag_matches_the_wire_body() {
    for send in [false, true] {
        for with_tools in [false, true] {
            let mut req = tool_loop();
            if !with_tools {
                req.tools.clear();
            }
            let body = body(&req, send);
            let sent =
                body["messages"].as_array().unwrap().iter().any(|message| message.get("reasoning_content").is_some());
            assert_eq!(
                sent,
                crate::replays_reasoning(send, &req.tools),
                "send_reasoning = {send}, tools = {with_tools}"
            );
        }
    }
}

#[test]
fn minimal_requests_leave_optional_fields_out() {
    let mut req = request(vec![ChatMessage::user_text("hi")]);
    req.system = String::new();
    assert_eq!(
        body(&req, false),
        json!({
            "model": "test-model",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
            "stream_options": {"include_usage": true}
        })
    );
    req.temperature = Some(f32::NAN);
    assert!(body(&req, false).get("temperature").is_none(), "a non-finite temperature is not sent");
}

#[test]
fn user_content_is_a_string_unless_it_has_an_image() {
    let text = |t: &str| ContentPart::Text { text: t.into() };
    let req = request(vec![ChatMessage::User { content: vec![text("one"), text(""), text("two"), text("three")] }]);
    assert_eq!(body(&req, false)["messages"][1]["content"], "one\n\ntwo\n\nthree");
    let req = request(vec![ChatMessage::User { content: Vec::new() }]);
    assert_eq!(body(&req, false)["messages"][1]["content"], "");
    let req = request(vec![ChatMessage::User {
        content: vec![
            text("look"),
            text(""),
            ContentPart::Image { mime: "image/png".into(), data_base64: "iVBOR".into() },
        ],
    }]);
    assert_eq!(
        body(&req, false)["messages"][1]["content"],
        json!([
            {"type": "text", "text": "look"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBOR"}}
        ])
    );
}

#[test]
fn a_tools_picture_is_sent_as_an_image_and_a_lost_one_as_its_line() {
    let text = ContentPart::Text { text: "Picture 1: /".into() };
    let sent = Picture::new("/", "image/jpeg", "/9j/4A");
    let lost = Picture { file: Some("ab.jpg".into()), ..Picture::new("/about", "image/jpeg", "") };
    let user = |parts: Vec<ContentPart>| request(vec![ChatMessage::User { content: parts }]);
    let both = user(vec![text.clone(), ContentPart::Picture(sent), ContentPart::Picture(lost.clone())]);
    assert_eq!(
        body(&both, false)["messages"][1]["content"],
        json!([
            {"type": "text", "text": "Picture 1: /"},
            {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,/9j/4A"}},
            {"type": "text", "text": "[picture no longer kept: /about]"}
        ])
    );
    let none = user(vec![text, ContentPart::Picture(lost)]);
    assert_eq!(
        body(&none, false)["messages"][1]["content"],
        "Picture 1: /\n\n[picture no longer kept: /about]",
        "with no picture left it is plain text, which every model takes"
    );
}

#[test]
fn empty_assistant_turns_are_left_out_and_empty_arguments_become_an_object() {
    let req = request(vec![
        ChatMessage::user_text("q"),
        ChatMessage::Assistant {
            reasoning: Some("thinking only".into()),
            text: Some(String::new()),
            tool_calls: Vec::new(),
        },
        ChatMessage::Assistant {
            reasoning: None,
            text: Some("Calling.".into()),
            tool_calls: vec![CoreToolCall { id: "c".into(), name: "list".into(), arguments: " ".into() }],
        },
    ]);
    let b = body(&req, true);
    let messages = b["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert_eq!(messages[2]["content"], "Calling.");
    assert_eq!(messages[2]["tool_calls"][0]["function"]["arguments"], "{}");
}

#[test]
fn a_tool_without_a_schema_gets_an_empty_object_schema() {
    let mut req = request(vec![ChatMessage::user_text("q")]);
    req.tools = vec![ToolSpec { name: "now".into(), description: "The time.".into(), parameters: Value::Null }];
    assert_eq!(body(&req, false)["tools"][0]["function"]["parameters"], json!({"type": "object", "properties": {}}));
}

#[test]
fn usage_reads_openai_and_deepseek_cache_fields() {
    let openai: WireUsage = serde_json::from_value(json!({
        "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120,
        "prompt_tokens_details": {"cached_tokens": 64},
        "completion_tokens_details": {"reasoning_tokens": 5}
    }))
    .unwrap();
    assert_eq!(
        Usage::from(openai),
        Usage { input_tokens: 100, output_tokens: 20, reasoning_tokens: 5, cache_read_tokens: 64 }
    );
    let deepseek: WireUsage = serde_json::from_value(json!({
        "prompt_tokens": 300, "completion_tokens": 9,
        "prompt_cache_hit_tokens": 256, "prompt_cache_miss_tokens": 44,
        "prompt_tokens_details": {"cached_tokens": 0}
    }))
    .unwrap();
    assert_eq!(
        Usage::from(deepseek),
        Usage { input_tokens: 300, output_tokens: 9, reasoning_tokens: 0, cache_read_tokens: 256 }
    );
    let empty: WireUsage = serde_json::from_value(json!({"prompt_tokens": null})).unwrap();
    assert_eq!(Usage::from(empty), Usage::default());
}

#[test]
fn finish_reasons_map_and_unknown_ones_are_other() {
    assert_eq!(finish_reason("stop"), FinishReason::Stop);
    assert_eq!(finish_reason("tool_calls"), FinishReason::ToolCalls);
    assert_eq!(finish_reason("function_call"), FinishReason::ToolCalls);
    assert_eq!(finish_reason("length"), FinishReason::Length);
    assert_eq!(finish_reason("content_filter"), FinishReason::ContentFilter);
    assert_eq!(finish_reason("insufficient_system_resource"), FinishReason::Other);
}

#[test]
fn error_objects_in_their_usual_shapes() {
    let v = json!({"error": {"message": "Rate limit reached", "type": "requests", "code": "rate_limit_exceeded"}});
    assert_eq!(error_message(&v).as_deref(), Some("Rate limit reached (rate_limit_exceeded)"));
    assert_eq!(error_status(&v), None);
    let v = json!({"error": {"message": "Too many requests", "code": 429}});
    assert_eq!(error_message(&v).as_deref(), Some("Too many requests"));
    assert_eq!(error_status(&v), Some(429));
    assert_eq!(error_message(&json!({"error": "overloaded"})).as_deref(), Some("overloaded"));
    assert_eq!(error_message(&json!({"message": "plain"})).as_deref(), Some("plain"));
    assert_eq!(error_message(&json!({"error": {"code": 500}})), None);
    assert_eq!(error_status(&json!({"error": {"code": 1302}})), None, "not an HTTP status");
}
