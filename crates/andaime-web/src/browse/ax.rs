//! The page as its accessibility tree shows it, with a short name for each part one can act on.

use super::{BrowseError, Driver, MAX_AX_NODES, shorten_line};
use crate::cdp::Transport;
use serde_json::{Value, json};
use std::collections::HashMap;

/// One node of an accessibility snapshot. `id` is a stable reference (`e1`, `e2`, ...) for the
/// call: an action may use it as its target.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AxNode {
    pub id: String,
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    /// State names such as `checked`, `disabled`, `expanded`, `selected`, `level=2`.
    pub properties: Vec<String>,
    /// The backend node id, for resolving an action by ref.
    pub backend_id: Option<i64>,
}

impl<'g, T: Transport> Driver<'g, T> {
    /// Takes an accessibility snapshot of the main page, assigning refs `e1`, `e2`, ... that later
    /// actions in the same call can use. `report` also stores it as the outcome's snapshot; refs
    /// alone are updated either way.
    pub(super) async fn snapshot_ax(&mut self, report: bool) -> Result<(), BrowseError> {
        let session = self.session.clone();
        let _ = self.call(Some(&session), "Accessibility.enable", json!({})).await;
        let tree = self.call(Some(&session), "Accessibility.getFullAXTree", json!({})).await?;
        let nodes = tree.get("nodes").and_then(Value::as_array).cloned().unwrap_or_default();
        let max = u32::try_from(MAX_AX_NODES).unwrap_or(u32::MAX);
        let mut out = Vec::new();
        let mut refs = HashMap::new();
        let mut counter = 0u32;
        let mut truncated = false;
        for node in &nodes {
            if node.get("ignored").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let role = node.pointer("/role/value").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
            if role.is_empty() || noise_role(&role) {
                continue;
            }
            let name = node.pointer("/name/value").and_then(Value::as_str).unwrap_or("").trim().to_owned();
            let value = ax_value(node);
            let properties = ax_properties(node);
            if name.is_empty()
                && value.is_none()
                && properties.is_empty()
                && !landmark_role(&role)
                && !interactive_role(&role)
            {
                continue;
            }
            if counter >= max {
                truncated = true;
                break;
            }
            counter += 1;
            let id = format!("e{counter}");
            let backend = node.get("backendDOMNodeId").and_then(Value::as_i64);
            if let Some(backend) = backend {
                refs.insert(id.clone(), backend);
            }
            out.push(AxNode { id, role, name, value, properties, backend_id: backend });
        }
        self.refs = refs;
        self.ax_nodes = out;
        if report {
            self.out.ax = self.ax_nodes.clone();
            self.out.ax_truncated = truncated;
        }
        Ok(())
    }

    /// Finds a node by accessibility role and name in the latest snapshot.
    pub(super) fn find_ax(&self, role: &str, name: &str) -> Result<AxNode, String> {
        let role = role.trim().to_ascii_lowercase();
        let wanted = normalize_space(name);
        if wanted.is_empty() {
            return Err("click_ax needs a non-empty name".to_owned());
        }
        if let Some(node) = self.ax_nodes.iter().find(|n| n.role == role && normalize_space(&n.name) == wanted) {
            return Ok(node.clone());
        }
        let contains: Vec<&AxNode> =
            self.ax_nodes.iter().filter(|n| n.role == role && normalize_space(&n.name).contains(&wanted)).collect();
        match contains.len() {
            1 => contains.first().map(|n| (*n).clone()).ok_or_else(|| "no matching element".to_owned()),
            0 => Err(format!("no {role} named \"{name}\" was found in the accessibility snapshot")),
            count => Err(format!("{count} {role}s match \"{name}\"; use a CSS selector or a more exact name")),
        }
    }
}

fn normalize_space(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

fn noise_role(role: &str) -> bool {
    matches!(
        role,
        "none" | "generic" | "statictext" | "inlinetextbox" | "rootwebarea" | "ignored" | "linebreak" | "paragraph"
    )
}

fn landmark_role(role: &str) -> bool {
    matches!(
        role,
        "heading"
            | "navigation"
            | "main"
            | "form"
            | "region"
            | "banner"
            | "contentinfo"
            | "complementary"
            | "dialog"
            | "alert"
            | "status"
            | "table"
            | "list"
            | "toolbar"
            | "search"
    )
}

fn interactive_role(role: &str) -> bool {
    matches!(
        role,
        "link"
            | "button"
            | "checkbox"
            | "radio"
            | "switch"
            | "textbox"
            | "searchbox"
            | "combobox"
            | "listbox"
            | "option"
            | "menuitem"
            | "menuitemcheckbox"
            | "menuitemradio"
            | "tab"
            | "slider"
            | "spinbutton"
            | "treeitem"
    )
}

fn ax_value(node: &Value) -> Option<String> {
    match node.pointer("/value/value")? {
        Value::String(s) if !s.trim().is_empty() => Some(shorten_line(s, 120)),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn ax_properties(node: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(properties) = node.get("properties").and_then(Value::as_array) else { return out };
    for property in properties {
        let Some(name) = property.get("name").and_then(Value::as_str) else { continue };
        let value = property.pointer("/value/value");
        match (name, value) {
            ("checked", Some(Value::Bool(true))) => out.push("checked".to_owned()),
            ("checked", Some(Value::String(s))) if s == "mixed" => out.push("checked=mixed".to_owned()),
            ("pressed", Some(Value::String(s))) if s == "mixed" => out.push("pressed=mixed".to_owned()),
            ("level", Some(Value::Number(n))) => out.push(format!("level={n}")),
            (
                "disabled" | "expanded" | "focused" | "selected" | "required" | "invalid" | "modal" | "readonly",
                Some(Value::Bool(true)),
            ) => out.push(name.to_owned()),
            ("expanded" | "selected" | "pressed", Some(Value::Bool(false))) => {
                out.push(format!("{name}=false"));
            }
            _ => {}
        }
    }
    out
}
