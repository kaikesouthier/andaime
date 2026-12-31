//! A pretend browser, and a page loaded through the gate in it.

use super::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// A scripted browser: answers each command from a table and sends the events a real one
/// would, so the driver's handling of navigation, the gate and actions can be checked
/// without Chromium.
pub(super) struct Fake {
    pub(super) log: Arc<Mutex<Vec<Value>>>,
    pub(super) queue: VecDeque<String>,
    /// The document `extract` finds.
    pub(super) html: String,
    /// The DOM root `DOM.getDocument` returns (`null`: an empty answer).
    pub(super) document: Value,
    /// The checkbox nodes `Accessibility.getFullAXTree` returns.
    pub(super) ax_nodes: Value,
    /// The content quad `DOM.getBoxModel` returns (`None`: an error).
    pub(super) box_model: Option<Value>,
    /// Whether the page's response fields hold a token (set by a mouse press).
    pub(super) token: bool,
    /// The page's address.
    pub(super) location: String,
    /// Whether `Target.setAutoAttach` attaches an iframe session, as a real page would.
    pub(super) iframe: bool,
    /// A Cloudflare "Just a moment" wall is showing until the mouse press clears it.
    pub(super) wall: bool,
}

impl Fake {
    fn answer(&mut self, id: u64, result: impl serde::Serialize) {
        self.queue.push_back(json!({"id": id, "result": result}).to_string());
    }

    fn error(&mut self, id: u64, message: &str) {
        self.queue.push_back(json!({"id": id, "error": {"code": -32000, "message": message}}).to_string());
    }

    fn event(&mut self, method: &str, params: impl serde::Serialize) {
        self.queue.push_back(json!({"method": method, "params": params, "sessionId": "S"}).to_string());
    }
}

#[async_trait]
impl Transport for Fake {
    async fn send(&mut self, message: String) -> Result<(), CdpError> {
        let m: Value = serde_json::from_str(&message).unwrap();
        self.log.lock().unwrap().push(m.clone());
        let id = m["id"].as_u64().unwrap();
        let p = &m["params"];
        match m["method"].as_str().unwrap() {
            "Browser.getVersion" => {
                self.answer(id, json!({"product": "Chrome/131.0.0.0", "userAgent": "Mozilla/5.0 Chrome/131"}));
            }
            "Target.createTarget" => self.answer(id, json!({"targetId": "T"})),
            "Target.attachToTarget" => {
                let sid = if p["targetId"] == "F1" { "C1" } else { "S" };
                self.answer(id, json!({"sessionId": sid}));
            }
            "Target.getTargets" => self.answer(
                id,
                json!({"targetInfos": [{"targetId": "F1", "url": "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/g/turnstile/if/x"}]}),
            ),
            "DOM.getFlattenedDocument" => {
                self.answer(id, json!({"nodes": [{"nodeName": "IFRAME", "nodeId": 5, "attributes": []}]}));
            }
            "Target.setAutoAttach" => {
                if self.iframe {
                    self.event(
                        "Target.attachedToTarget",
                        json!({"sessionId": "C1", "targetInfo": {"type": "iframe", "targetId": "F1"}}),
                    );
                }
                self.answer(id, json!({}));
            }
            "Page.getFrameTree" => self.answer(id, json!({"frameTree": {"frame": {"id": "F"}}})),
            "Page.navigate" => {
                // The document request is paused first; the answer comes once it is let go.
                let url = p["url"].as_str().unwrap().to_owned();
                self.event(
                    "Fetch.requestPaused",
                    json!({"requestId": "R1", "frameId": "F",
                    "resourceType": "Document", "request": {"url": url}}),
                );
                self.queue.push_back(json!({"pending_navigate": id}).to_string());
            }
            "Fetch.continueRequest" if p["requestId"] == "R1" => {
                self.event(
                    "Fetch.requestPaused",
                    json!({"requestId": "R2", "frameId": "F",
                    "resourceType": "Document", "request": {"url": "x"}, "responseStatusCode": 200,
                    "responseHeaders": [{"name": "Content-Type", "value": "text/html"}]}),
                );
                self.answer(id, json!({}));
            }
            "Fetch.continueRequest" => {
                self.answer(id, json!({}));
                self.navigated("L1");
            }
            "Fetch.failRequest" => {
                self.answer(id, json!({}));
                self.flush_navigate(json!({"frameId": "F", "errorText": "net::ERR_BLOCKED_BY_CLIENT"}));
            }
            "DOM.getDocument" => {
                if self.document.is_null() {
                    self.answer(id, json!({}));
                } else {
                    let root = self.document.clone();
                    self.answer(id, json!({"root": root}));
                }
            }
            "Accessibility.getFullAXTree" => {
                let nodes = if self.ax_nodes.is_null() { json!([]) } else { self.ax_nodes.clone() };
                self.answer(id, json!({"nodes": nodes}));
            }
            "DOM.getBoxModel" => {
                if let Some(content) = self.box_model.clone() {
                    self.answer(id, json!({"model": {"content": content}}));
                } else {
                    self.error(id, "No node");
                }
            }
            "DOM.resolveNode" => self.answer(id, json!({"object": {"objectId": "obj-1"}})),
            "Input.dispatchMouseEvent" => {
                if p["type"] == "mousePressed" {
                    self.token = true;
                }
                self.answer(id, json!({}));
            }
            "Runtime.callFunctionOn" => {
                let fun = p["functionDeclaration"].as_str().unwrap_or_default();
                let value = if fun.contains("const meta") {
                    json!("ok")
                } else if fun.contains("options") {
                    json!({"status": "ok", "value": "b", "text": "Beta"})
                } else if fun.contains("checked") {
                    json!({"x": 10.0, "y": 20.0, "checked": false})
                } else {
                    json!({"x": 10.0, "y": 20.0})
                };
                self.answer(id, json!({"result": {"type": "object", "value": value}}));
            }
            "Runtime.evaluate" => {
                let expr = p["expression"].as_str().unwrap();
                let value = if expr.contains("createTreeWalker") {
                    json!({"url": "https://example.org/", "title": "Example", "html": self.html, "cut": false})
                } else if expr.contains("g-recaptcha-response") {
                    json!(self.token)
                } else if expr.contains("|~|") {
                    if self.wall && !self.token {
                        json!("Just a moment...|~|https://example.org/|~|complete")
                    } else {
                        json!("Example|~|https://example.org/|~|complete")
                    }
                } else if expr.contains("document.readyState") {
                    json!(true)
                } else if expr == "location.href" {
                    json!(self.location)
                } else if expr.contains("(([token, kind, cbName])") {
                    json!(["field", "callback"])
                } else if expr.contains("el.options") {
                    if expr.contains("#missing") {
                        json!({"status": "none"})
                    } else {
                        json!({"status": "ok", "value": "b", "text": "Beta"})
                    }
                } else if expr.contains("checkable") {
                    if expr.contains("#missing") {
                        Value::Null
                    } else {
                        json!({"x": 10.0, "y": 20.0, "checked": false})
                    }
                } else if expr.contains("getBoundingClientRect") {
                    if expr.contains("#missing") { Value::Null } else { json!({"x": 10.0, "y": 20.0}) }
                } else if expr.contains("autocomplete") {
                    // A scripted FIELD_JS answer for the selectors the tests type into:
                    // the ones named like credentials or next to a password are refused.
                    let denied =
                        ["#password", "#email", "#username", "#account", "#aria-user", "#form-user"];
                    json!(if denied.iter().any(|d| expr.contains(d)) { "login" } else { "ok" })
                } else {
                    json!(true)
                };
                self.answer(id, json!({"result": {"type": "object", "value": value}}));
            }
            _ => self.answer(id, json!({})),
        }
        Ok(())
    }

