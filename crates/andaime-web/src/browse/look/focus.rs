//! Whether the keyboard can be seen: tabbing through the first controls of a page.

use super::report::{Kind, Problem};
use crate::browse::{BrowseError, Driver, text};
use crate::cdp::Transport;
use serde_json::{Value, json};
use std::collections::HashSet;

/// How many controls a page is tabbed through.
const FOCUS_STOPS: usize = 5;
/// The control the keyboard is on.
pub(super) const FOCUS_JS: &str = include_str!("focus.js");

impl<T: Transport> Driver<'_, T> {
    /// Moves the keyboard through the first controls and compares each one's picture with and
    /// without the focus: when they are the same, nobody can see where the keyboard is.
    pub(super) async fn tab_through(&mut self, problems: &mut Vec<Problem>) -> Result<(), BrowseError> {
        let mut same = Vec::new();
        let mut visited = HashSet::new();
        for _ in 0..FOCUS_STOPS {
            for kind in ["keyDown", "keyUp"] {
                let key = json!({"type": kind, "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9,
                                 "nativeVirtualKeyCode": 9});
                let pressed = self.page("Input.dispatchKeyEvent", key).await;
                if self.lost(pressed)?.is_err() {
                    return Ok(());
                }
            }
            let on = self.script(FOCUS_JS, &[json!({"leave": false})]).await;
            let Ok(on) = self.lost(on)? else { break };
            let name = text(&on, "name").to_owned();
            if name.is_empty() || !visited.insert(name.clone()) {
                break;
            }
            let clip = on.get("clip").cloned().unwrap_or_default();
            let with = self.piece(&clip).await?;
            let left = self.script(FOCUS_JS, &[json!({"leave": true})]).await;
            if self.lost(left)?.is_err() {
                break;
            }
            let without = self.piece(&clip).await?;
            if on.get("seen") == Some(&json!(true)) && with.is_some() && with == without {
                same.push(name);
            }
        }
        if !same.is_empty() {
            let text = format!("no visible focus style when reached with the Tab key: {}", same.join("; "));
            problems.push(Problem::new(Kind::NoFocusStyle, text, same.len()));
        }
        Ok(())
    }

    /// A lossless picture of a piece of the page, to compare with another.
    async fn piece(&mut self, clip: &Value) -> Result<Option<String>, BrowseError> {
        let shot = json!({"format": "png", "captureBeyondViewport": true, "clip": clip});
        let shot = self.page("Page.captureScreenshot", shot).await;
        Ok(self.lost(shot)?.ok().map(|s| text(&s, "data").to_owned()).filter(|data| !data.is_empty()))
    }
}
