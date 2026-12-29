//! The page a site puts in front of itself: how it is told apart, and waiting until it clears.

use super::Driver;
use crate::cdp::Transport;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

/// How long a Cloudflare "Just a moment" page is given: its proof-of-work keeps the challenge
/// renderer busy for around 11 s, and the frame has to be free before a click can land.
pub(super) const WALL_BUDGET: Duration = Duration::from_secs(60);

/// The one cheap question asked while a Cloudflare check is up: the title, address and load
/// state. Nothing heavier runs before the click, because the challenge measures the renderer's
/// responsiveness and heavy protocol calls into it make the click land too late.
const WALL_STATUS_JS: &str = r#"(() => {
  const t = (document.title || "").trim();
  return [t, location.href, document.readyState].join("|~|");
})()"#;

/// Whether a page title is Cloudflare's wall (or a similar checking page).
fn wall_title(title: &str) -> bool {
    let t = title.to_lowercase();
    t.contains("just a moment")
        || t.contains("verifying")
        || t.contains("attention required")
        || t.contains("checking your browser")
}

impl<'g, T: Transport> Driver<'g, T> {
    /// The page is showing a finished document: not blank, not the browser's error page, not
    /// still loading. A pass is not believed on a page in between.
    pub(super) async fn page_settled(&mut self) -> bool {
        matches!(
            self.eval(
                "document.readyState === 'complete' && !!location.href && location.href !== 'about:blank' && \
                 !location.href.startsWith('chrome-error:')"
            )
            .await,
            Ok(Value::Bool(true))
        )
    }

    /// Finds the Cloudflare challenge widget's iframe: its box in the page, looking for the
    /// shape of the captcha checkbox (220–520 by 50–140 pixels), preferring the frame whose
    /// address is `challenges.cloudflare.com`.
    async fn find_wall_widget(&mut self) -> Option<(f64, f64, f64, f64)> {
        let _ = self.page("DOM.enable", json!({})).await;
        let doc = self.page("DOM.getFlattenedDocument", json!({"depth": -1, "pierce": true})).await.ok();
        let mut fallback = None;
        if let Some(nodes) = doc.as_ref().and_then(|d| d.get("nodes")).and_then(Value::as_array) {
            for node in nodes {
                if node.get("nodeName").and_then(Value::as_str) != Some("IFRAME") {
                    continue;
                }
                let Some(node_id) = node.get("nodeId").and_then(Value::as_i64) else { continue };
                let Ok(boxm) = self.page("DOM.getBoxModel", json!({"nodeId": node_id})).await else { continue };
                let Some(q) = boxm.pointer("/model/content").and_then(Value::as_array) else { continue };
                let (Some(x1), Some(y1), Some(x3), Some(y3)) = (
                    q.first().and_then(Value::as_f64),
                    q.get(1).and_then(Value::as_f64),
                    q.get(4).and_then(Value::as_f64),
                    q.get(5).and_then(Value::as_f64),
                ) else {
                    continue;
                };
                let (w, h) = (x3 - x1, y3 - y1);
                if !(220.0..=520.0).contains(&w) || !(50.0..=140.0).contains(&h) {
                    continue;
                }
                let cloudflare = node.get("attributes").and_then(Value::as_array).is_some_and(|attrs| {
                    attrs.chunks(2).any(|pair| {
                        pair.first().and_then(Value::as_str) == Some("src")
                            && pair
                                .get(1)
                                .and_then(Value::as_str)
                                .is_some_and(|s| s.contains("challenges.cloudflare.com"))
                    })
                });
                if cloudflare {
                    fallback = Some((x1, y1, w, h));
                    break;
                }
                fallback.get_or_insert((x1, y1, w, h));
            }
        }
        let _ = self.page("DOM.disable", json!({})).await;
        fallback
    }

    /// Attaches to the out-of-process `challenges.cloudflare.com` frame: input sent to the page
    /// session never reaches a cross-origin frame, so the click goes to this frame's own session.
    async fn attach_challenge_frame(&mut self) -> Option<String> {
        let targets = self.call(None, "Target.getTargets", json!({})).await.ok()?;
        for t in targets.get("targetInfos")?.as_array()? {
            let url = t.get("url").and_then(Value::as_str).unwrap_or("");
            if !url.contains("challenges.cloudflare.com") {
                continue;
            }
            let Some(id) = t.get("targetId").and_then(Value::as_str) else { continue };
            let Ok(a) = self.call(None, "Target.attachToTarget", json!({"targetId": id, "flatten": true})).await else {
                continue;
            };
            if let Some(sid) = a.get("sessionId").and_then(Value::as_str) {
                return Some(sid.to_owned());
            }
        }
        None
    }

    /// Whether the challenge frame's renderer answers quickly: a proof-of-work response takes
    /// over a second, and input sent while it is busy is queued and lands too late. The pending
    /// answer is removed on timeout so late replies are dropped by id.
    async fn frame_idle(&mut self, session: &str, budget: Duration) -> bool {
        let started = Instant::now();
        let asked = json!({"expression": "1", "returnByValue": true});
        let Ok(id) = self.cdp.send(Some(session), "Runtime.evaluate", asked).await else {
            return false;
        };
        self.answers.insert(id, None);
        let deadline = Instant::now() + budget;
        loop {
            if self.answers.get(&id).is_some_and(Option::is_some) {
                let answer = self.answers.remove(&id).and_then(|a| a);
                return answer.is_some_and(|r| r.is_ok()) && started.elapsed() <= budget;
            }
            if Instant::now() >= deadline {
                self.answers.remove(&id);
                return false;
            }
            if !matches!(tokio::time::timeout_at(deadline, self.pump()).await, Ok(Ok(()))) {
                self.answers.remove(&id);
                return false;
            }
        }
    }