    async fn recv(&mut self) -> Result<String, CdpError> {
        // The navigation's own answer waits until its request was let go or failed.
        let next = self.queue.iter().position(|m| !m.contains("pending_navigate"));
        if let Some(message) = next.and_then(|at| self.queue.remove(at)) {
            return Ok(message);
        }
        // Nothing more to say: a real browser stays quiet; time runs on.
        std::future::pending::<()>().await;
        Err(CdpError::Closed)
    }
}

impl Fake {
    fn navigated(&mut self, loader: &str) {
        self.flush_navigate(json!({"frameId": "F", "loaderId": loader}));
        for name in ["init", "DOMContentLoaded", "load", "networkIdle"] {
            self.event("Page.lifecycleEvent", json!({"frameId": "F", "loaderId": loader, "name": name}));
        }
    }

    fn flush_navigate(&mut self, result: Value) {
        if let Some(pos) = self.queue.iter().position(|m| m.contains("pending_navigate")) {
            let m: Value = serde_json::from_str(&self.queue.remove(pos).unwrap()).unwrap();
            self.answer(m["pending_navigate"].as_u64().unwrap(), result);
        }
    }
}

pub(super) struct Gatekeeper {
    pub(super) refuse: Option<String>,
    pub(super) seen: Vec<String>,
}

#[async_trait]
impl Gate for Gatekeeper {
    async fn admit(&mut self, url: &Url) -> Result<(), String> {
        self.seen.push(url.to_string());
        match &self.refuse {
            Some(r) => Err(r.clone()),
            None => Ok(()),
        }
    }
}

pub(super) fn fake(log: &Arc<Mutex<Vec<Value>>>) -> Cdp<Fake> {
    Cdp::new(Fake {
        log: Arc::clone(log),
        queue: VecDeque::new(),
        html: "<p>Hello</p>".into(),
        document: Value::Null,
        ax_nodes: Value::Null,
        box_model: None,
        token: false,
        location: "https://example.org/".into(),
        iframe: false,
        wall: false,
    })
}

