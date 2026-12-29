//! What a panel sends over its socket, read under one size cap.

use serde_json::{Value, json};

/// The longest client text frame accepted on the live socket, by every frame kind; longer ones
/// are ignored. One cap for watch, subscribe, unsubscribe and request keeps the socket's memory
/// bounded no matter which consumer reads the frame.
pub const MAX_CLIENT_MESSAGE: usize = 64 * 1024;

/// A client message the live socket understands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientMsg {
    /// A `watch` frame: the page name and the selected detail. Page names that are not one of
    /// the five pages still arrive here; the Agents, Tasks and Overview pages are checked by the
    /// run's watcher, and the five pages by the pages watcher.
    Watch {
        project: Option<String>,
        page: String,
        detail: Option<String>,
    },
    Subscribe {
        project: Option<String>,
        id: String,
        what: String,
        target: Option<String>,
    },
    Unsubscribe {
        project: Option<String>,
        id: String,
    },
    Request {
        project: Option<String>,
        id: String,
        op: String,
        args: Value,
    },
    /// Whether somebody sees the panel: its tab is in front and no window covers it.
    Visible {
        on: bool,
    },
    Ping,
}

/// Reads one client message; malformed, oversized and unknown messages are ignored.
#[must_use]
pub fn parse_client(text: &str) -> Option<ClientMsg> {
    if text.len() > MAX_CLIENT_MESSAGE {
        return None;
    }
    let value: Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;
    let project = match obj.get("project") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return None,
    };
    match obj.get("type")?.as_str()? {
        "watch" => {
            let page = match obj.get("page") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(_) => return None,
            };
            let detail = match obj.get("detail") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return None,
            };
            Some(ClientMsg::Watch { project, page, detail })
        }
        "subscribe" => {
            let id = obj.get("id")?.as_str()?.to_owned();
            let what = obj.get("what")?.as_str()?.to_owned();
            let target = match what.as_str() {
                "agent" => obj.get("agent").and_then(Value::as_str).map(str::to_owned),
                "worker" => obj.get("worker").and_then(Value::as_str).map(str::to_owned),
                _ => None,
            };
            Some(ClientMsg::Subscribe { project, id, what, target })
        }
        "unsubscribe" => Some(ClientMsg::Unsubscribe { project, id: obj.get("id")?.as_str()?.to_owned() }),
        "request" => {
            let id = obj.get("id")?.as_str()?.to_owned();
            let op = obj.get("op").and_then(Value::as_str).unwrap_or_default().to_owned();
            let args = match obj.get("args") {
                None | Some(Value::Null) => json!({}),
                Some(v) => v.clone(),
            };
            Some(ClientMsg::Request { project, id, op, args })
        }
        "visible" => Some(ClientMsg::Visible { on: obj.get("on")?.as_bool()? }),
        "ping" => Some(ClientMsg::Ping),
        _ => None,
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
