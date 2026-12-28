//! The OpenAI chat-completions wire format: the request body built from a [`ChatRequest`], and
//! the `chat.completion.chunk` payloads of the response stream.
//!
//! Only what Andaime uses is modelled. Unknown response fields are ignored, so providers that add
//! their own (DeepSeek, OpenRouter, vLLM) parse unchanged.

use andaime_core::{
    ChatMessage, ChatRequest, ContentPart, FinishReason, ToolCall as CoreToolCall, ToolChoice, ToolSpec, Usage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;

/// The JSON body of `POST /chat/completions`.
#[derive(Debug, Serialize)]
pub(crate) struct ChatBody<'a> {
    model: &'a str,
    messages: Vec<Message<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    /// The same limit by the name OpenAI's reasoning models want ([`ChatBody::renamed`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    /// Sent only when the request forces a tool call, and only with tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<Value>,
    stream: bool,
    stream_options: StreamOptions,
}

#[derive(Debug, Serialize)]
struct StreamOptions {
    /// Ask for a final chunk with the token usage.
    include_usage: bool,
}

#[derive(Debug, Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
enum Message<'a> {
    System {
        content: &'a str,
    },
    User {
        content: UserContent<'a>,
    },
    Assistant {
        /// `null` when the message is only tool calls, as the OpenAI format has it.
        content: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<&'a str>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall<'a>>,
    },
    Tool {
        tool_call_id: &'a str,
        content: &'a str,
    },
}

/// Text-only user content is a plain string; content with an image is an array of parts.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum UserContent<'a> {
    Text(Cow<'a, str>),
    Parts(Vec<Part<'a>>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Part<'a> {
    Text { text: Cow<'a, str> },
    ImageUrl { image_url: ImageUrl },
}

#[derive(Debug, Serialize)]
struct ImageUrl {
    /// A `data:` URI with the base64 image.
    url: String,
}

#[derive(Debug, Serialize)]
struct ToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: FunctionCall<'a>,
}

#[derive(Debug, Serialize)]
struct FunctionCall<'a> {
    name: &'a str,
    arguments: &'a str,
}

#[derive(Debug, Serialize)]
struct Tool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: Function<'a>,
}

#[derive(Debug, Serialize)]
struct Function<'a> {
    name: &'a str,
    description: &'a str,
    parameters: Cow<'a, Value>,
}

impl<'a> ChatBody<'a> {
    /// The body for `req`. With `send_reasoning`, assistant reasoning goes back to the model as
    /// `reasoning_content` (DeepSeek's thinking mode needs it within a tool loop; other
    /// providers reject the field).
    pub(crate) fn new(req: &'a ChatRequest, send_reasoning: bool) -> Self {
        let mut messages = Vec::with_capacity(req.messages.len() + 1);
        if !req.system.is_empty() {
            messages.push(Message::System { content: &req.system });
        }
        messages.extend(req.messages.iter().filter_map(|m| message(m, send_reasoning)));
        Self {
            model: &req.model,
            messages,
            tools: req.tools.iter().map(tool).collect(),
            max_tokens: req.max_tokens,
            max_completion_tokens: None,
            temperature: req.temperature.filter(|t| t.is_finite()),
            tool_choice: tool_choice(&req.tool_choice, !req.tools.is_empty()),
            stream: true,
            stream_options: StreamOptions { include_usage: true },
        }
    }

    /// The same with the limit of the answer called `max_completion_tokens`, if `renamed`.
    pub(crate) fn renamed(mut self, renamed: bool) -> Self {
        if renamed {
            self.max_completion_tokens = self.max_tokens.take();
        }
        self
    }
}

/// The OpenAI `tool_choice`: `"required"` or a named function. `auto` is the server's default
/// and is not sent; without tools there is nothing to choose, and some servers reject the field.
fn tool_choice(choice: &ToolChoice, has_tools: bool) -> Option<Value> {
    if !has_tools {
        return None;
    }
    match choice {
        ToolChoice::Auto => None,
        ToolChoice::Required => Some(Value::from("required")),
        ToolChoice::Tool { name } => Some(serde_json::json!({"type": "function", "function": {"name": name}})),
    }
}

