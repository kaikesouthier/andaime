//! Talking to the browser: commands, their answers, and what it tells unasked.

mod complaints;

use super::{BrowseError, Driver, MAX_PAGES, text};
use crate::cdp::{Incoming, Transport};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

/// How long a command may take to be answered.
const COMMAND: Duration = Duration::from_secs(15);

impl<'g, T: Transport> Driver<'g, T> {
    /// A command to the page's session.
    pub(super) async fn page(&mut self, method: &str, params: Value) -> Result<Value, BrowseError> {
        let session = self.session.clone();
        self.call(Some(&session), method, params).await
    }

    /// Sends a command and waits for its answer, handling events meanwhile.
    pub(super) async fn call(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, BrowseError> {
        let id = match self.cdp.send(session, method, params).await {
            Ok(id) => id,
            Err(e) => return Err(self.before_page(method, BrowseError::Cdp(e))),
        };
        self.answers.insert(id, None);
        let deadline = Instant::now() + COMMAND;
        loop {
            if let Some(Some(_)) = self.answers.get(&id)
                && let Some(Some(answer)) = self.answers.remove(&id)
            {
                return answer.map_err(|message| {
                    self.before_page(method, BrowseError::Command { method: method.to_owned(), message })
                });
            }
            if self.crashed {
                return Err(self.before_page(method, BrowseError::Crashed));
            }
            let Ok(pumped) = tokio::time::timeout_at(deadline, self.pump()).await else {
                self.answers.remove(&id);
                return Err(self.before_page(method, BrowseError::Timeout(method.to_owned())));
            };
            if let Err(e) = pumped {
                return Err(self.before_page(method, e));
            }
        }
    }

    /// Before the first page starts loading, any failure means the browser never got going: say
    /// which command it failed on, and let the caller start a fresh browser once more.
    fn before_page(&self, method: &str, err: BrowseError) -> BrowseError {
        if self.ready || matches!(err, BrowseError::Startup { .. }) {
            return err;
        }
        let detail = match err {
            BrowseError::Cdp(e) => e.to_string(),
            BrowseError::Timeout(_) => format!("no answer to {method} in {} s", COMMAND.as_secs()),
            other => other.to_string(),
        };
        BrowseError::Startup { method: method.to_owned(), detail }
    }

    /// Sends a command whose answer nobody waits for.
    async fn fire(&mut self, session: Option<&str>, method: &str, params: Value) -> Result<(), BrowseError> {
        self.cdp.send(session, method, params).await?;
        Ok(())
    }

    /// Handles messages until `done` holds (true) or `deadline` passes (false).
    pub(super) async fn pump_until(
        &mut self,
        deadline: Instant,
        done: impl Fn(&Self) -> bool,
    ) -> Result<bool, BrowseError> {
        loop {
            if done(self) {
                return Ok(true);
            }
            if self.crashed {
                return Err(BrowseError::Crashed);
            }
            match tokio::time::timeout_at(deadline, self.pump()).await {
                Ok(r) => r?,
                Err(_) => return Ok(false),
            }
        }
    }

    /// Reads and handles one message.
    pub(super) async fn pump(&mut self) -> Result<(), BrowseError> {
        match self.cdp.recv().await? {
            Incoming::Response { id, result } => {
                if let Some(slot) = self.answers.get_mut(&id) {
                    *slot = Some(result);
                }
            }
            Incoming::Event { method, params, session } => self.on_event(&method, &params, session.as_deref()).await?,
        }
        Ok(())
    }

    async fn on_event(&mut self, method: &str, params: &Value, session: Option<&str>) -> Result<(), BrowseError> {
        let ours = session == Some(self.session.as_str());
        let child = session.is_some_and(|s| self.attached.iter().any(|c| c.as_str() == s));
        if ours && let Some(own) = &mut self.own {
            own.event(method, params);
        }
        match method {
            "Fetch.requestPaused" if ours || child => self.on_paused(params, session).await?,
            "Fetch.authRequired" if ours || child => self.on_auth_required(params, session).await?,
            "Page.lifecycleEvent" if ours && self.is_main(params) => self.on_lifecycle(params),
            "Page.frameStartedLoading" if ours && self.is_main(params) => self.started += 1,
            "Page.javascriptDialogOpening" if ours => self.on_dialog(params).await?,
            "Runtime.exceptionThrown" if ours => self.on_exception(params),
            "Runtime.consoleAPICalled" if ours => self.on_console(params),
            "Log.entryAdded" if ours || session.is_none() => self.on_log(params),
            "Network.requestWillBeSent" if ours => self.on_request(params),
            "Network.responseReceived" if ours => self.on_response(params),
            "Network.loadingFailed" if ours => self.on_loading_failed(params),
            "Target.targetCreated" => self.on_new_target(params).await?,
            "Inspector.targetCrashed" | "Inspector.detached" if ours => self.crashed = true,
            "Target.attachedToTarget" if ours => self.on_attached(params).await?,
            "Target.detachedFromTarget" => self.on_detached(params),
            _ => {}
        }
        Ok(())
    }

    /// Whether an event is about the page's main frame.
    fn is_main(&self, params: &Value) -> bool {
        params.get("frameId").and_then(Value::as_str) == Some(self.frame.as_str())
    }

    /// Gives the proxy its credentials; a site that asks for some gets none.
    async fn on_auth_required(&mut self, params: &Value, session: Option<&str>) -> Result<(), BrowseError> {
        let id = text(params, "requestId").to_owned();
        let proxy = params.pointer("/authChallenge/source").and_then(Value::as_str) == Some("Proxy");
        let answer = match (&self.proxy_auth, proxy) {
            (Some(auth), true) => {
                json!({"response": "ProvideCredentials", "username": auth.username, "password": auth.password})
            }
            _ => json!({"response": "Default"}),
        };
        let target = session.map_or_else(|| self.session.clone(), str::to_owned);
        self.fire(Some(&target), "Fetch.continueWithAuth", json!({"requestId": id, "authChallengeResponse": answer}))
            .await
    }

    /// Notes how far the main frame's document is; a new document starts anew.
    fn on_lifecycle(&mut self, params: &Value) {
        let loader = text(params, "loaderId").to_owned();
        if self.loader.as_deref() != Some(loader.as_str()) {
            self.loader = Some(loader);
            self.lifecycle.clear();
            self.load_at = None;
        }
        let name = text(params, "name");
        if name == "load" {
            self.load_at = Some(Instant::now());
        }
        self.lifecycle.insert(name.to_owned());
    }

    async fn on_dialog(&mut self, params: &Value) -> Result<(), BrowseError> {
        let kind = text(params, "type").to_owned();
        let session = self.session.clone();
        self.fire(Some(&session), "Page.handleJavaScriptDialog", json!({"accept": false})).await?;
        self.out.notes.push(format!("a {kind} dialog was dismissed"));
        Ok(())
    }

    /// Closes a window the page opened.
    async fn on_new_target(&mut self, params: &Value) -> Result<(), BrowseError> {
        let info = params.get("targetInfo").cloned().unwrap_or(Value::Null);
        let id = text(&info, "targetId").to_owned();
        if text(&info, "type") == "page" && !self.target.is_empty() && id != self.target {
            self.fire(None, "Target.closeTarget", json!({"targetId": id})).await?;
            self.out.notes.push("a pop-up window was closed".to_owned());
        }
        Ok(())
    }

    /// Attaches a child target (an out-of-process iframe, a worker): its requests are held to
    /// the gate too. It waited for the debugger, so `Fetch` is on before its first request: the
    /// call is waited for and a failure to turn it on aborts the call rather than resuming it.
    async fn on_attached(&mut self, params: &Value) -> Result<(), BrowseError> {
        let info = params.get("targetInfo").cloned().unwrap_or(Value::Null);
        let child = text(params, "sessionId").to_owned();
        if child.is_empty() || child == self.session || self.attached.contains(&child) {
            return Ok(());
        }
        if text(&info, "type") == "iframe" {
            self.children.push(child.clone());
        }
        self.attached.push(child.clone());
        // Boxed: `call` pumps messages, which can come back here through another attach event.
        Box::pin(self.call(Some(&child), "Fetch.enable", super::load::fetch_enable())).await?;
        self.fire(Some(&child), "Runtime.runIfWaitingForDebugger", json!({})).await
    }

    fn on_detached(&mut self, params: &Value) {
        let child = text(params, "sessionId");
        self.children.retain(|s| s != child);
        self.attached.retain(|s| s != child);
        if child == self.session {
            self.crashed = true;
        }
    }

    /// A request paused by `Fetch`: before it is sent, the gate decides. The main frame's
    /// document is judged as a page and counted (its host paced); everything else — a
    /// sub-frame's document, a script, an image, an XHR/fetch, a worker's request — by the
    /// resource rules. Once the main frame's document is answered, its status and headers are kept.
    async fn on_paused(&mut self, params: &Value, session: Option<&str>) -> Result<(), BrowseError> {
        let id = text(params, "requestId").to_owned();
        let target = session.map_or_else(|| self.session.clone(), str::to_owned);
        let main = session == Some(self.session.as_str())
            && text(params, "resourceType") == "Document"
            && text(params, "frameId") == self.frame;
        if let Some(status) = params.get("responseStatusCode").and_then(Value::as_u64) {
            if main {
                self.out.status = u16::try_from(status).ok();
                self.out.headers = params
                    .get("responseHeaders")
                    .and_then(Value::as_array)
                    .map(|hs| hs.iter().map(|h| (text(h, "name").to_owned(), text(h, "value").to_owned())).collect())
                    .unwrap_or_default();
            }
            return self.fire(Some(&target), "Fetch.continueRequest", json!({"requestId": id})).await;
        }
        if params.get("responseErrorReason").is_some() {
            return self.fire(Some(&target), "Fetch.continueRequest", json!({"requestId": id})).await;
        }
        let raw = params.pointer("/request/url").and_then(Value::as_str).unwrap_or_default();
        let Ok(url) = Url::parse(raw) else {
            return self.block_request(&target, &id, raw, format!("`{raw}` is not a web address"), main).await;
        };
        if !main {
            return match self.gate.admit_resource(&url).await {
                Ok(()) => self.fire(Some(&target), "Fetch.continueRequest", json!({"requestId": id})).await,
                Err(reason) => self.block_request(&target, &id, raw, reason, false).await,
            };
        }
        self.pages += 1;
        let verdict = if self.pages > MAX_PAGES {
            Err(format!("this call already loaded {MAX_PAGES} pages, the most one call may"))
        } else {
            self.gate.admit(&url).await
        };
        match verdict {
            Ok(()) => self.fire(Some(&target), "Fetch.continueRequest", json!({"requestId": id})).await,
            Err(reason) => self.block_request(&target, &id, raw, reason, true).await,
        }
    }

    /// Fails a paused request in the browser. A refused main-frame document is what the call
    /// reports as refused; a refused resource fails just that request.
    async fn block_request(
        &mut self,
        session: &str,
        id: &str,
        raw: &str,
        reason: String,
        main: bool,
    ) -> Result<(), BrowseError> {
        if main {
            self.out.refused = Some(format!("{raw}: {reason}"));
        }
        self.fire(Some(session), "Fetch.failRequest", json!({"requestId": id, "errorReason": "BlockedByClient"})).await
    }
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
