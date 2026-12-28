//! A conversation with a model, independent of any provider's wire format: the provider client
//! turns a [`ChatRequest`] into its own request body and its stream into [`StreamEvent`]s.

use crate::picture::Picture;
use crate::tool::ToolSpec;
use serde::{Deserialize, Serialize};

/// One piece of a user message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    /// A picture a person attached: the request needs a model that takes pictures.
    Image {
        mime: String,
        data_base64: String,
    },
    /// A picture a tool made, laid out for one request (never stored in a user message: see
    /// [`ChatMessage::Tool`]). Its line of text stands next to it, so a request without it is
    /// still complete.
    Picture(Picture),
}

/// A tool call the model made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    /// The provider's id for the call; the tool result answers it.
    pub id: String,
    pub name: String,
    /// The arguments exactly as the model wrote them (a JSON object, if the model behaved).
    pub arguments: String,
}

/// One turn of the conversation. The system prompt is not a message: see
/// [`ChatRequest::system`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum ChatMessage {
    User {
        content: Vec<ContentPart>,
    },
    Assistant {
        /// The model's reasoning, sent back only to providers that ask for it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        call_id: String,
        content: String,
        /// The pictures the call returned. A provider's tool message is text, so a request shows
        /// them in a user message after the results (`andaime-agent` lays them out). Storing
        /// them here keeps a result and its pictures one row, whatever happens in between.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pictures: Vec<Picture>,
    },
}

impl ChatMessage {
    /// A user message with one text part.
    #[must_use]
    pub fn user_text(text: impl Into<String>) -> Self {
        Self::User { content: vec![ContentPart::Text { text: text.into() }] }
    }

    /// A tool's result with text only.
    #[must_use]
    pub fn tool_text(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::Tool { call_id: call_id.into(), content: content.into(), pictures: Vec::new() }
    }

    /// An assistant message with text only.
    #[must_use]
    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self::Assistant { reasoning: None, text: Some(text.into()), tool_calls: Vec::new() }
    }
}

/// Everything a model needs for one completion.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    /// The provider's model id.
    pub model: String,
    pub system: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// Whether the model must call a tool. `Auto` (the default) is not sent.
    #[serde(default, skip_serializing_if = "ToolChoice::is_auto")]
    pub tool_choice: ToolChoice,
}

/// Whether, and which, tool the model must call.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolChoice {
    /// The model decides.
    #[default]
    Auto,
    /// The model must call some tool: what a turn that stalled is retried with.
    Required,
    /// The model must call this tool.
    Tool { name: String },
}

impl ToolChoice {
    /// The default: the model decides.
    #[must_use]
    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// Why the model stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    /// A reason this client does not know.
    #[serde(other)]
    Other,
}

/// Tokens one completion used, as the provider reported them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Prompt tokens, cached ones included.
    #[serde(default)]
    pub input_tokens: u64,
    /// Completion tokens, reasoning included.
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    /// Prompt tokens served from the provider's cache.
    #[serde(default)]
    pub cache_read_tokens: u64,
}

impl Usage {
    /// Input plus output: what a tokens-per-minute budget counts.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Adds another completion's usage.
    pub fn accumulate(&mut self, other: &Usage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(other.cache_read_tokens);
    }
}

/// Who a request's tokens are booked to: the kind of session, or the part of the machine, that
/// sent it. The store counts each day's usage per role as well as per provider and model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageRole {
    Overseer,
    /// The owner's desk: it turns what needs the owner into short cards.
    Desk,
    /// The plan master.
    Plan,
    /// The audit master: the merge gate's audit and the audit clusters' agents.
    Audit,
    /// The research clusters' agents.
    Research,
    /// The build master. No session of its own calls a model yet.
    Build,
    /// The dispatch master. No session of its own calls a model yet.
    Dispatch,
    /// The watchdogs' votes.
    Watchdog,
    /// The builder agents.
    Worker,
    /// Compaction summaries, whoever's session they shorten.
    Summary,
    /// A request started outside any role's scope. Nothing in a run should book here: a row of
    /// it points at a call site that does not say whom it serves.
    Unattributed,
}

impl UsageRole {
    /// Every role, in the order tables list them.
    pub const ALL: [Self; 11] = [
        Self::Overseer,
        Self::Desk,
        Self::Plan,
        Self::Audit,
        Self::Research,
        Self::Build,
        Self::Dispatch,
        Self::Watchdog,
        Self::Worker,
        Self::Summary,
        Self::Unattributed,
    ];