fn message(m: &ChatMessage, send_reasoning: bool) -> Option<Message<'_>> {
    Some(match m {
        ChatMessage::User { content } => Message::User { content: user_content(content) },
        ChatMessage::Assistant { reasoning, text, tool_calls } => {
            let text = text.as_deref().filter(|t| !t.is_empty());
            // Strict servers (DeepSeek) reject an assistant message with neither text nor tool
            // calls. Such a turn says nothing the model needs, so it is left out.
            if text.is_none() && tool_calls.is_empty() {
                return None;
            }
            Message::Assistant {
                content: text,
                reasoning_content: reasoning.as_deref().filter(|r| send_reasoning && !r.is_empty()),
                tool_calls: tool_calls.iter().map(tool_call).collect(),
            }
        }
        ChatMessage::Tool { call_id, content, .. } => Message::Tool { tool_call_id: call_id, content },
    })
}

fn user_content(parts: &[ContentPart]) -> UserContent<'_> {
    let parts: Vec<Part<'_>> = parts.iter().filter_map(part).collect();
    if parts.iter().any(|p| matches!(p, Part::ImageUrl { .. })) {
        return UserContent::Parts(parts);
    }
    let mut texts = parts.into_iter().filter_map(|p| match p {
        Part::Text { text } => Some(text),
        Part::ImageUrl { .. } => None,
    });
    let mut joined = texts.next().unwrap_or_default();
    for text in texts {
        let joined = joined.to_mut();
        joined.push_str("\n\n");
        joined.push_str(&text);
    }
    UserContent::Text(joined)
}

/// One part of a user message; `None` for an empty text. A picture whose bytes could not be read
/// back is a line of text.
fn part(p: &ContentPart) -> Option<Part<'_>> {
    let image =
        |mime: &str, data: &str| Part::ImageUrl { image_url: ImageUrl { url: format!("data:{mime};base64,{data}") } };
    match p {
        ContentPart::Text { text } if text.is_empty() => None,
        ContentPart::Text { text } => Some(Part::Text { text: Cow::Borrowed(text) }),
        ContentPart::Image { mime, data_base64 } => Some(image(mime, data_base64)),
        ContentPart::Picture(p) if p.has_data() => Some(image(&p.mime, &p.data_base64)),
        ContentPart::Picture(p) => Some(Part::Text { text: Cow::Owned(p.gone()) }),
    }
}

fn tool_call(c: &CoreToolCall) -> ToolCall<'_> {
    // Arguments go back byte for byte (prompt caching depends on it); a call that streamed none
    // gets "{}" so the history stays valid JSON.
    let arguments = if c.arguments.trim().is_empty() { "{}" } else { c.arguments.as_str() };
    ToolCall { id: &c.id, kind: "function", function: FunctionCall { name: &c.name, arguments } }
}

fn tool(t: &ToolSpec) -> Tool<'_> {
    let parameters = if t.parameters.is_null() {
        Cow::Owned(serde_json::json!({ "type": "object", "properties": {} }))
    } else {
        Cow::Borrowed(&t.parameters)
    };
    Tool { kind: "function", function: Function { name: &t.name, description: &t.description, parameters } }
}

