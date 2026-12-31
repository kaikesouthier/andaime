//! The tab and its page: opened, loaded, waited for and read.

use super::scripts::EXTRACT_JS;
use super::{BrowseError, Driver, MAX_HTML_CHARS, MAX_WAIT, js_string, text};
use crate::cdp::Transport;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

/// How long after an action a navigation may take to begin.
const SETTLE: Duration = Duration::from_secs(1);
/// After `load`, how long the network may stay busy before the page is taken as it is.
const AFTER_LOAD: Duration = Duration::from_secs(3);
/// How often a `wait_for` selector is looked for.
const POLL: Duration = Duration::from_millis(250);

/// The parameters of `Fetch.enable`: every request at the request stage (the gate judges them
/// all), and documents at the response stage too so the main frame's status and headers can be
/// kept for the block check.
pub(super) fn fetch_enable() -> Value {
    json!({
        "patterns": [
            {"urlPattern": "*", "requestStage": "Request"},
            {"urlPattern": "*", "resourceType": "Document", "requestStage": "Response"},
        ],
        "handleAuthRequests": true,
    })
}

impl<'g, T: Transport> Driver<'g, T> {
    /// Opens the call's tab and turns on what every page needs reported.
    pub(super) async fn open_tab(&mut self) -> Result<(), BrowseError> {
        let version = self.call(None, "Browser.getVersion", json!({})).await?;
        self.out.browser = text(&version, "product").to_owned();
        self.user_agent = text(&version, "userAgent").to_owned();
        self.call(None, "Target.setDiscoverTargets", json!({"discover": true})).await?;
        let created = self.call(None, "Target.createTarget", json!({"url": "about:blank"})).await?;
        self.target = text(&created, "targetId").to_owned();
        let attached =
            self.call(None, "Target.attachToTarget", json!({"targetId": self.target, "flatten": true})).await?;
        self.session = text(&attached, "sessionId").to_owned();
        self.page("Page.enable", json!({})).await?;
        self.page("Page.setLifecycleEventsEnabled", json!({"enabled": true})).await?;
        // Console/runtime errors and network failures are collected for the call's report.
        for method in ["Runtime.enable", "Log.enable", "Network.enable"] {
            let _ = self.page(method, json!({})).await;
        }
        Ok(())
    }

    /// Has every request the tab (and its child targets) makes go through [`Driver::on_paused`]
    /// from now on: every resource type at the request stage, and documents at the response
    /// stage too so the main frame's status and headers can be kept.
    pub(super) async fn pause_requests(&mut self) -> Result<(), BrowseError> {
        self.page("Fetch.enable", fetch_enable()).await?;
        let tree = self.page("Page.getFrameTree", json!({})).await?;
        self.frame = tree.pointer("/frameTree/frame/id").and_then(Value::as_str).unwrap_or_default().to_owned();
        Ok(())
    }

    /// Loads `url` and waits until it settles.
    pub(super) async fn navigate(&mut self, url: &Url, timeout: Duration) -> Result<(), BrowseError> {
        let nav = self.page("Page.navigate", json!({"url": url.as_str()})).await?;
        if let Some(error) = nav.get("errorText").and_then(Value::as_str).filter(|e| !e.is_empty()) {
            if self.out.refused.is_some() {
                return Ok(());
            }
            return Err(BrowseError::Navigation(error.to_owned()));
        }
        let loader = text(&nav, "loaderId").to_owned();
        self.wait_loaded(Some(loader).filter(|l| !l.is_empty()), timeout).await
    }

