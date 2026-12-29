//! The actions of a call, as the model writes them and as the browser gets them.

use andaime_web::browse::{self as driver, Action, CaptchaMethod};
use serde::Deserialize;
use std::time::Duration;

/// What an action may be, for the tools that take actions.
pub(in crate::web) const ACTIONS: &str = r##"Each action has exactly one of these:
{"click": target}
{"click_ax": {"role": "button", "name": "Sign in"}}: finds it by its accessibility role and name
{"type": target, "text": "...", "submit": true}: submit presses Enter afterwards
{"hover": target}
{"check": target, "checked": true}: a checkbox, radio or switch; false unchecks it
{"select": target, "value": "..."}: an option of a <select>, or by its visible text with "label"
{"key": "Enter"}: also Tab, Escape, Backspace, Delete, ArrowUp, ArrowDown, ArrowLeft, ArrowRight, Home, End, PageUp, PageDown, Space, or one character
{"scroll": "down" | "bottom"}
{"wait_ms": 2000}: at most 10000
{"wait_for": "css selector"}: at most 10 s"##;

/// One action as the model writes it: exactly one of `click`, `click_ax`, `type`, `hover`,
/// `check`, `select`, `key`, `scroll`, `wait_ms`, `wait_for`, `captcha`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::web) struct ActionInput {
    #[serde(default)]
    click: Option<String>,
    #[serde(default)]
    click_ax: Option<ClickAxInput>,
    #[serde(default, rename = "type")]
    type_into: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    submit: bool,
    #[serde(default)]
    hover: Option<String>,
    #[serde(default)]
    check: Option<String>,
    #[serde(default)]
    checked: Option<bool>,
    #[serde(default)]
    select: Option<String>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    scroll: Option<String>,
    #[serde(default)]
    wait_ms: Option<u64>,
    #[serde(default)]
    wait_for: Option<String>,
    #[serde(default)]
    captcha: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClickAxInput {
    role: String,
    name: String,
}

impl ClickAxInput {
    fn action(self, n: usize) -> Result<Action, String> {
        let role = self.role.trim().to_owned();
        let name = self.name.trim().to_owned();
        if role.is_empty() || role.len() > 60 {
            return Err(format!("action {n}: click_ax needs a role of 1 to 60 characters"));
        }
        if name.is_empty() || name.len() > 200 {
            return Err(format!("action {n}: click_ax needs a name of 1 to 200 characters"));
        }
        Ok(Action::ClickAx { role, name })
    }
}

impl ActionInput {
    /// The action, or what is wrong with the `n`th one.
    pub(in crate::web) fn action(self, n: usize) -> Result<Action, String> {
        self.is_one(n)?;
        self.has_no_strays(n)?;
        if let Some(s) = self.click {
            return Ok(Action::Click(selector(&s, n)?));
        }
        if let Some(ax) = self.click_ax {
            return ax.action(n);
        }
        if let Some(s) = self.type_into {
            return typing(&s, self.text, self.submit, n);
        }
        if let Some(s) = self.hover {
            return Ok(Action::Hover(selector(&s, n)?));
        }
        if let Some(s) = self.check {
            return Ok(Action::Check { target: selector(&s, n)?, checked: self.checked.unwrap_or(true) });
        }
        if let Some(s) = self.select {
            return selecting(&s, self.value.as_deref(), self.label.as_deref(), n);
        }
        if let Some(key) = self.key {
            return pressing(&key, n);
        }
        if let Some(s) = self.scroll {
            return match s.as_str() {
                "down" => Ok(Action::Scroll { to_bottom: false }),
                "bottom" => Ok(Action::Scroll { to_bottom: true }),
                other => Err(format!("action {n}: scroll is \"down\" or \"bottom\", not `{other}`")),
            };
        }
        if let Some(ms) = self.wait_ms {
            return Ok(Action::Wait(Duration::from_millis(ms).min(driver::MAX_WAIT)));
        }
        if let Some(how) = self.captcha {
            return match how.as_str() {
                "auto" => Ok(Action::Captcha(CaptchaMethod::Auto)),
                "solve" => Ok(Action::Captcha(CaptchaMethod::Solve)),
                other => Err(format!("action {n}: captcha is \"auto\" or \"solve\", not `{other}`")),
            };
        }
        match self.wait_for {
            Some(s) => Ok(Action::WaitFor(selector(&s, n)?)),
            None => Err(format!("action {n} is empty")),
        }
    }

    /// Refuses anything but exactly one action.
    fn is_one(&self, n: usize) -> Result<(), String> {
        let set = [
            self.click.is_some(),
            self.click_ax.is_some(),
            self.type_into.is_some(),
            self.hover.is_some(),
            self.check.is_some(),
            self.select.is_some(),
            self.key.is_some(),
            self.scroll.is_some(),
            self.wait_ms.is_some(),
            self.wait_for.is_some(),
            self.captcha.is_some(),
        ]
        .iter()
        .filter(|s| **s)
        .count();
        if set != 1 {
            return Err(format!(
                "action {n} must have exactly one of click, click_ax, type, hover, check, select, key, scroll, \
                 wait_ms, wait_for, captcha"
            ));
        }
        Ok(())
    }

    /// Refuses what belongs to another action than this one.
    fn has_no_strays(&self, n: usize) -> Result<(), String> {
        if (self.text.is_some() || self.submit) && self.type_into.is_none() {
            return Err(format!("action {n}: text and submit go with type"));
        }
        if self.checked.is_some() && self.check.is_none() {
            return Err(format!("action {n}: checked goes with check"));
        }
        if (self.value.is_some() || self.label.is_some()) && self.select.is_none() {
            return Err(format!("action {n}: value and label go with select"));
        }
        Ok(())
    }
}

fn selector(s: &str, n: usize) -> Result<String, String> {
    let s = s.trim().to_owned();
    if s.is_empty() || s.len() > 500 {
        Err(format!("action {n}: the selector must be 1 to 500 characters"))
    } else {
        Ok(s)
    }
}

fn typing(target: &str, text: Option<String>, submit: bool, n: usize) -> Result<Action, String> {
    let text = text.ok_or_else(|| format!("action {n}: type needs text"))?;
    if text.chars().count() > driver::MAX_TYPED {
        return Err(format!("action {n}: text is longer than {} characters", driver::MAX_TYPED));
    }
    Ok(Action::Type { selector: selector(target, n)?, text, submit })
}

fn selecting(target: &str, value: Option<&str>, label: Option<&str>, n: usize) -> Result<Action, String> {
    let given = |v: Option<&str>| v.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let (value, label) = (given(value), given(label));
    if value.is_none() && label.is_none() {
        return Err(format!("action {n}: select needs value or label"));
    }
    if value.as_ref().is_some_and(|v| v.len() > 500) || label.as_ref().is_some_and(|v| v.len() > 500) {
        return Err(format!("action {n}: select value or label is longer than 500 characters"));
    }
    Ok(Action::Select { target: selector(target, n)?, value, label })
}

fn pressing(key: &str, n: usize) -> Result<Action, String> {
    let key = key.trim().to_owned();
    if key.is_empty() || key.len() > 40 {
        return Err(format!("action {n}: key must be 1 to 40 characters"));
    }
    Ok(Action::Key(key))
}