    /// Its name, as stored and sent: the snake_case of the variant.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Overseer => "overseer",
            Self::Desk => "desk",
            Self::Plan => "plan",
            Self::Audit => "audit",
            Self::Research => "research",
            Self::Build => "build",
            Self::Dispatch => "dispatch",
            Self::Watchdog => "watchdog",
            Self::Worker => "worker",
            Self::Summary => "summary",
            Self::Unattributed => "unattributed",
        }
    }

    /// The role named `name`, if any.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == name)
    }
}

impl std::fmt::Display for UsageRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a streaming completion yields, in order. A stream ends with exactly one `Finish`, or with
/// an error.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    ReasoningDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    /// A new tool call; its arguments follow in `ToolCallArgsDelta`s with the same `index`.
    ToolCallStart {
        index: u32,
        id: String,
        name: String,
    },
    ToolCallArgsDelta {
        index: u32,
        delta: String,
    },
    Usage {
        usage: Usage,
    },
    Finish {
        reason: FinishReason,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_are_tagged_by_role_and_skip_empty_fields() {
        let v = serde_json::to_value(ChatMessage::assistant_text("hi")).unwrap();
        assert_eq!(v, json!({"role": "assistant", "text": "hi"}));
        let v = serde_json::to_value(ChatMessage::user_text("q")).unwrap();
        assert_eq!(v, json!({"role": "user", "content": [{"type": "text", "text": "q"}]}));
        let v = serde_json::to_value(ChatMessage::tool_text("c", "ok")).unwrap();
        assert_eq!(v, json!({"role": "tool", "call_id": "c", "content": "ok"}), "stored results keep their form");
        assert_eq!(serde_json::from_value::<ChatMessage>(v).unwrap(), ChatMessage::tool_text("c", "ok"));
    }

    #[test]
    fn tool_choice_auto_is_left_out() {
        let req = ChatRequest {
            model: "m".into(),
            system: String::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            max_tokens: None,
            temperature: None,
            tool_choice: ToolChoice::Auto,
        };
        let v = serde_json::to_value(&req).unwrap();
        assert!(v.get("tool_choice").is_none());
        let back: ChatRequest = serde_json::from_value(v).unwrap();
        assert_eq!(back.tool_choice, ToolChoice::Auto);
        let named = ToolChoice::Tool { name: "finish".into() };
        assert_eq!(serde_json::to_value(&named).unwrap(), json!({"type": "tool", "name": "finish"}));
    }

    #[test]
    fn unknown_finish_reasons_are_other() {
        let r: FinishReason = serde_json::from_value(json!("insufficient_system_resource")).unwrap();
        assert_eq!(r, FinishReason::Other);
    }

    #[test]
    fn usage_adds_up_and_saturates() {
        let mut u = Usage { input_tokens: 10, output_tokens: 5, reasoning_tokens: 2, cache_read_tokens: 4 };
        u.accumulate(&Usage { input_tokens: u64::MAX, ..Usage::default() });
        assert_eq!(u.input_tokens, u64::MAX);
        assert_eq!(u.total(), u64::MAX);
        assert_eq!(u.output_tokens, 5);
    }

    #[test]
    fn usage_roles_are_named_as_they_serialize() {
        for role in UsageRole::ALL {
            assert_eq!(serde_json::to_value(role).unwrap(), json!(role.as_str()));
            assert_eq!(UsageRole::from_name(role.as_str()), Some(role));
            assert_eq!(role.to_string(), role.as_str());
        }
        assert_eq!(UsageRole::from_name("builder"), None);
    }

    #[test]
    fn requests_round_trip() {
        let req = ChatRequest {
            model: "m".into(),
            system: "s".into(),
            messages: vec![
                ChatMessage::user_text("q"),
                ChatMessage::Assistant {
                    reasoning: Some("r".into()),
                    text: None,
                    tool_calls: vec![ToolCall { id: "c1".into(), name: "read".into(), arguments: "{}".into() }],
                },
                ChatMessage::tool_text("c1", "ok"),
                ChatMessage::Tool {
                    call_id: "c2".into(),
                    content: "seen".into(),
                    pictures: vec![Picture::new("/", "image/jpeg", "AA")],
                },
                ChatMessage::User { content: vec![ContentPart::Picture(Picture::new("/", "image/jpeg", "AA"))] },
            ],
            tools: vec![ToolSpec { name: "read".into(), description: "d".into(), parameters: json!({}) }],
            max_tokens: Some(100),
            temperature: None,
            tool_choice: ToolChoice::Required,
        };
        let back: ChatRequest = serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(back, req);
    }
}
