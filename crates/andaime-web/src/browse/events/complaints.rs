//! What the page complains of: exceptions, console errors and requests that failed.

use crate::browse::{Driver, shorten_line, text};
use crate::cdp::Transport;
use serde_json::Value;

/// The most console errors or failed requests kept per call.
const MAX_PAGE_ERRORS: usize = 10;
/// The longest console or request error message kept.
const MAX_ERROR_CHARS: usize = 300;

impl<'g, T: Transport> Driver<'g, T> {
    pub(super) fn on_exception(&mut self, params: &Value) {
        let details = params.get("exceptionDetails").cloned().unwrap_or(Value::Null);
        let desc = details
            .pointer("/exception/description")
            .and_then(Value::as_str)
            .or_else(|| details.get("text").and_then(Value::as_str))
            .unwrap_or("an uncaught exception");
        let first = desc.lines().next().unwrap_or(desc).trim();
        self.note_console_error(&with_place(first, &details));
    }

    pub(super) fn on_console(&mut self, params: &Value) {
        let kind = text(params, "type");
        if kind == "error" || kind == "assert" {
            let args = params.get("args").and_then(Value::as_array).cloned().unwrap_or_default();
            let joined: Vec<String> = args.iter().map(text_of_arg).filter(|s| !s.is_empty()).collect();
            let body = if joined.is_empty() { "console error".to_owned() } else { joined.join(" ") };
            self.note_console_error(&format!("console.{kind}: {body}"));
        }
    }

    pub(super) fn on_log(&mut self, params: &Value) {
        let entry = params.get("entry").cloned().unwrap_or(Value::Null);
        let message = text(&entry, "text").trim();
        if !text(&entry, "level").eq_ignore_ascii_case("error") || message.is_empty() {
            return;
        }
        self.note_console_error(&with_place(message, &entry));
    }

    /// Keeps what a request asks for: when it fails, the browser only says its id.
    pub(super) fn on_request(&mut self, params: &Value) {
        let id = text(params, "requestId").to_owned();
        let url = params.pointer("/request/url").and_then(Value::as_str).unwrap_or_default().to_owned();
        let method = params.pointer("/request/method").and_then(Value::as_str).unwrap_or("GET");
        if !id.is_empty() && !url.is_empty() {
            if self.requests.len() >= 256 {
                self.requests.clear();
            }
            self.requests.insert(id, format!("{method} {}", shorten_line(&url, 160)));
        }
    }

    pub(super) fn on_response(&mut self, params: &Value) {
        let status = params.pointer("/response/status").and_then(Value::as_u64).unwrap_or(0);
        if status >= 400 {
            let url = params.pointer("/response/url").and_then(Value::as_str).unwrap_or_default();
            self.note_failed_request(&format!("HTTP {status} {}", shorten_line(url, 160)));
        }
    }

    pub(super) fn on_loading_failed(&mut self, params: &Value) {
        let id = text(params, "requestId");
        let reason = text(params, "errorText");
        if !reason.is_empty() && reason != "net::ERR_ABORTED" {
            let what = self.requests.remove(id).unwrap_or_else(|| format!("request {id}"));
            self.note_failed_request(&format!("{what}: {reason}"));
        }
    }

    fn note_console_error(&mut self, message: &str) {
        self.out.console_error_count = self.out.console_error_count.saturating_add(1);
        if self.out.console_errors.len() < MAX_PAGE_ERRORS {
            self.out.console_errors.push(shorten_line(message, MAX_ERROR_CHARS));
        }
    }

    fn note_failed_request(&mut self, message: &str) {
        self.out.failed_request_count = self.out.failed_request_count.saturating_add(1);
        if self.out.failed_requests.len() < MAX_PAGE_ERRORS {
            self.out.failed_requests.push(shorten_line(message, MAX_ERROR_CHARS));
        }
    }
}

/// `message` with the file and the line that the browser names in `said`. It counts lines from 0.
fn with_place(message: &str, said: &Value) -> String {
    let line = said.get("lineNumber").and_then(Value::as_u64).map(|line| line + 1);
    match (text(said, "url"), line) {
        ("", _) => message.to_owned(),
        (url, Some(line)) => format!("{message} ({url}:{line})"),
        (url, None) => format!("{message} ({url})"),
    }
}

/// An argument of a console call as the console shows it.
fn text_of_arg(arg: &Value) -> String {
    arg.get("value")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .or_else(|| arg.get("description").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default()
}