/// One `data:` payload of the response stream.
#[derive(Debug, Deserialize)]
pub(crate) struct Chunk {
    #[serde(default)]
    pub(crate) choices: Option<Vec<Choice>>,
    /// Kept raw: a usage object that does not parse must not fail the whole chunk.
    #[serde(default)]
    pub(crate) usage: Option<Value>,
    /// A provider error reported inside the stream.
    #[serde(default)]
    pub(crate) error: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Choice {
    #[serde(default)]
    pub(crate) delta: Option<Delta>,
    #[serde(default)]
    pub(crate) finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Delta {
    #[serde(default)]
    pub(crate) content: Option<String>,
    /// DeepSeek-style reasoning text.
    #[serde(default)]
    pub(crate) reasoning_content: Option<String>,
    #[serde(default)]
    pub(crate) tool_calls: Option<Vec<ToolCallDelta>>,
}

/// A fragment of a tool call. The first fragment of a call normally carries its `id` and
/// `name`; the arguments follow in pieces with the same `index`.
#[derive(Debug, Deserialize)]
pub(crate) struct ToolCallDelta {
    #[serde(default)]
    pub(crate) index: Option<u32>,
    #[serde(default)]
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) function: Option<FunctionDelta>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct FunctionDelta {
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) arguments: Option<String>,
}

/// Token usage as OpenAI-compatible servers report it.
#[derive(Debug, Deserialize)]
pub(crate) struct WireUsage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    /// DeepSeek's count of prompt tokens served from its cache.
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct PromptTokensDetails {
    /// OpenAI's count of cached prompt tokens.
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

impl From<WireUsage> for Usage {
    fn from(w: WireUsage) -> Self {
        Usage {
            input_tokens: w.prompt_tokens.unwrap_or(0),
            output_tokens: w.completion_tokens.unwrap_or(0),
            reasoning_tokens: w.completion_tokens_details.and_then(|d| d.reasoning_tokens).unwrap_or(0),
            cache_read_tokens: w
                .prompt_cache_hit_tokens
                .or_else(|| w.prompt_tokens_details.and_then(|d| d.cached_tokens))
                .unwrap_or(0),
        }
    }
}

/// Maps a `finish_reason`. Reasons this client does not know are [`FinishReason::Other`].
pub(crate) fn finish_reason(reason: &str) -> FinishReason {
    match reason {
        "stop" | "end_turn" | "stop_sequence" => FinishReason::Stop,
        "tool_calls" | "function_call" => FinishReason::ToolCalls,
        "length" | "max_tokens" => FinishReason::Length,
        "content_filter" => FinishReason::ContentFilter,
        _ => FinishReason::Other,
    }
}

/// The message of an error object: `{"error": {"message": ...}}`, `{"error": "..."}` or
/// `{"message": ...}`. A string `code` is appended, as it often says more than the message
/// (`insufficient_quota`).
pub(crate) fn error_message(value: &Value) -> Option<String> {
    let inner = value.get("error").unwrap_or(value);
    if let Some(text) = inner.as_str() {
        return Some(text.trim().to_owned()).filter(|t| !t.is_empty());
    }
    let message = inner
        .get("message")
        .or_else(|| value.get("message"))
        .or_else(|| inner.get("detail"))
        .or_else(|| value.get("detail"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())?;
    match inner.get("code").and_then(Value::as_str).filter(|c| !c.is_empty() && !message.contains(c)) {
        Some(code) => Some(format!("{message} ({code})")),
        None => Some(message.to_owned()),
    }
}

/// The HTTP status an error object names in a numeric `code` (OpenRouter does this for errors
/// inside a stream).
pub(crate) fn error_status(value: &Value) -> Option<u16> {
    let inner = value.get("error").unwrap_or(value);
    inner.get("code").and_then(Value::as_u64).and_then(|c| u16::try_from(c).ok()).filter(|c| (100..600).contains(c))
}

#[cfg(test)]
mod tests {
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
        assert_eq!(body(&req, false)["tool_choice"], json!({"type": "function", "function": {"name": "read"}}));
        req.tools.clear();
        assert!(body(&req, false).get("tool_choice").is_none(), "nothing to choose without tools");
    }

    #[test]
    fn reasoning_is_sent_back_only_when_asked() {
        let with = body(&tool_loop(), true);
        assert_eq!(with["messages"][2]["reasoning_content"], "I should read it.");
        assert_eq!(with["messages"][4]["reasoning_content"], "Done.");
        let without = body(&tool_loop(), false);
        assert!(without["messages"].as_array().unwrap().iter().all(|m| m.get("reasoning_content").is_none()));
        // Empty reasoning is never sent.
        let req = request(vec![ChatMessage::Assistant {
            reasoning: Some(String::new()),
            text: Some("x".into()),
            tool_calls: Vec::new(),
        }]);
        assert!(body(&req, true)["messages"][1].get("reasoning_content").is_none());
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
        assert_eq!(
            body(&req, false)["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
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
}
