//! The most a request can be billed, for the paid accounts' budgets.
//!
//! A provider reports what each answer used in the stream's last chunk. When an attempt ends
//! without that report (the stream broke, the caller cancelled, the answer was cut off), the
//! budget books its [`Ceiling`]: an upper bound on what the provider can have billed, never a
//! guess that might fall short. The bound rests on three assumptions, each generous for the
//! providers Andaime uses:
//!
//! 1. **Byte-level tokens.** Every token of a prompt or an answer carries at least one byte of
//!    its text (byte-level BPE, as DeepSeek, Qwen and OpenAI tokenize), so `n` bytes are at most
//!    `n` tokens. Prose and code average three to four bytes a token, so this counts about three
//!    times high.
//! 2. **Template framing.** The chat template adds at most [`REQUEST_FRAME`] tokens to a request
//!    (its preamble and tool-use instructions), [`MESSAGE_FRAME`] per message, [`TOOL_FRAME`] per
//!    tool definition (whose schema counts pretty-printed, as long as any rendering of it) and
//!    [`CALL_FRAME`] per tool call; an image is at most [`IMAGE_CEILING`] tokens; an answer's end
//!    adds at most [`ANSWER_FRAME`] (DeepSeek's and Qwen's templates add under ten of each).
//! 3. **`max_tokens` holds.** A server writes at most the request's `max_tokens` of output,
//!    reasoning included. A request without one is held to [`UNLIMITED_OUTPUT`] (the paid
//!    accounts' client always sets one).
//!
//! The whole prompt is priced as a cache miss. The output is what arrived, framed, when the
//! provider said the answer was complete (a finish reason, an empty `stop`); otherwise the server
//! may have gone on writing unseen, so it is the request's `max_tokens`, or what arrived if that
//! is more.

use crate::replays_reasoning;
use andaime_core::{ChatMessage, ChatRequest, ContentPart, Usage};

/// Tokens a chat template adds to one request, at most: the start of the conversation, the
/// tool-use instructions, the turn that asks for the answer.
pub const REQUEST_FRAME: u64 = 1024;
/// Tokens a chat template adds around one message, at most (role markers, separators).
pub const MESSAGE_FRAME: u64 = 16;
/// Tokens a chat template adds around one tool definition, at most.
pub const TOOL_FRAME: u64 = 64;
/// Tokens around one tool call, in a prompt or an answer, at most.
pub const CALL_FRAME: u64 = 16;
/// Tokens one image can cost, at most (Qwen's vision models go up to 16,384; OpenAI's and
/// Anthropic's stay under 3,000).
pub const IMAGE_CEILING: u64 = 16_384;
/// Tokens an answer's end adds, at most (its stop token, the tool-call block's markers).
pub const ANSWER_FRAME: u64 = 16;
/// The output a request without `max_tokens` is held to: more than any provider writes today.
pub const UNLIMITED_OUTPUT: u64 = 131_072;

/// Bytes the wire puts between two text parts of one user message (`"\n\n"`).
const PART_SEPARATOR: u64 = 2;
/// Bytes the wire sends for a tool call that streamed no arguments (`"{}"`).
const EMPTY_ARGUMENTS: u64 = 2;

/// The most one request can be billed: worked out from the request before it is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ceiling {
    /// Prompt tokens, at most.
    prompt: u64,
    /// Output tokens, at most: the request's `max_tokens`.
    output: u64,
}

/// What arrived of an answer whose provider reported no usage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Arrived {
    /// Bytes of text, reasoning and tool calls (ids, names and arguments), all of them.
    pub bytes: usize,
    /// Tool calls opened.
    pub calls: usize,
    /// The provider said the answer was complete (a finish reason, an empty `stop`), so it wrote
    /// nothing more. Otherwise it may have gone on writing, unseen, up to `max_tokens`.
    pub finished: bool,
}

impl Ceiling {
    /// The ceiling of `req` for a provider that does not pass assistant reasoning back: stored
    /// reasoning is not part of the wire body.
    #[must_use]
    pub fn of(req: &ChatRequest) -> Self {
        Self::of_for(req, false)
    }

