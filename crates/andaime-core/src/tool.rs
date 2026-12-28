//! Tools as the model sees them: a declaration and a result.

use crate::picture::Picture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A tool as offered to a model: its name, what it does, and a JSON Schema for its arguments.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// A JSON Schema object describing the arguments.
    pub parameters: Value,
}

/// How a command's output says that programs it had started were still running at its end, up to where it may
/// name the greediest of them: `; the greediest of them: node (562 s of processor time, 4727 MB)]`, or `]`.
pub const LEFT_RUNNING: &str = "[processes the command left running in the background were killed";

/// What a tool call returned. A failed call is still an output (`is_error`): the model reads the
/// message and decides what to do next.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    /// Exactly what the model sees.
    pub content: String,
    #[serde(default)]
    pub is_error: bool,
    /// The content was cut to fit the output limit.
    #[serde(default)]
    pub truncated: bool,
    /// Structured details for people, not the model: exit code, line counts, a diff.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub metadata: Value,
    /// Pictures the model sees after the call's text, in order. A peer that does not know the
    /// field ignores it, and the text stands on its own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Picture>,
}

impl ToolOutput {
    #[must_use]
    pub fn ok(content: impl Into<String>) -> Self {
        Self { content: content.into(), ..Self::default() }
    }

    #[must_use]
    pub fn error(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: true, ..Self::default() }
    }

    #[must_use]
    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = metadata;
        self
    }

    #[must_use]
    pub fn with_images(mut self, images: Vec<Picture>) -> Self {
        self.images = images;
        self
    }

    #[must_use]
    pub fn truncated(mut self, truncated: bool) -> Self {
        self.truncated = truncated;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn metadata_is_left_out_when_empty_and_defaults_when_missing() {
        let out = ToolOutput::ok("hi");
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v, json!({"content": "hi", "is_error": false, "truncated": false}));
        let back: ToolOutput = serde_json::from_value(json!({"content": "x"})).unwrap();
        assert_eq!(back, ToolOutput::ok("x"));
    }

    #[test]
    fn pictures_are_left_out_when_there_are_none() {
        let out = ToolOutput::ok("seen").with_images(vec![Picture::new("/", "image/png", "AA")]);
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v["images"], json!([{"label": "/", "mime": "image/png", "data_base64": "AA"}]));
        assert_eq!(serde_json::from_value::<ToolOutput>(v).unwrap(), out);
    }

    #[test]
    fn builders_set_their_fields() {
        let out = ToolOutput::error("no").with_metadata(json!({"exit_code": 2})).truncated(true);
        assert!(out.is_error && out.truncated);
        assert_eq!(out.metadata["exit_code"], 2);
    }
}
