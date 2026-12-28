//! Turning a call's JSON input into a tool's input struct.

use crate::error::ToolError;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Parses `input` into `T` (a `deny_unknown_fields` struct). `null` counts as `{}`, for tools
/// whose parameters are all optional; any other non-object is refused. An error about a parameter
/// that is missing says what the call did have: a model that believes it sent everything would only
/// send the same again.
pub(crate) fn parse<T: DeserializeOwned>(input: Value) -> Result<T, ToolError> {
    let input = match input {
        Value::Null => Value::Object(serde_json::Map::new()),
        Value::Object(_) => input,
        other => {
            return Err(ToolError::Input(format!(
                "expected a JSON object with the tool's parameters, got {}",
                kind(&other)
            )));
        }
    };
    let had: Vec<String> = input.as_object().into_iter().flat_map(|o| o.keys()).map(|k| format!("`{k}`")).collect();
    serde_json::from_value(input).map_err(|e| {
        let why = e.to_string();
        ToolError::Input(match had.as_slice() {
            _ if !why.contains("missing field") => why,
            [] => format!("{why}: the call arrived without any parameters, so send it once more with all of them"),
            had => format!("{why}: the call had only {}, so send it once more with all of them", had.join(", ")),
        })
    })
}

/// Whether the call asks a tool with many options to explain them (`help: true`) instead of doing
/// its work. Takes `help` out of the input.
pub(crate) fn asks_help(input: &mut Value) -> bool {
    let help = input.as_object_mut().and_then(|parameters| parameters.remove("help"));
    help.is_some_and(|help| help == true || help == "true")
}

/// `error`, naming the way to `tool`'s explanation of its options when the input was wrong.
pub(crate) fn or_help(error: ToolError, tool: &str) -> ToolError {
    match error {
        ToolError::Input(why) => {
            let why = why.trim_end_matches('.');
            ToolError::Input(format!("{why}. {tool} with only {{\"help\": true}} explains every option."))
        }
        other => other,
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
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
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Args {
        path: String,
        #[serde(default)]
        limit: Option<usize>,
    }

    #[test]
    fn parses_objects_and_names_what_is_wrong() {
        let args: Args = parse(json!({"path": "a", "limit": null})).unwrap();
        assert_eq!(args, Args { path: "a".to_owned(), limit: None });
        let msg = parse::<Args>(json!({"path": "a", "file": "b"})).unwrap_err().to_string();
        assert!(msg.starts_with("invalid input: unknown field `file`"), "{msg}");
        let msg = parse::<Args>(json!({})).unwrap_err().to_string();
        assert!(msg.contains("missing field `path`: the call arrived without any parameters"), "{msg}");
        let msg = parse::<Args>(json!({"limit": 3})).unwrap_err().to_string();
        assert!(msg.contains("missing field `path`: the call had only `limit`"), "{msg}");
        let msg = parse::<Args>(json!({"path": 3})).unwrap_err().to_string();
        assert!(msg.contains("invalid type"), "{msg}");
        let msg = parse::<Args>(json!("a")).unwrap_err().to_string();
        assert!(msg.contains("got a string"), "{msg}");
    }

    #[test]
    fn null_is_an_empty_object() {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Optional {
            #[serde(default)]
            depth: Option<usize>,
        }
        let args: Optional = parse(Value::Null).unwrap();
        assert!(args.depth.is_none());
    }
}
