//! A widget's checkbox in a frame of its own: found and clicked as a person would.

use super::Driver;
use crate::captcha;
use crate::captcha::{Detected, Kind};
use crate::cdp::Transport;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

/// A click the check has not answered within this long did not take: try again.
const RECLICK: Duration = Duration::from_secs(5);
/// Clicks after which another will not help.
const MAX_CLICKS: u32 = 6;

impl<'g, T: Transport> Driver<'g, T> {
    /// Detects a captcha on the page: the DOM with shadow roots pierced, then the response field
    /// token check in the page world. `None` when the page could not be read (it is between
    /// documents).
    pub(super) async fn detect_captcha(&mut self) -> Option<Detected> {
        let doc = self.page("DOM.getDocument", json!({"depth": -1, "pierce": true})).await.ok()?;
        let root = doc.get("root")?;
        let mut d = captcha::detect(root);
        if d.found() && !d.passed {
            let token = self.eval(captcha::TOKEN_PRESENT_JS).await.ok().and_then(|v| v.as_bool()) == Some(true);
            if token || self.turnstile_live_token(&d).await {
                d.passed = true;
            }
        }
        Some(d)
    }

    /// Whether a Turnstile response field already holds a token, read from the input's live
    /// `value` (the page's script sets the property, never the attribute).
    async fn turnstile_live_token(&mut self, d: &Detected) -> bool {
        for &backend in &d.turnstile_inputs {
            if matches!(
                self.node_call(
                    backend,
                    "function() { return typeof this.value === 'string' && this.value.length > 20; }",
                    json!([])
                )
                .await,
                Some(Value::Bool(true))
            ) {
                return true;
            }
        }
        false
    }

    /// Puts a solved token into a Turnstile response field through the node itself (works in a
    /// closed shadow root too) and fires the events a page listens for.
    pub(super) async fn set_turnstile_value(&mut self, backend: i64, token: &str) -> bool {
        let args = json!([{"value": token, "type": "string"}]);
        matches!(
            self.node_call(
                backend,
                "function(t) { this.value = t; this.dispatchEvent(new Event('input', {bubbles: true})); this.dispatchEvent(new Event('change', {bubbles: true})); return this.value.length > 20; }",
                args
            )
            .await,
            Some(Value::Bool(true))
        )
    }

    /// The page's own frames: the page itself, then its attached out-of-process iframes (a
    /// captcha widget's frame, where its checkbox is drawn).
    fn page_frames(&self) -> Vec<String> {
        let mut out = vec![self.session.clone()];
        out.extend(self.children.iter().cloned());
        out
    }

