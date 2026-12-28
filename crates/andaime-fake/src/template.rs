//! `{{name}}` templates in replies. A `{{` without a closing `}}` is literal text; a closed one
//! must hold a name of letters, digits and `_` (spaces around it are allowed).

use serde_json::Value;
use std::collections::HashMap;

/// The values a reply may use.
pub(crate) type Vars = HashMap<String, String>;

/// The names every reply may use.
pub(crate) const BUILT_INS: &[&str] = &["model", "turn", "request", "rule", "n"];

#[derive(Debug, PartialEq, Eq)]
enum Piece<'a> {
    Text(&'a str),
    Var(&'a str),
}

/// Splits `s` into text and variables; `Err` names a bad placeholder.
fn pieces(s: &str) -> Result<Vec<Piece<'_>>, String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(open) = rest.find("{{") {
        let after = rest.get(open + 2..).unwrap_or_default();
        let Some(close) = after.find("}}") else { break };
        let name = after.get(..close).unwrap_or_default().trim();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(format!("{{{{{name}}}}} is not a template value: use {{{{name}}}} with letters, digits and _"));
        }
        if open > 0 {
            out.push(Piece::Text(rest.get(..open).unwrap_or_default()));
        }
        out.push(Piece::Var(name));
        rest = after.get(close + 2..).unwrap_or_default();
    }
    if !rest.is_empty() {
        out.push(Piece::Text(rest));
    }
    Ok(out)
}

/// Checks that every placeholder of `s` names one of `known`.
pub(crate) fn check(s: &str, known: &[String]) -> Result<(), String> {
    for piece in pieces(s)? {
        if let Piece::Var(name) = piece
            && !known.iter().any(|k| k == name)
        {
            return Err(format!("{{{{{name}}}}} is not known here; the known values are {}", known.join(", ")));
        }
    }
    Ok(())
}

/// Checks every string inside a JSON value.
pub(crate) fn check_value(value: &Value, known: &[String]) -> Result<(), String> {
    match value {
        Value::String(s) => check(s, known),
        Value::Array(items) => items.iter().try_for_each(|v| check_value(v, known)),
        Value::Object(map) => map.values().try_for_each(|v| check_value(v, known)),
        _ => Ok(()),
    }
}

/// `s` with its placeholders filled in. A value a regex group did not capture is empty.
pub(crate) fn render(s: &str, vars: &Vars) -> String {
    let Ok(pieces) = pieces(s) else { return s.to_owned() };
    let mut out = String::with_capacity(s.len());
    for piece in pieces {
        match piece {
            Piece::Text(t) => out.push_str(t),
            Piece::Var(name) => out.push_str(vars.get(name).map_or("", String::as_str)),
        }
    }
    out
}

/// Every string inside `value` rendered.
pub(crate) fn render_value(value: &Value, vars: &Vars) -> Value {
    match value {
        Value::String(s) => Value::String(render(s, vars)),
        Value::Array(items) => Value::Array(items.iter().map(|v| render_value(v, vars)).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), render_value(v, vars))).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn vars() -> Vars {
        [("task", "T-7"), ("model", "m")].into_iter().map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
    }

    #[test]
    fn placeholders_are_filled_in() {
        assert_eq!(render("Task {{task}} on {{ model }}.", &vars()), "Task T-7 on m.");
        assert_eq!(render("{{task}}{{task}}", &vars()), "T-7T-7");
        assert_eq!(render("no placeholders", &vars()), "no placeholders");
        assert_eq!(render("{{missing}}!", &vars()), "!");
        assert_eq!(render("open {{ only", &vars()), "open {{ only");
        assert_eq!(
            render_value(&json!({"path": "src/{{task}}.py", "n": 1, "list": ["{{model}}"]}), &vars()),
            json!({"path": "src/T-7.py", "n": 1, "list": ["m"]})
        );
    }

    #[test]
    fn unknown_or_bad_placeholders_are_errors() {
        let known = vec!["task".to_owned()];
        assert!(check("{{task}}", &known).is_ok());
        let e = check("{{tsak}}", &known).unwrap_err();
        assert!(e.contains("{{tsak}}") && e.contains("task"), "{e}");
        assert!(check("{{task-id}}", &known).unwrap_err().contains("letters"));
        assert!(check("{{}}", &known).is_err());
        assert!(check_value(&json!({"a": ["{{nope}}"]}), &known).is_err());
    }
}