    /// The ceiling of `req` for a provider whose `send_reasoning` setting is `send_reasoning`:
    /// stored assistant reasoning counts only when tools are offered, as the wire sends it.
    #[must_use]
    pub fn of_for(req: &ChatRequest, send_reasoning: bool) -> Self {
        let replays = replays_reasoning(send_reasoning, &req.tools);
        let mut bytes = len(&req.system);
        let mut frames = REQUEST_FRAME;
        for message in &req.messages {
            frames = frames.saturating_add(MESSAGE_FRAME);
            match message {
                ChatMessage::User { content } => {
                    for part in content {
                        match part {
                            ContentPart::Text { text } => {
                                bytes = bytes.saturating_add(len(text)).saturating_add(PART_SEPARATOR);
                            }
                            ContentPart::Image { .. } | ContentPart::Picture(_) => {
                                frames = frames.saturating_add(IMAGE_CEILING);
                            }
                        }
                    }
                }
                ChatMessage::Assistant { reasoning, text, tool_calls } => {
                    let text = text.as_deref().filter(|t| !t.is_empty());
                    bytes = bytes.saturating_add(text.map_or(0, len));
                    // The wire keeps an assistant message only with text or tool calls; replayed
                    // reasoning is its stored text or the empty fallback (0 bytes).
                    if replays && (text.is_some() || !tool_calls.is_empty()) {
                        bytes = bytes.saturating_add(len(reasoning.as_deref().unwrap_or("")));
                    }
                    for call in tool_calls {
                        frames = frames.saturating_add(CALL_FRAME);
                        bytes = bytes
                            .saturating_add(len(&call.id))
                            .saturating_add(len(&call.name))
                            .saturating_add(len(&call.arguments).max(EMPTY_ARGUMENTS));
                    }
                }
                ChatMessage::Tool { call_id, content, .. } => {
                    bytes = bytes.saturating_add(len(call_id)).saturating_add(len(content));
                }
            }
        }
        for tool in &req.tools {
            frames = frames.saturating_add(TOOL_FRAME);
            // Pretty-printed: no longer than any rendering a template gives the schema (Python's
            // `json.dumps` puts a space after each `:` and `,`).
            let schema = serde_json::to_string_pretty(&tool.parameters).unwrap_or_else(|_| tool.parameters.to_string());
            bytes = bytes
                .saturating_add(len(&tool.name))
                .saturating_add(len(&tool.description))
                .saturating_add(len(&schema));
        }
        Self { prompt: bytes.saturating_add(frames), output: req.max_tokens.map_or(UNLIMITED_OUTPUT, u64::from) }
    }

    /// Prompt tokens, at most.
    #[must_use]
    pub fn prompt_tokens(self) -> u64 {
        self.prompt
    }

    /// Output tokens, at most: the request's `max_tokens`.
    #[must_use]
    pub fn output_tokens(self) -> u64 {
        self.output
    }

    /// The most the request can cost: its whole prompt uncached, and a whole answer.
    #[must_use]
    pub fn most(self) -> Usage {
        self.unreported(Arrived::default())
    }

