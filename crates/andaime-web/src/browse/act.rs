//! The actions of a call: click, type, hover, tick, choose and press, with real input events.

mod element;
mod key;

use super::scripts::{FIELD_JS, REF_FIELD_JS};
use super::{Action, BrowseError, Driver, MAX_TYPED, MAX_WAIT, js_string, num, shorten_line};
use crate::cdp::Transport;
use element::ref_key;
use key::key_press;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

/// What became of an action: `Ok(Err(why))` when it could not be done on this page.
type Acted = Result<Result<(), String>, BrowseError>;

impl<'g, T: Transport> Driver<'g, T> {
    /// Runs one action.
    pub(super) async fn act(&mut self, action: &Action, timeout: Duration) -> Acted {
        match action {
            Action::Click(target) => self.click(target, timeout).await,
            Action::ClickAx { role, name } => self.click_ax(role, name, timeout).await,
            Action::Hover(target) => self.hover(target).await,
            Action::Check { target, checked } => self.check(target, *checked, timeout).await,
            Action::Select { target, value, label } => {
                self.choose(target, value.as_deref(), label.as_deref(), timeout).await
            }
            Action::Key(key) => self.press(key, timeout).await,
            Action::Type { selector, text, submit } => self.type_into(selector, text, *submit, timeout).await,
            Action::Scroll { to_bottom } => self.scroll(*to_bottom, timeout).await,
            Action::Wait(time) => {
                let time = (*time).min(MAX_WAIT);
                self.pump_until(Instant::now() + time, |_| false).await?;
                self.out.notes.push(format!("waited {} ms", time.as_millis()));
                Ok(Ok(()))
            }
            Action::WaitFor(selector) => {
                if !self.wait_for(selector, MAX_WAIT).await? {
                    return Ok(Err(format!("`{selector}` did not appear within {} s", MAX_WAIT.as_secs())));
                }
                Ok(Ok(()))
            }
            Action::Captcha(method) => {
                if self.out.refused.is_some() {
                    return Ok(Err("the page was not loaded".to_owned()));
                }
                self.captcha_action(*method, timeout).await
            }
        }
    }

    async fn click(&mut self, target: &str, timeout: Duration) -> Acted {
        let point = match self.target_center(target).await {
            Ok(Some(point)) => point,
            Ok(None) => {
                let why = if ref_key(target).is_some() {
                    format!("the element `{target}` from the snapshot is not on the page now")
                } else {
                    format!("no element matches `{target}`")
                };
                return Ok(Err(why));
            }
            Err(why) => return Ok(Err(why)),
        };
        self.click_at(point.0, point.1).await?;
        self.settle(timeout).await?;
        self.out.notes.push(format!("clicked `{target}`"));
        Ok(Ok(()))
    }

    /// Clicks the element with this accessibility role and name.
    async fn click_ax(&mut self, role: &str, name: &str, timeout: Duration) -> Acted {
        if let Err(e) = self.snapshot_ax(false).await {
            return Ok(Err(format!("the accessibility tree could not be read: {e}")));
        }
        let node = match self.find_ax(role, name) {
            Ok(node) => node,
            Err(why) => return Ok(Err(why)),
        };
        let Some(backend) = node.backend_id else {
            return Ok(Err(format!("the {role} \"{name}\" has no clickable element")));
        };
        let Some((x, y)) = self.center_of(backend).await else {
            return Ok(Err(format!("the {role} \"{name}\" is not visible")));
        };
        self.click_at(x, y).await?;
        self.settle(timeout).await?;
        self.out.notes.push(format!("clicked {role} \"{}\"", shorten_line(&node.name, 60)));
        Ok(Ok(()))
    }

    async fn hover(&mut self, target: &str) -> Acted {
        let point = match self.hover_point(target).await {
            Ok(Some(point)) => point,
            Ok(None) => return Ok(Err(format!("no element matches `{target}`"))),
            Err(why) => return Ok(Err(why)),
        };
        let session = self.session.clone();
        self.call(
            Some(&session),
            "Input.dispatchMouseEvent",
            json!({"type": "mouseMoved", "x": point.0, "y": point.1}),
        )
        .await?;
        self.out.notes.push(format!("hovered `{target}`"));
        Ok(Ok(()))
    }

    /// Ticks a checkbox, radio or switch, or unticks it, unless it is so already.
    async fn check(&mut self, target: &str, checked: bool, timeout: Duration) -> Acted {
        let state = match self.check_state(target).await {
            Ok(Some(state)) => state,
            Ok(None) => return Ok(Err(format!("no element matches `{target}`"))),
            Err(why) => return Ok(Err(why)),
        };
        if state.get("notcheckable").and_then(Value::as_bool) == Some(true) {
            return Ok(Err(format!("`{target}` is not a checkbox, radio or switch")));
        }
        if state.get("disabled").and_then(Value::as_bool) == Some(true) {
            return Ok(Err(format!("`{target}` is disabled")));
        }
        if state.get("hidden").and_then(Value::as_bool) == Some(true) {
            return Ok(Err(format!("`{target}` is not visible")));
        }
        let currently = state.get("checked").and_then(Value::as_bool).unwrap_or(false);
        let word = if checked { "checked" } else { "unchecked" };
        if currently == checked {
            self.out.notes.push(format!("`{target}` was already {word}"));
        } else {
            self.click_at(num(&state, "x"), num(&state, "y")).await?;
            self.settle(timeout).await?;
            self.out.notes.push(format!("{word} `{target}`"));
        }
        Ok(Ok(()))
    }

