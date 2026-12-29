//! A key as Chromium's input events name it.

use serde_json::{Value, json};

/// A key to press: Chromium's key/code/virtual-key fields and optional text.
pub(super) struct KeyPress {
    key: String,
    code: String,
    vk: u32,
    text: Option<String>,
}

pub(super) fn key_press(raw: &str) -> Result<KeyPress, String> {
    let key = raw.trim();
    let named = |key: &str, code: &str, vk: u32, text: Option<&str>| KeyPress {
        key: key.to_owned(),
        code: code.to_owned(),
        vk,
        text: text.map(str::to_owned),
    };
    match key {
        "Enter" | "enter" => return Ok(named("Enter", "Enter", 13, Some("\r"))),
        "Tab" | "tab" => return Ok(named("Tab", "Tab", 9, None)),
        "Escape" | "escape" | "Esc" | "esc" => return Ok(named("Escape", "Escape", 27, None)),
        "Backspace" | "backspace" => return Ok(named("Backspace", "Backspace", 8, None)),
        "Delete" | "delete" => return Ok(named("Delete", "Delete", 46, None)),
        "ArrowUp" | "up" => return Ok(named("ArrowUp", "ArrowUp", 38, None)),
        "ArrowDown" | "down" => return Ok(named("ArrowDown", "ArrowDown", 40, None)),
        "ArrowLeft" | "left" => return Ok(named("ArrowLeft", "ArrowLeft", 37, None)),
        "ArrowRight" | "right" => return Ok(named("ArrowRight", "ArrowRight", 39, None)),
        "Home" | "home" => return Ok(named("Home", "Home", 36, None)),
        "End" | "end" => return Ok(named("End", "End", 35, None)),
        "PageUp" | "pageup" => return Ok(named("PageUp", "PageUp", 33, None)),
        "PageDown" | "pagedown" => return Ok(named("PageDown", "PageDown", 34, None)),
        "Space" | "space" => return Ok(named(" ", "Space", 32, Some(" "))),
        _ => {}
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() != 1 {
        return Err(format!(
            "unknown key `{key}`: use Enter, Tab, Escape, Backspace, Delete, ArrowUp/Down/Left/Right, Home, End, \
             PageUp, PageDown, Space, or one character"
        ));
    }
    let c = chars.first().copied().unwrap_or(' ');
    if c.is_control() {
        return Err(format!("key `{key}` is a control character"));
    }
    let code = if c.is_ascii_alphabetic() {
        format!("Key{}", c.to_ascii_uppercase())
    } else if c.is_ascii_digit() {
        format!("Digit{c}")
    } else {
        String::new()
    };
    let vk = if c.is_ascii_alphanumeric() {
        u8::try_from(u32::from(c.to_ascii_uppercase())).map_or(0, u32::from)
    } else {
        0
    };
    Ok(KeyPress { key: c.to_string(), code, vk, text: Some(c.to_string()) })
}

impl KeyPress {
    /// The event of the kind `kind`: `keyDown` or `keyUp`.
    fn event(&self, kind: &str) -> Value {
        json!({
            "type": kind,
            "key": self.key,
            "code": self.code,
            "windowsVirtualKeyCode": self.vk,
            "nativeVirtualKeyCode": self.vk,
        })
    }

    pub(super) fn down(&self) -> Value {
        let mut down = self.event("keyDown");
        if let Some(text) = &self.text
            && let Some(map) = down.as_object_mut()
        {
            map.insert("text".to_owned(), json!(text));
            map.insert("unmodifiedText".to_owned(), json!(text));
        }
        down
    }

    pub(super) fn up(&self) -> Value {
        self.event("keyUp")
    }
}