    /// The free pass on Cloudflare's "Just a moment" page, following browserflow's production
    /// solver: poll one cheap status expression, look for the widget once, wait until the
    /// challenge frame answers a cheap eval quickly (its proof-of-work is done), then read the
    /// checkbox from the frame's accessibility tree (absent during the proof-of-work, present
    /// when the box can be activated), focus it and press SPACE, and also click its left edge
    /// with a real mouse event. One activation per attempt, at most four, six seconds apart;
    /// after a click only the cheap status expression runs until the wall clears.
    pub(super) async fn solve_wall(&mut self, budget: Duration) -> (bool, u32) {
        let started = Instant::now();
        let deadline = started + budget;
        let mut clicks = 0_u32;
        let mut last_click: Option<Instant> = None;
        let mut widget: Option<(f64, f64, f64, f64)> = None;
        let mut told_widget = false;
        let mut told_checked = false;
        let mut box_seen = false;
        loop {
            if Instant::now() >= deadline || self.crashed {
                let raw = self
                    .eval(WALL_STATUS_JS)
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
                let title = raw.split("|~|").next().unwrap_or_default().to_owned();
                self.out.notes.push(format!(
                    "wall: not cleared after {:.1}s (title {:?}, {clicks} click(s))",
                    started.elapsed().as_secs_f64(),
                    title
                ));
                return (false, clicks);
            }
            let raw =
                self.eval(WALL_STATUS_JS).await.ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
            let mut it = raw.split("|~|");
            let title = it.next().unwrap_or_default().to_owned();
            let href = it.next().unwrap_or_default().to_owned();
            let ready = it.next().unwrap_or_default();
            let real_href = !href.is_empty()
                && href != "about:blank"
                && !href.starts_with("chrome-error:")
                && !href.starts_with("chrome://");
            let mut cleared = !title.is_empty() && !wall_title(&title) && ready != "loading";
            // A page with no <title> reads as an empty title once the wall is gone: check its
            // text before believing it (the target here has none).
            if !cleared && title.is_empty() && real_href && ready == "complete" {
                let body = self
                    .eval("(document.body ? document.body.innerText : '').slice(0, 200)")
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
                cleared = !body.trim().is_empty() && !wall_title(&body);
            }
            if cleared {
                self.out
                    .notes
                    .push(format!("wall: cleared after {:.1}s ({clicks} click(s))", started.elapsed().as_secs_f64()));
                return (true, clicks);
            }
            let cool = clicks < 4 && last_click.is_none_or(|t| t.elapsed() >= Duration::from_secs(6));
            if wall_title(&title) && started.elapsed() >= Duration::from_secs(3) && cool {
                if widget.is_none() {
                    widget = self.find_wall_widget().await;
                    if let Some((x, y, w, h)) = widget
                        && !told_widget
                    {
                        told_widget = true;
                        self.out.notes.push(format!("wall: widget {w:.0}x{h:.0} at ({x:.0},{y:.0})"));
                    }
                }
                if let Some((_, _, _, h)) = widget
                    && let Some(frame) = self.attach_challenge_frame().await
                    && started.elapsed() >= Duration::from_secs(6)
                    && self.frame_idle(&frame, Duration::from_millis(400)).await
                    && let Some((backend, checked)) = self.ax_checkbox(&frame, false).await
                {
                    if checked {
                        if !told_checked {
                            told_checked = true;
                            self.out.notes.push(format!(
                                "wall: checkbox checked, verifying at {:.1}s",
                                started.elapsed().as_secs_f64()
                            ));
                        }
                    } else if !box_seen {
                        // Give the widget one more poll to settle: clicking the instant the AX
                        // box first appears can land while Turnstile is still wiring its click
                        // handler, and that first click is then refused.
                        told_checked = false;
                        box_seen = true;
                    } else {
                        told_checked = false;
                        box_seen = false;
                        // One activation only: a click on the box where it is drawn, or Space
                        // with it focused when its box cannot be read. Doing both activates the
                        // checkbox twice (the first click is refused and the wall re-challenges).
                        let how = if let Some((left, cy)) = self.node_box(&frame, backend).await {
                            self.click_in_frame(&frame, left + 13.0, cy).await;
                            "clicked the AX checkbox"
                        } else if self.call(Some(&frame), "DOM.focus", json!({"backendNodeId": backend})).await.is_ok()
                        {
                            self.press_space(&frame).await;
                            "pressed SPACE on the AX checkbox"
                        } else {
                            self.click_in_frame(&frame, 21.0, h / 2.0).await;
                            "clicked the widget's checkbox by its place"
                        };
                        clicks += 1;
                        last_click = Some(Instant::now());
                        self.out.notes.push(format!("wall: {how} at {:.1}s", started.elapsed().as_secs_f64()));
                    }
                }
            }
            if self.sleep(Duration::from_millis(500)).await.is_err() {
                return (false, clicks);
            }
        }
    }
}
