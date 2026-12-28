//! The panel's embedded demo data, served for `?demo=1`.

use crate::panel::ApiError;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// The panel's demo data, `{ "page": ..., "details": { "<id>": ... } }` (`panel/demo/*.json`),
/// served for `?demo=1`.
pub(super) const DEMO_AGENTS: &str = include_str!("../../../../../panel/demo/agents.json");
pub(super) const DEMO_TASKS: &str = include_str!("../../../../../panel/demo/tasks.json");

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Demo {
    pub(super) page: Value,
    pub(super) details: HashMap<String, Value>,
}

/// The panel's demo file, parsed; empty if there is none.
pub(super) fn demo_data(text: &str) -> Demo {
    if text.is_empty() {
        return Demo::default();
    }
    serde_json::from_str(text).unwrap_or_else(|e| {
        tracing::error!(error = %e, "the embedded demo data is not valid");
        Demo::default()
    })
}

pub(super) fn demo_page(text: &str, empty: &impl Serialize) -> Json<Value> {
    let d = demo_data(text);
    Json(if d.page.is_null() { serde_json::to_value(empty).unwrap_or(Value::Null) } else { d.page })
}

pub(super) fn demo_detail(text: &str, id: &str, what: &'static str) -> Result<Json<Value>, ApiError> {
    demo_data(text).details.remove(id).map(Json).ok_or(ApiError::NotFound(what))
}

#[cfg(test)]
mod tests {
    use super::super::views::AgentsPage;
    use super::*;
    use serde_json::json;

    #[test]
    fn demo_data_without_a_file_is_empty() {
        let d = demo_data("");
        assert!(d.page.is_null() && d.details.is_empty());
        let d = demo_data(r#"{"page": {"counts": {}}, "details": {"a": {"id": "a"}}}"#);
        assert_eq!(d.details["a"]["id"], "a");
        assert_eq!(demo_page("", &AgentsPage::default()).0["agents"], json!([]));
    }
}