    /// Waits until the main frame's document (`loader`, or whichever comes next) has an idle
    /// network, or `load` plus [`AFTER_LOAD`], or `timeout`.
    async fn wait_loaded(&mut self, loader: Option<String>, timeout: Duration) -> Result<(), BrowseError> {
        let deadline = Instant::now() + timeout;
        let ready = |d: &Self| {
            loader.as_ref().is_none_or(|l| d.loader.as_ref() == Some(l))
                && (d.lifecycle.contains("networkIdle") || d.lifecycle.contains("load"))
        };
        if !self.pump_until(deadline, ready).await? {
            self.out
                .notes
                .push(format!("the page was still loading after {} s; it is shown as it was", timeout.as_secs()));
            return Ok(());
        }
        if !self.lifecycle.contains("networkIdle") {
            let idle_by = self.load_at.map_or(deadline, |at| (at + AFTER_LOAD).min(deadline));
            self.pump_until(idle_by, |d| d.lifecycle.contains("networkIdle")).await?;
        }
        Ok(())
    }

    /// After an action: if it started a navigation within [`SETTLE`], waits for the new page.
    pub(super) async fn settle(&mut self, timeout: Duration) -> Result<(), BrowseError> {
        let (started, loader) = (self.started, self.loader.clone());
        let navigating =
            self.pump_until(Instant::now() + SETTLE, |d| d.started != started || d.loader != loader).await?;
        if !navigating || self.out.refused.is_some() {
            return Ok(());
        }
        // The new document commits with a new loader; then it loads like any page.
        let committed =
            self.pump_until(Instant::now() + timeout, |d| d.loader != loader || d.out.refused.is_some()).await?;
        if committed && self.out.refused.is_none() {
            let current = self.loader.clone();
            self.wait_loaded(current, timeout).await?;
        }
        Ok(())
    }

    /// Waits until `selector` finds an element. Returns whether it did.
    pub(super) async fn wait_for(&mut self, selector: &str, max: Duration) -> Result<bool, BrowseError> {
        let deadline = Instant::now() + max.min(MAX_WAIT);
        let probe = format!("document.querySelector({}) !== null", js_string(selector));
        loop {
            if self.eval(&probe).await?.as_bool() == Some(true) {
                self.out.notes.push(format!("`{selector}` appeared"));
                return Ok(true);
            }
            let next = Instant::now() + POLL;
            if next >= deadline {
                self.out.notes.push(format!("`{selector}` did not appear within {} s", max.as_secs()));
                return Ok(false);
            }
            self.pump_until(next, |_| false).await?;
        }
    }

    /// Waits `time` while handling messages (so a paused request or a navigation is not missed).
    pub(super) async fn sleep(&mut self, time: Duration) -> Result<(), BrowseError> {
        self.pump_until(Instant::now() + time, |_| false).await.map(drop)
    }

    /// The page's current address, as the browser reports it.
    pub(super) async fn current_url(&mut self) -> String {
        match self.eval("location.href").await {
            Ok(Value::String(s)) if !s.is_empty() => s,
            _ => self.out.url.clone(),
        }
    }

    /// Takes the final URL, title and rendered HTML, hidden elements marked.
    pub(super) async fn extract(&mut self) -> Result<(), BrowseError> {
        let got = self.eval(&format!("({EXTRACT_JS})({MAX_HTML_CHARS})")).await?;
        self.out.url = text(&got, "url").to_owned();
        self.out.title = text(&got, "title").to_owned();
        self.out.html = text(&got, "html").to_owned();
        if got.get("cut").and_then(Value::as_bool) == Some(true) {
            self.out.notes.push("the page's HTML was cut at 3 MiB".to_owned());
        }
        Ok(())
    }

    /// Evaluates `expression` in the page and returns its value.
    pub(super) async fn eval(&mut self, expression: &str) -> Result<Value, BrowseError> {
        let r = self
            .page("Runtime.evaluate", json!({"expression": expression, "returnByValue": true, "awaitPromise": true}))
            .await?;
        if let Some(e) = r.get("exceptionDetails") {
            let message = e
                .pointer("/exception/description")
                .and_then(Value::as_str)
                .or_else(|| e.get("text").and_then(Value::as_str))
                .unwrap_or("an exception");
            return Err(BrowseError::Script(message.lines().next().unwrap_or_default().to_owned()));
        }
        Ok(r.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }
}