    /// The widget's checkbox as the accessibility tree reports it: its backend node id and
    /// whether it is checked. The tree pierces the closed shadow root the widget draws itself in,
    /// and the node is *absent* while the check runs its spinner and its proof of work and
    /// *appears* exactly when the box can be clicked: that is the click moment, read rather than
    /// guessed. `require_name`: the page's own tree has other checkboxes (a sign-in form's
    /// "Remember me"), so there only one whose name says it is the check counts; a frame of the
    /// check's own holds no other box.
    pub(super) async fn ax_checkbox(&mut self, session: &str, require_name: bool) -> Option<(i64, bool)> {
        const CHECK_WORDS: [&str; 7] = ["verify", "human", "robot", "captcha", "turnstile", "recaptcha", "challenge"];
        let _ = self.call(Some(session), "Accessibility.enable", json!({})).await;
        let tree = self.call(Some(session), "Accessibility.getFullAXTree", json!({})).await.ok()?;
        let nodes = tree.get("nodes")?.as_array()?;
        for n in nodes {
            if n.get("ignored").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if !n.pointer("/role/value").and_then(Value::as_str).is_some_and(|r| r.eq_ignore_ascii_case("checkbox")) {
                continue;
            }
            if require_name {
                let name = [
                    n.pointer("/name/value").and_then(Value::as_str),
                    n.pointer("/description/value").and_then(Value::as_str),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
                if !CHECK_WORDS.iter().any(|w| name.contains(w)) {
                    continue;
                }
            }
            let Some(backend) = n.get("backendDOMNodeId").and_then(Value::as_i64) else { continue };
            let checked = n
                .get("properties")
                .and_then(Value::as_array)
                .and_then(|props| props.iter().find(|p| p.get("name").and_then(Value::as_str) == Some("checked")))
                .and_then(|p| p.pointer("/value/value"))
                .is_some_and(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")));
            return Some((backend, checked));
        }
        None
    }

    /// The box's place in its own frame: its left edge and vertical middle (where the control is
    /// drawn, not its label).
    pub(super) async fn node_box(&mut self, session: &str, backend: i64) -> Option<(f64, f64)> {
        let bm = self.call(Some(session), "DOM.getBoxModel", json!({"backendNodeId": backend})).await.ok()?;
        let q = bm.pointer("/model/content")?.as_array()?;
        if q.len() < 8 {
            return None;
        }
        let xs: Vec<f64> = [0, 2, 4, 6].iter().filter_map(|i| q.get(*i)?.as_f64()).collect();
        let ys: Vec<f64> = [1, 3, 5, 7].iter().filter_map(|i| q.get(*i)?.as_f64()).collect();
        if xs.len() != 4 || ys.len() != 4 {
            return None;
        }
        Some((xs.iter().copied().fold(f64::INFINITY, f64::min), ys.iter().sum::<f64>() / 4.0))
    }

    /// A SPACE keypress into the frame: with the checkbox focused, this activates it wherever it
    /// is drawn, which is how a person does it with the keyboard.
    pub(super) async fn press_space(&mut self, session: &str) {
        let down = json!({
            "type": "keyDown", "key": " ", "code": "Space",
            "windowsVirtualKeyCode": 32, "nativeVirtualKeyCode": 32,
            "text": " ", "unmodifiedText": " ",
        });
        let _ = self.call(Some(session), "Input.dispatchKeyEvent", down).await;
        let _ = self.sleep(Duration::from_millis(40)).await;
        let _ = self
            .call(
                Some(session),
                "Input.dispatchKeyEvent",
                json!({"type": "keyUp", "key": " ", "code": "Space", "windowsVirtualKeyCode": 32, "nativeVirtualKeyCode": 32}),
            )
            .await;
    }

    /// A mouse click at a point of a frame's own viewport, with a short approach first, through
    /// the page's own input (the events are trusted).
    pub(super) async fn click_in_frame(&mut self, session: &str, x: f64, y: f64) {
        let ev = |kind: &'static str, x: f64, y: f64, buttons: u32| {
            let mut p =
                json!({"type": kind, "x": x.round(), "y": y.round(), "clickCount": if buttons > 0 { 1 } else { 0 }});
            if buttons > 0
                && let Some(o) = p.as_object_mut()
            {
                o.insert("button".to_owned(), json!("left"));
                o.insert("buttons".to_owned(), json!(buttons));
            }
            p
        };
        for i in 0..=3 {
            let f = f64::from(i) / 3.0;
            let _ = self
                .call(
                    Some(session),
                    "Input.dispatchMouseEvent",
                    ev("mouseMoved", x - 24.0 + 24.0 * f, y - 10.0 + 10.0 * f, 0),
                )
                .await;
            let _ = self.sleep(Duration::from_millis(15)).await;
        }
        let _ = self.call(Some(session), "Input.dispatchMouseEvent", ev("mouseMoved", x, y, 0)).await;
        let _ = self.sleep(Duration::from_millis(40)).await;
        let _ = self.call(Some(session), "Input.dispatchMouseEvent", ev("mousePressed", x, y, 1)).await;
        let _ = self.sleep(Duration::from_millis(60)).await;
        // On a release the button is no longer down: `buttons` is 0, the click still counts as one.
        let _ = self
            .call(
                Some(session),
                "Input.dispatchMouseEvent",
                json!({"type": "mouseReleased", "x": x.round(), "y": y.round(), "button": "left", "buttons": 0, "clickCount": 1}),
            )
            .await;
    }

    /// The free pass: the widget is driven from its own accessibility tree. The checkbox
    /// appearing is the moment to click it; the checked state, a token in the page's field, or
    /// the wall's own page being replaced by the site is the verdict.
    pub(super) async fn free_click(&mut self, kind: Kind, budget: Duration) -> (bool, u32) {
        let started = Instant::now();
        let wall = kind == Kind::CloudflareChallenge;
        let mut clicks: u32 = 0;
        let mut last_click: Option<Instant> = None;
        // A page that is replacing itself reads as "no check" for a moment, so a pass is only
        // believed once it is read so several times in a row on a page that finished loading.
        let mut seen_clear: u8 = 0;
        loop {
            if started.elapsed() >= budget {
                return (false, clicks);
            }
            let clear = match self.detect_captcha().await {
                Some(d) if wall => !d.found(),
                Some(d) => d.passed || !d.found(),
                None => false,
            } && self.page_settled().await;
            if clear {
                seen_clear += 1;
                if seen_clear >= 3 {
                    return (true, clicks);
                }
                let _ = self.sleep(Duration::from_millis(400)).await;
                continue;
            }
            seen_clear = 0;
            // A widget that clears by itself deserves its moment before a click.
            if clicks == 0 && started.elapsed() < Duration::from_millis(1_200) {
                let _ = self.sleep(Duration::from_millis(100)).await;
                continue;
            }
            if clicks >= MAX_CLICKS {
                let _ = self.sleep(Duration::from_millis(700)).await;
                continue;
            }
            if last_click.is_some_and(|t| t.elapsed() < RECLICK) {
                let _ = self.sleep(Duration::from_millis(200)).await;
                continue;
            }
            // The widget's box, read through the accessibility tree of the page and of its
            // frames: the check's own frame is read first (where it is drawn, no name needed);
            // in the page's own tree only a box that names itself as the check counts.
            let frames = self.page_frames();
            let ordered: Vec<(String, bool)> = frames
                .iter()
                .skip(1)
                .map(|s| (s.clone(), false))
                .chain(frames.first().map(|s| (s.clone(), true)))
                .collect();
            let mut found: Option<(String, i64, bool)> = None;
            for (session, require_name) in ordered {
                if let Some((backend, checked)) = self.ax_checkbox(&session, require_name).await {
                    found = Some((session, backend, checked));
                    break;
                }
            }
            match found {
                Some((_, _, true)) => {
                    // Checked: the check is verifying.
                    let _ = self.sleep(Duration::from_millis(400)).await;
                }
                Some((session, backend, false)) => {
                    // One activation only: a click on the box where it is drawn, or Space with it
                    // focused when its box cannot be read. Doing both clicks a checkbox twice.
                    let mut activated = false;
                    if let Some((left, cy)) = self.node_box(&session, backend).await {
                        self.click_in_frame(&session, left + 13.0, cy).await;
                        activated = true;
                    } else if self.call(Some(&session), "DOM.focus", json!({"backendNodeId": backend})).await.is_ok() {
                        self.press_space(&session).await;
                        activated = true;
                    }
                    if activated {
                        clicks += 1;
                        last_click = Some(Instant::now());
                    } else {
                        let _ = self.sleep(Duration::from_millis(400)).await;
                    }
                }
                // Nothing to click yet (a check running its proof of work, or an image puzzle).
                None => {
                    let _ = self.sleep(Duration::from_millis(400)).await;
                }
            }
        }
    }
}
