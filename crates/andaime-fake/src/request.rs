//! The parts of a chat-completions request the rules match on. Parsing is lenient, as a real
//! provider's is: unknown fields are ignored, and content may be a string or a list of parts.

use crate::script::Role;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
struct Body {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    messages: Vec<Message>,
    #[serde(default)]
    tools: Vec<Tool>,
    #[serde(default)]
    tool_choice: Option<Value>,
    #[serde(default)]
    stream: Option<bool>,
    #[serde(default)]
    stream_options: Option<StreamOptions>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    max_completion_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct Message {
    role: String,
    #[serde(default)]
    content: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct Tool {
    #[serde(default)]
    function: Option<Function>,
}

#[derive(Debug, Deserialize)]
struct Function {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StreamOptions {
    #[serde(default)]
    include_usage: bool,
}

/// One request, as the rules see it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct View {
    pub(crate) model: String,
    /// Every system (or developer) message, joined by blank lines.
    pub(crate) system: String,
    pub(crate) first_user: Option<String>,
    pub(crate) last_user: Option<String>,
    pub(crate) last_tool: Option<String>,
    pub(crate) last_role: Option<Role>,
    /// Assistant messages so far.
    pub(crate) turn: u32,
    /// The names of the tools offered.
    pub(crate) tools: Vec<String>,
    /// `tool_choice` forces a call: `required`, or a named function.
    pub(crate) forced: bool,
    pub(crate) stream: bool,
    pub(crate) include_usage: bool,
    pub(crate) max_tokens: Option<u32>,
    /// A rough count: the body's bytes over four.
    pub(crate) prompt_tokens: u64,
}

impl View {
    /// Reads a request body. The error is the message for a 400.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        let body: Body = serde_json::from_slice(bytes).map_err(|e| format!("the body is not valid JSON: {e}"))?;
        let model = body.model.filter(|m| !m.trim().is_empty()).ok_or("you must provide a model parameter")?;
        if body.messages.is_empty() {
            return Err("messages: must not be empty".into());
        }
        let mut view = Self {
            model,
            tools: body.tools.into_iter().filter_map(|t| t.function.and_then(|f| f.name)).collect(),
            forced: body.tool_choice.as_ref().is_some_and(forces_a_call),
            stream: body.stream.unwrap_or(false),
            include_usage: body.stream_options.is_some_and(|o| o.include_usage),
            max_tokens: body.max_completion_tokens.or(body.max_tokens),
            prompt_tokens: u64::try_from(bytes.len()).unwrap_or(u64::MAX).div_ceil(4),
            ..Self::default()
        };
        let mut system = Vec::new();
        for message in &body.messages {
            let text = message.content.as_ref().map(text_of).unwrap_or_default();
            let role = match message.role.as_str() {
                "system" | "developer" => {
                    system.push(text);
                    Role::System
                }
                "user" => {
                    if view.first_user.is_none() {
                        view.first_user = Some(text.clone());
                    }
                    view.last_user = Some(text);
                    Role::User
                }
                "assistant" => {
                    view.turn = view.turn.saturating_add(1);
                    Role::Assistant
                }
                "tool" => {
                    view.last_tool = Some(text);
                    Role::Tool
                }
                other => return Err(format!("messages: unknown role {other:?}")),
            };
            view.last_role = Some(role);
        }
        view.system = system.join("\n\n");
        Ok(view)
    }
}

/// `"required"`, or `{"type": "function", "function": {"name": ...}}`.
fn forces_a_call(choice: &Value) -> bool {
    match choice {
        Value::String(s) => s == "required",
        Value::Object(o) => o.get("type").and_then(Value::as_str) == Some("function"),
        _ => false,
    }
}

/// A message's text: the string, or its text parts joined by newlines.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(body: &Value) -> Result<View, String> {
        View::parse(body.to_string().as_bytes())
    }

    #[test]
    fn the_parts_rules_match_on() {
        let view = parse(&json!({
            "model": "m",
            "messages": [
                {"role": "system", "content": "charter"},
                {"role": "system", "content": "role card"},
                {"role": "user", "content": [{"type": "text", "text": "Task T-7"}, {"type": "image_url", "image_url": {"url": "data:"}}]},
                {"role": "assistant", "content": null, "tool_calls": [{"id": "c", "type": "function", "function": {"name": "read", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c", "content": "file text"}
            ],
            "tools": [{"type": "function", "function": {"name": "read"}}, {"type": "function", "function": {"name": "write"}}],
            "tool_choice": "required",
            "stream": true,
            "stream_options": {"include_usage": true},
            "max_tokens": 99
        }))
        .unwrap();
        assert_eq!(view.model, "m");
        assert_eq!(view.system, "charter\n\nrole card");
        assert_eq!(view.last_user.as_deref(), Some("Task T-7"));
        assert_eq!(view.first_user, view.last_user);
        assert_eq!(view.last_tool.as_deref(), Some("file text"));
        assert_eq!(view.last_role, Some(Role::Tool));
        assert_eq!(view.turn, 1);
        assert_eq!(view.tools, ["read", "write"]);
        assert!(view.forced && view.stream && view.include_usage);
        assert_eq!(view.max_tokens, Some(99));
        assert!(view.prompt_tokens > 50);
    }

    #[test]
    fn defaults_follow_the_openai_api() {
        let view = parse(&json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]})).unwrap();
        assert!(!view.stream && !view.include_usage && !view.forced);
        assert_eq!(view.turn, 0);
        assert_eq!(view.last_role, Some(Role::User));
        let named = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}],
            "tool_choice": {"type": "function", "function": {"name": "read"}}, "max_completion_tokens": 5, "max_tokens": 9});
        let view = parse(&named).unwrap();
        assert!(view.forced);
        assert_eq!(view.max_tokens, Some(5), "max_completion_tokens wins");
        let auto = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}], "tool_choice": "auto"});
        assert!(!parse(&auto).unwrap().forced);
    }

    #[test]
    fn bad_requests_are_refused_with_a_reason() {
        assert!(View::parse(b"{not json").unwrap_err().contains("not valid JSON"));
        assert!(parse(&json!({"messages": [{"role": "user", "content": "x"}]})).unwrap_err().contains("model"));
        assert!(parse(&json!({"model": "m", "messages": []})).unwrap_err().contains("messages"));
        assert!(parse(&json!({"model": "m", "messages": [{"role": "robot"}]})).unwrap_err().contains("robot"));
    }
}