    /// Chooses an option of a `<select>` by its value or its visible text.
    async fn choose(&mut self, target: &str, value: Option<&str>, label: Option<&str>, timeout: Duration) -> Acted {
        let result = match self.select_option(target, value, label).await {
            Ok(Some(result)) => result,
            Ok(None) => return Ok(Err(format!("no element matches `{target}`"))),
            Err(why) => return Ok(Err(why)),
        };
        match result.get("status").and_then(Value::as_str) {
            Some("ok") => {
                self.settle(timeout).await?;
                let selected = result.get("text").and_then(Value::as_str).unwrap_or_default();
                let value = result.get("value").and_then(Value::as_str).unwrap_or_default();
                self.out.notes.push(format!("selected \"{selected}\" ({value}) in `{target}`"));
                Ok(Ok(()))
            }
            Some("notselect") => Ok(Err(format!("`{target}` is not a <select> element"))),
            Some("disabled") => Ok(Err(format!("`{target}` is disabled"))),
            Some("nomatch") => {
                let options: Vec<String> = result
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                    .unwrap_or_default();
                Ok(Err(format!(
                    "`{target}` has no matching option{}",
                    if options.is_empty() { String::new() } else { format!("; options: {}", options.join(", ")) }
                )))
            }
            _ => Ok(Err(format!("`{target}` could not be set"))),
        }
    }

    async fn press(&mut self, key: &str, timeout: Duration) -> Acted {
        let press = match key_press(key) {
            Ok(press) => press,
            Err(why) => return Ok(Err(why)),
        };
        let session = self.session.clone();
        self.call(Some(&session), "Input.dispatchKeyEvent", press.down()).await?;
        self.call(Some(&session), "Input.dispatchKeyEvent", press.up()).await?;
        self.settle(timeout).await?;
        self.out.notes.push(format!("pressed {key}"));
        Ok(Ok(()))
    }

    async fn type_into(&mut self, selector: &str, text: &str, submit: bool, timeout: Duration) -> Acted {
        let backend = match self.resolve_ref(selector).await {
            Ok(backend) => backend,
            Err(why) => return Ok(Err(why)),
        };
        let field = self.field_of(selector, backend).await?;
        match field.as_str() {
            "ok" => {}
            // The agent's own page, served to nobody else: its forms are there to try.
            "login" if self.own.is_some() => self.focus(selector).await?,
            "login" => {
                return Ok(Err(format!(
                    "`{selector}` is a login or password field; the browse tool never fills in credentials"
                )));
            }
            "none" => return Ok(Err(format!("no element matches `{selector}`"))),
            _ => return Ok(Err(format!("`{selector}` is not a text field"))),
        }
        let typed: String = text.chars().take(MAX_TYPED).collect();
        let session = self.session.clone();
        self.call(Some(&session), "Input.insertText", json!({"text": typed})).await?;
        if submit {
            let key = |kind: &str| {
                json!({"type": kind, "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13,
                       "nativeVirtualKeyCode": 13, "text": "\r"})
            };
            self.call(Some(&session), "Input.dispatchKeyEvent", key("keyDown")).await?;
            self.call(Some(&session), "Input.dispatchKeyEvent", key("keyUp")).await?;
        }
        self.settle(timeout).await?;
        self.out.notes.push(format!(
            "typed {} characters into `{selector}`{}",
            typed.chars().count(),
            if submit { " and pressed Enter" } else { "" }
        ));
        Ok(Ok(()))
    }

    /// What the page says of a field to type into, which it focuses if text may go there: `ok`, `login`,
    /// `none` when there is no such element, or something else when it takes no text.
    async fn field_of(&mut self, selector: &str, backend: Option<i64>) -> Result<String, BrowseError> {
        if let Some(backend) = backend {
            return Ok(match self.node_call(backend, REF_FIELD_JS, json!([])).await {
                Some(Value::String(status)) => status,
                _ => "none".to_owned(),
            });
        }
        let field = self.eval(&format!("({FIELD_JS})({})", js_string(selector))).await?;
        Ok(field.as_str().unwrap_or("none").to_owned())
    }

    async fn scroll(&mut self, to_bottom: bool, timeout: Duration) -> Acted {
        let script = if to_bottom {
            "window.scrollTo(0, document.documentElement.scrollHeight)"
        } else {
            "window.scrollBy(0, Math.round(window.innerHeight * 0.9))"
        };
        self.eval(script).await?;
        self.settle(timeout).await?;
        self.out.notes.push(if to_bottom { "scrolled to the bottom" } else { "scrolled down" }.to_owned());
        Ok(Ok(()))
    }

    /// A trusted mouse click at a point of the main frame's viewport.
    async fn click_at(&mut self, x: f64, y: f64) -> Result<(), BrowseError> {
        let session = self.session.clone();
        self.call(Some(&session), "Input.dispatchMouseEvent", json!({"type": "mouseMoved", "x": x, "y": y})).await?;
        for kind in ["mousePressed", "mouseReleased"] {
            let event = json!({"type": kind, "x": x, "y": y, "button": "left", "clickCount": 1});
            self.call(Some(&session), "Input.dispatchMouseEvent", event).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "act_tests.rs"]
mod tests;