    /// What an attempt whose provider reported no usage is billed at most, given what arrived of
    /// its answer: the whole prompt, uncached, and the output as the module says.
    #[must_use]
    pub fn unreported(self, arrived: Arrived) -> Usage {
        let calls = u64::try_from(arrived.calls).unwrap_or(u64::MAX);
        let seen = u64::try_from(arrived.bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(calls.saturating_mul(CALL_FRAME))
            .saturating_add(ANSWER_FRAME);
        let output = if arrived.finished { seen } else { seen.max(self.output) };
        Usage { input_tokens: self.prompt, output_tokens: output, reasoning_tokens: 0, cache_read_tokens: 0 }
    }
}

/// A text's length in bytes, as a token count's type.
fn len(text: &str) -> u64 {
    u64::try_from(text.len()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::ChatBody;
    use crate::{estimate_prompt_tokens, estimate_prompt_tokens_for};
    use andaime_core::{ToolCall, ToolChoice, ToolSpec};
    use proptest::prelude::*;
    use serde_json::{Value, json};

    fn request(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            model: "deepseek-flash".into(),
            system: String::new(),
            messages,
            tools: Vec::new(),
            max_tokens: Some(8000),
            temperature: None,
            tool_choice: ToolChoice::Auto,
        }
    }

    #[test]
    fn every_byte_is_a_token_and_every_frame_counts() {
        let mut req = request(vec![
            ChatMessage::user_text("x".repeat(4000)),
            ChatMessage::Assistant {
                reasoning: Some("r".repeat(10)),
                text: Some("t".repeat(20)),
                tool_calls: vec![ToolCall { id: "c1".into(), name: "read".into(), arguments: String::new() }],
            },
            ChatMessage::tool_text("c1", "o".repeat(30)),
            ChatMessage::User {
                content: vec![ContentPart::Image { mime: "image/png".into(), data_base64: "A".repeat(1 << 20) }],
            },
        ]);
        req.system = "s".repeat(100);
        let parameters = json!({"type": "object", "required": ["path"]});
        // Pretty-printed, as long as Python's `json.dumps` (37 bytes compact).
        let schema: u64 = 54;
        let pretty = serde_json::to_string_pretty(&parameters).unwrap().len() as u64;
        assert_eq!(pretty, schema);
        assert!(pretty > parameters.to_string().len() as u64 + 2 * 3);
        req.tools = vec![ToolSpec { name: "read".into(), description: "d".repeat(50), parameters }];
        let plain_text = 100 + (4000 + 2) + 20 + (2 + 4 + 2) + (2 + 30) + (4 + 50 + schema);
        let replay_text = plain_text + 10;
        let frames = REQUEST_FRAME + 4 * MESSAGE_FRAME + CALL_FRAME + IMAGE_CEILING + TOOL_FRAME;
        let ceiling = Ceiling::of(&req);
        assert_eq!(ceiling.prompt_tokens(), plain_text + frames, "stored reasoning is not sent by default");
        assert_eq!(Ceiling::of_for(&req, true).prompt_tokens(), replay_text + frames, "with tools a replay counts it");
        assert_eq!(ceiling.output_tokens(), 8000);
        let mut no_tools = req.clone();
        no_tools.tools.clear();
        assert_eq!(
            Ceiling::of_for(&no_tools, true).prompt_tokens(),
            Ceiling::of(&no_tools).prompt_tokens(),
            "without tools even a replay provider sends no reasoning"
        );
        req.max_tokens = None;
        assert_eq!(Ceiling::of(&req).output_tokens(), UNLIMITED_OUTPUT, "no max_tokens: no small bound");
    }

    #[test]
    fn reasoning_counts_only_when_the_wire_sends_it() {
        let tool = ToolSpec {
            name: "read".into(),
            description: "Read.".into(),
            parameters: json!({"type": "object", "properties": {}}),
        };
        let mut req = request(vec![ChatMessage::Assistant {
            reasoning: Some("r".repeat(100)),
            text: Some("t".into()),
            tool_calls: Vec::new(),
        }]);
        req.tools = vec![tool.clone()];
        let plain = Ceiling::of(&req);
        let replay = Ceiling::of_for(&req, true);
        assert_eq!(replay.prompt_tokens(), plain.prompt_tokens() + 100);

        let mut none = req.clone();
        if let ChatMessage::Assistant { reasoning, .. } = &mut none.messages[0] {
            *reasoning = None;
        }
        assert_eq!(Ceiling::of_for(&none, true), plain, "the empty fallback adds no bytes");

        let mut dropped = request(vec![ChatMessage::Assistant {
            reasoning: Some("r".repeat(100)),
            text: None,
            tool_calls: Vec::new(),
        }]);
        dropped.tools = vec![tool];
        let mut without = dropped.clone();
        if let ChatMessage::Assistant { reasoning, .. } = &mut without.messages[0] {
            *reasoning = None;
        }
        assert_eq!(
            Ceiling::of_for(&dropped, true),
            Ceiling::of_for(&without, true),
            "a turn the wire drops does not count its reasoning"
        );
    }

    #[test]
    fn dense_text_is_not_undercounted() {
        // JSON punctuation tokenizes at about one byte a token: four bytes a token would count a
        // quarter of it.
        let dense = request(vec![ChatMessage::user_text("{}".repeat(2000))]);
        assert!(estimate_prompt_tokens(&dense) < 1100);
        assert!(Ceiling::of(&dense).prompt_tokens() >= 4000);
        assert_eq!(Ceiling::of_for(&dense, true), Ceiling::of(&dense));
    }

    #[test]
    fn an_unreported_answer_is_billed_its_whole_prompt_uncached() {
        let ceiling = Ceiling::of(&request(vec![ChatMessage::user_text("hello")]));
        let prompt = ceiling.prompt_tokens();
        // Finished: what arrived, framed.
        let done = ceiling.unreported(Arrived { bytes: 300, calls: 2, finished: true });
        let framed = 300 + 2 * CALL_FRAME + ANSWER_FRAME;
        assert_eq!(done, Usage { input_tokens: prompt, output_tokens: framed, ..Usage::default() });
        // Not finished: the server may have written up to max_tokens.
        let cut = ceiling.unreported(Arrived { bytes: 300, calls: 2, finished: false });
        assert_eq!(cut, Usage { input_tokens: prompt, output_tokens: 8000, ..Usage::default() });
        // More arrived than max_tokens allows: what arrived still counts.
        let long = ceiling.unreported(Arrived { bytes: 20_000, calls: 0, finished: false });
        assert_eq!(long.output_tokens, 20_000 + ANSWER_FRAME);
        assert_eq!(ceiling.most(), Usage { input_tokens: prompt, output_tokens: 8000, ..Usage::default() });
        assert_eq!((done.cache_read_tokens, cut.cache_read_tokens), (0, 0), "never priced as a cache hit");
    }

    /// Every byte of text the wire body carries, read back from the body as the server gets it:
    /// what a template renders, before its framing.
    fn wire_text_bytes(req: &ChatRequest, send_reasoning: bool) -> u64 {
        let body: Value =
            serde_json::from_slice(&serde_json::to_vec(&ChatBody::new(req, send_reasoning)).unwrap()).unwrap();
        let s = |v: &Value| v.as_str().map_or(0, |s| s.len() as u64);
        let mut bytes = 0;
        for m in body["messages"].as_array().unwrap() {
            bytes += s(&m["reasoning_content"]) + s(&m["tool_call_id"]);
            match &m["content"] {
                Value::Array(parts) => bytes += parts.iter().map(|p| s(&p["text"])).sum::<u64>(),
                other => bytes += s(other),
            }
            for c in m["tool_calls"].as_array().into_iter().flatten() {
                bytes += s(&c["id"]) + s(&c["function"]["name"]) + s(&c["function"]["arguments"]);
            }
        }
        for t in body["tools"].as_array().into_iter().flatten() {
            let f = &t["function"];
            bytes += s(&f["name"]) + s(&f["description"]) + f["parameters"].to_string().len() as u64;
        }
        bytes
    }

    fn text() -> impl Strategy<Value = String> {
        prop_oneof![".{0,40}", "[{}\\[\\]\":,]{0,40}", "[\u{4e00}-\u{9fff}]{0,20}"]
    }

    fn message() -> impl Strategy<Value = ChatMessage> {
        prop_oneof![
            prop::collection::vec(text(), 0..3).prop_map(|parts| ChatMessage::User {
                content: parts.into_iter().map(|text| ContentPart::Text { text }).collect()
            }),
            (prop::option::of(text()), prop::option::of(text()), prop::collection::vec((text(), text(), text()), 0..3))
                .prop_map(|(reasoning, text, calls)| ChatMessage::Assistant {
                    reasoning,
                    text,
                    tool_calls: calls
                        .into_iter()
                        .map(|(id, name, arguments)| ToolCall { id, name, arguments })
                        .collect(),
                }),
            (text(), text()).prop_map(|(call_id, content)| ChatMessage::tool_text(call_id, content)),
        ]
    }

    fn any_request() -> impl Strategy<Value = ChatRequest> {
        (text(), prop::collection::vec(message(), 0..6), prop::collection::vec((text(), text()), 0..3)).prop_map(
            |(system, messages, tools)| {
                let mut req = request(messages);
                req.system = system;
                req.tools = tools
                    .into_iter()
                    .map(|(name, description)| ToolSpec { name, description, parameters: json!({"type": "object"}) })
                    .collect();
                req
            },
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// The ceiling holds every byte of text the server is sent, each as a token, with the
        /// framing; it is never below the limiter's four-bytes-a-token estimate, for a provider
        /// that passes reasoning back or one that does not.
        #[test]
        fn the_ceiling_covers_every_byte_the_wire_carries(req in any_request()) {
            let messages = req.messages.len() as u64;
            prop_assert_eq!(Ceiling::of(&req), Ceiling::of_for(&req, false));
            prop_assert_eq!(estimate_prompt_tokens(&req), estimate_prompt_tokens_for(&req, false));
            for send in [false, true] {
                let ceiling = Ceiling::of_for(&req, send);
                prop_assert!(ceiling.prompt_tokens() >= wire_text_bytes(&req, send) + REQUEST_FRAME + messages * MESSAGE_FRAME);
                prop_assert!(ceiling.prompt_tokens() >= estimate_prompt_tokens_for(&req, send));
            }
        }

        /// More of anything never lowers the ceiling.
        #[test]
        fn more_never_costs_less(req in any_request(), extra in message(), bytes in 0usize..10_000, calls in 0usize..5) {
            for send in [false, true] {
                let before = Ceiling::of_for(&req, send);
                let mut more = req.clone();
                more.messages.push(extra.clone());
                prop_assert!(Ceiling::of_for(&more, send).prompt_tokens() >= before.prompt_tokens());
                for finished in [true, false] {
                    let less = before.unreported(Arrived { bytes, calls, finished });
                    let more = before.unreported(Arrived { bytes: bytes + 1, calls: calls + 1, finished });
                    prop_assert!(more.output_tokens >= less.output_tokens);
                    prop_assert!(less.output_tokens >= bytes as u64, "what arrived is never undercounted");
                }
                let finished = before.unreported(Arrived { bytes, calls, finished: true });
                let cut = before.unreported(Arrived { bytes, calls, finished: false });
                prop_assert!(cut.output_tokens >= finished.output_tokens.max(before.output_tokens()));
            }
        }
    }
}
