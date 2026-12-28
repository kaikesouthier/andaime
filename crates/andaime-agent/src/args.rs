//! Tool-call arguments: parsing what the model wrote, repairing its common mistakes, and the
//! error the model sees when there is nothing to repair.
//!
//! Adapted from Codado (`codado-tools/src/args.rs` and `parse_arguments` in
//! `codado-daemon/src/turn.rs`).

use serde_json::{Map, Value};

/// Parses a call's arguments into a JSON object. A JSON object inside a string or inside its own
/// `arguments`, code fences around it, trailing text after it and a quote left at a path are repaired.
/// The error is written for the model.
///
/// # Errors
/// The arguments are not one JSON object, even after repair.
pub fn parse(tool: &str, raw: &str) -> Result<Value, String> {
    let mut args = object(tool, raw)?;
    for wrapper in ["arguments", "parameters"] {
        if let Some(inner) = args.as_object_mut().filter(|a| a.len() == 1).and_then(|a| a.get_mut(wrapper))
            && inner.is_object()
        {
            args = inner.take();
        }
    }
    for name in PATHS {
        if let Some(Value::String(path)) = args.get_mut(name) {
            let bare = path.trim_matches('"');
            if bare.len() < path.len() && !bare.is_empty() {
                *path = bare.to_owned();
            }
        }
    }
    Ok(args)
}

/// How the tools and the models call the path of a call.
const PATHS: [&str; 3] = ["path", "file_path", "filePath"];

fn object(tool: &str, raw: &str) -> Result<Value, String> {
    let mut text = raw.trim();
    if text.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    if let Some(inner) = strip_code_fence(text) {
        text = inner.trim();
    }
    let value = match serde_json::from_str::<Value>(text) {
        Ok(v) => v,
        Err(full) => {
            let mut stream = serde_json::Deserializer::from_str(text).into_iter::<Value>();
            match stream.next() {
                Some(Ok(v)) if v.is_object() => v,
                _ if full.is_eof() => {
                    return Err(format!(
                        "Error: the arguments for `{tool}` are truncated. Call the tool again with a complete, \
                         valid JSON object; split very large content into smaller steps."
                    ));
                }
                _ => {
                    return Err(format!(
                        "Error: the arguments for `{tool}` are not valid JSON ({full}). Call the tool again with \
                         one complete JSON object matching its schema."
                    ));
                }
            }
        }
    };
    match value {
        Value::Object(_) => Ok(value),
        Value::Null => Ok(Value::Object(Map::new())),
        Value::String(s) => match serde_json::from_str::<Value>(s.trim()) {
            Ok(inner @ Value::Object(_)) => Ok(inner),
            _ => Err(format!("Error: the arguments for `{tool}` must be a JSON object, got a string.")),
        },
        other => Err(format!("Error: the arguments for `{tool}` must be a JSON object, got {}.", kind(&other))),
    }
}

/// The arguments to send back in the conversation: what the model wrote when it is valid JSON,
/// else the repaired object, else `{}`. Some providers reject a history with invalid JSON.
#[must_use]
pub fn echo(raw: &str, parsed: Option<&Value>) -> String {
    if serde_json::from_str::<Value>(raw).is_ok_and(|v| v.is_object()) {
        return raw.to_owned();
    }
    parsed.map_or_else(|| "{}".to_owned(), Value::to_string)
}

fn strip_code_fence(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("```")?;
    let rest = rest.split_once('\n').map_or(rest, |(_, body)| body);
    Some(rest.trim_end().strip_suffix("```").unwrap_or(rest))
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn valid_objects_pass_and_empty_is_an_empty_object() {
        assert_eq!(parse("read", r#"{"path":"a"}"#).unwrap(), json!({"path": "a"}));
        assert_eq!(parse("list", "  ").unwrap(), json!({}));
        assert_eq!(parse("list", "null").unwrap(), json!({}));
    }

    #[test]
    fn common_mistakes_are_repaired() {
        assert_eq!(parse("read", "```json\n{\"path\":\"a\"}\n```").unwrap(), json!({"path": "a"}));
        assert_eq!(parse("read", r#""{\"path\":\"a\"}""#).unwrap(), json!({"path": "a"}));
        assert_eq!(parse("read", r#"{"path":"a"} and then"#).unwrap(), json!({"path": "a"}));
        assert_eq!(parse("read", r#"{"arguments":{"path":"a"}}"#).unwrap(), json!({"path": "a"}));
        assert_eq!(parse("read", r#"{"path":"a.py\""}"#).unwrap(), json!({"path": "a.py"}));
        assert_eq!(parse("read", r#"{"file_path":"\"src/a.py"}"#).unwrap(), json!({"file_path": "src/a.py"}));
        // What a tool means by them is its own.
        let two = r#"{"arguments":{"path":"a"},"tool":"read"}"#;
        assert_eq!(parse("call", two).unwrap(), json!({"arguments": {"path": "a"}, "tool": "read"}));
        assert_eq!(parse("note", r#"{"body":"say \"hi\""}"#).unwrap(), json!({"body": "say \"hi\""}));
    }

    #[test]
    fn the_rest_goes_back_to_the_model() {
        let e = parse("write", r#"{"path":"a","content":"x"#).unwrap_err();
        assert!(e.contains("truncated"), "{e}");
        let e = parse("read", "[1, 2]").unwrap_err();
        assert!(e.contains("got an array"), "{e}");
        let e = parse("read", "path: a").unwrap_err();
        assert!(e.contains("not valid JSON"), "{e}");
    }

    #[test]
    fn echo_keeps_valid_json_and_replaces_the_rest() {
        assert_eq!(echo(r#"{"a":1}"#, None), r#"{"a":1}"#);
        assert_eq!(echo("```{\"a\":1}```", Some(&json!({"a": 1}))), r#"{"a":1}"#);
        assert_eq!(echo("{oops", None), "{}");
    }
}
