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
    /// The body for `req`. With `send_reasoning` and tools offered, every assistant message
    /// carries `reasoning_content`: its reasoning, or `""` when none was stored (DeepSeek's
    /// thinking mode needs all assistant turns passed back within a tool loop, including those
    /// from another provider; other providers reject the field). Without tools it is left out.
    pub(crate) fn new(req: &'a ChatRequest, send_reasoning: bool) -> Self {
        let send_reasoning = crate::replays_reasoning(send_reasoning, &req.tools);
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
            tool_choice: tool_choice(&req.tool_choice, &req.tools),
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

    /// The same without `tool_choice`, if `omit`: a thinking mode that refuses a forced choice
    /// still takes the request with the field left out.
    pub(crate) fn without_tool_choice(mut self, omit: bool) -> Self {
        if omit {
            self.tool_choice = None;
        }
        self
    }
}

/// The OpenAI `tool_choice`: `"required"` or a named function. `auto` is the server's default
/// and is not sent; without tools there is nothing to choose, and some servers reject the field.
/// A name that is the only tool offered is sent as `"required"`: the two mean the same, and
/// thinking modes that refuse a named choice (DeepSeek's) still take `"required"`.
fn tool_choice(choice: &ToolChoice, tools: &[ToolSpec]) -> Option<Value> {
    if tools.is_empty() {
        return None;
    }
    match choice {
        ToolChoice::Auto => None,
        ToolChoice::Required => Some(Value::from("required")),
        ToolChoice::Tool { name } if matches!(tools, [only] if only.name.as_str() == name) => {
            Some(Value::from("required"))
        }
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
                reasoning_content: send_reasoning.then(|| reasoning.as_deref().unwrap_or("")),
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
    /// The same by the name OpenRouter and those behind it use. Any JSON: elsewhere it is no text.
    #[serde(default)]
    reasoning: Option<Value>,
    #[serde(default)]
    pub(crate) tool_calls: Option<Vec<ToolCallDelta>>,
}

impl Delta {
    /// What the model thought, by whichever name it came: once, if it came by both.
    pub(crate) fn take_reasoning(&mut self) -> Option<String> {
        let other = match self.reasoning.take() {
            Some(Value::String(text)) => Some(text),
            _ => None,
        };
        self.reasoning_content.take().filter(|t| !t.is_empty()).or(other).filter(|t| !t.is_empty())
    }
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
#[path = "wire_tests.rs"]
mod tests;