pub(super) fn plan_with(actions: Vec<Action>, captcha: CaptchaOptions) -> Plan {
    Plan {
        url: Url::parse("https://example.org/").unwrap(),
        wait_for: None,
        actions,
        screenshot: false,
        load_timeout: Duration::from_secs(5),
        captcha,
        proxy_auth: None,
        ax: false,
    }
}

pub(super) fn plan(actions: Vec<Action>) -> Plan {
    plan_with(actions, CaptchaOptions::default())
}

pub(super) fn methods(log: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
    log.lock().unwrap().iter().map(|m| m["method"].as_str().unwrap().to_owned()).collect()
}

#[tokio::test(start_paused = true)]
async fn a_page_is_loaded_through_the_gate_and_read() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    let out = drive(fake(&log), &plan(vec![]), &mut gate).await.unwrap();
    assert_eq!(gate.seen, ["https://example.org/"]);
    assert_eq!(out.status, Some(200));
    assert_eq!(out.headers, [("Content-Type".to_owned(), "text/html".to_owned())]);
    assert_eq!(
        (out.url.as_str(), out.title.as_str(), out.html.as_str()),
        ("https://example.org/", "Example", "<p>Hello</p>")
    );
    assert_eq!(out.browser, "Chrome/131.0.0.0");
    let m = methods(&log);
    assert!(m.contains(&"Fetch.enable".to_owned()));
    assert_eq!(m.last().map(String::as_str), Some("Browser.close"));
    // Every kind of request is paused at the request stage; documents also at the response
    // stage, for the main frame's status and headers.
    let calls = log.lock().unwrap().clone();
    let enable = calls.iter().find(|m| m["method"] == "Fetch.enable" && m["sessionId"] == "S").unwrap();
    let patterns = enable["params"]["patterns"].as_array().unwrap();
    assert!(
        patterns.iter().any(|p| p.get("resourceType").is_none() && p["requestStage"] == "Request"),
        "all resource types at the request stage: {patterns:?}"
    );
    assert!(
        patterns.iter().any(|p| p["resourceType"] == "Document" && p["requestStage"] == "Response"),
        "documents at the response stage: {patterns:?}"
    );
    // Nothing that changes the browser's identity is ever sent; the new-document script only
    // gives CDP-injected mouse events screen coordinates (see INIT_JS).
    for forbidden in ["Network.setUserAgentOverride", "Emulation.setUserAgentOverride"] {
        assert!(!m.contains(&forbidden.to_owned()), "{forbidden}");
    }
    assert!(m.contains(&"Page.addScriptToEvaluateOnNewDocument".to_owned()));
    assert!(m.contains(&"Emulation.setFocusEmulationEnabled".to_owned()));
}

#[tokio::test(start_paused = true)]
async fn attached_child_targets_are_intercepted_too_and_then_resumed() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let cdp = Cdp::new(Fake {
        log: Arc::clone(&log),
        queue: VecDeque::new(),
        html: "<p>Hello</p>".into(),
        document: Value::Null,
        ax_nodes: Value::Null,
        box_model: None,
        token: false,
        location: "https://example.org/".into(),
        iframe: true,
        wall: false,
    });
    let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
    let out = drive(cdp, &plan(vec![]), &mut gate).await.unwrap();
    assert!(out.refused.is_none());
    let calls = log.lock().unwrap().clone();
    let auto = calls.iter().find(|m| m["method"] == "Target.setAutoAttach").unwrap();
    assert_eq!(auto["params"]["waitForDebuggerOnStart"], true, "a child target waits until Fetch is on");
    assert!(
        calls.iter().any(|m| m["method"] == "Fetch.enable" && m["sessionId"] == "C1"),
        "the iframe's session has Fetch enabled too: {calls:?}"
    );
    let resumed = calls.iter().position(|m| m["method"] == "Runtime.runIfWaitingForDebugger" && m["sessionId"] == "C1");
    assert!(resumed.is_some(), "and is resumed afterwards: {calls:?}");
    let enabled = calls.iter().position(|m| m["method"] == "Fetch.enable" && m["sessionId"] == "C1").unwrap();
    assert!(enabled < resumed.unwrap(), "Fetch is on before the target runs");
}

#[tokio::test(start_paused = true)]
async fn a_refused_navigation_is_reported_not_loaded() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut gate = Gatekeeper { refuse: Some("refused by the test gate".into()), seen: Vec::new() };
    let out = drive(fake(&log), &plan(vec![Action::Click("a".into())]), &mut gate).await.unwrap();
    assert_eq!(out.refused.as_deref(), Some("https://example.org/: refused by the test gate"));
    assert!(methods(&log).contains(&"Fetch.failRequest".to_owned()));
    assert!(out.notes.iter().any(|n| n.contains("were not run")), "{:?}", out.notes);
}
