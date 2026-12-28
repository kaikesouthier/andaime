//! Driving one page of a real Chromium over the DevTools protocol: load it, wait until its
//! network is idle (or for a selector), run a few simple actions, then take the rendered
//! document, its title and final URL, and optionally a screenshot.
//!
//! - **Every top-level navigation goes through a [`Gate`]** before it leaves the browser (the
//!   `Fetch` domain pauses document requests of the main frame): the caller checks the URL rules,
//!   paces the host and counts pages. A refused navigation fails in the browser
//!   (`BlockedByClient`) and the call says why. Redirects are paused and checked one by one.
//! - **The browser is a real one, not a disguised one**: nothing here changes its user agent,
//!   hides DevTools traces, or spoofs a fingerprint. Its launch flags (in the `browse` tool)
//!   drop Chromium's automation flag and turn off `AutomationControlled`, as Codado does.
//! - **Captchas are handled** ([`captcha`]): detection on arrival, a free checkbox click through
//!   the accessibility tree and real input events, and the opt-in paid solver for reCAPTCHA and
//!   Turnstile widgets. A Cloudflare "Just a moment" page and hCaptcha get the free attempt only.
//! - **No logins**: `type` refuses password, one-time-code and username fields and any field of
//!   a form that has a password field.
//! - Pop-up windows are closed as they open; JavaScript dialogs are dismissed.

use crate::captcha::{self, Detected, Kind};
use crate::captcha_solver::{self, Service, Solver};
use crate::cdp::{Cdp, CdpError, Incoming, Transport};
use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

pub mod look;

/// Main-frame navigations (redirects included) one call may make.
pub const MAX_PAGES: u32 = 10;
/// Actions one call may run.
pub const MAX_ACTIONS: usize = 20;
/// The longest text one `type` action enters.
pub const MAX_TYPED: usize = 1000;
/// The longest `wait` or `wait_for`.
pub const MAX_WAIT: Duration = Duration::from_secs(10);
/// The most characters of HTML taken from the page.
pub const MAX_HTML_CHARS: usize = 3 * 1024 * 1024;
/// The most nodes in one accessibility snapshot.
pub const MAX_AX_NODES: usize = 200;
/// The longest side of the picture of a page, in pixels.
const PICTURE_SIDE: f64 = 1600.0;
/// The JPEG quality of the picture of a page.
const PICTURE_QUALITY: u8 = 75;
/// The most console errors or failed requests kept per call.
const MAX_PAGE_ERRORS: usize = 10;
/// The longest console or request error message kept.
const MAX_ERROR_CHARS: usize = 300;
/// How long a command may take to be answered.
const COMMAND: Duration = Duration::from_secs(15);
/// How long after an action a navigation may take to begin.
const SETTLE: Duration = Duration::from_secs(1);
/// After `load`, how long the network may stay busy before the page is taken as it is.
const AFTER_LOAD: Duration = Duration::from_secs(3);
/// How often a `wait_for` selector is looked for.
const POLL: Duration = Duration::from_millis(250);
/// How long one free captcha attempt runs when the caller asks for it.
const ATTEMPT_BUDGET: Duration = Duration::from_secs(25);
/// The same for a check that greets the page the call just arrived on.
const AUTO_BUDGET: Duration = Duration::from_secs(10);
/// How long a Cloudflare "Just a moment" page is given: its proof-of-work keeps the challenge
/// renderer busy for around 11 s, and the frame has to be free before a click can land.
const WALL_BUDGET: Duration = Duration::from_secs(60);
/// The same for a wall that greets the page on arrival, so a plain `browse` call clears it
/// without the model having to ask again (and a later explicit attempt still fits the budget).
const AUTO_WALL_BUDGET: Duration = Duration::from_secs(60);
/// A click the check has not answered within this long did not take: try again.
const RECLICK: Duration = Duration::from_secs(5);
/// Clicks after which another will not help.
const MAX_CLICKS: u32 = 6;

/// Installed before any page script runs. CDP-dispatched mouse events report `screenX` and
/// `screenY` as 0, because there is no real screen behind them; a page checking the pointer's
/// screen position (Cloudflare's check among them) sees that. The offset is fixed per call.
const INIT_JS: &str = r#"(() => {
  const dx = 137, dy = 91;
  const cache = new WeakMap();
  const of = (e) => {
    let v = cache.get(e);
    if (!v) { v = { x: e.clientX + dx, y: e.clientY + dy }; cache.set(e, v); }
    return v;
  };
  for (const [prop, pick] of [["screenX", "x"], ["screenY", "y"]]) {
    const d = Object.getOwnPropertyDescriptor(MouseEvent.prototype, prop);
    if (!d || !d.get) continue;
    Object.defineProperty(MouseEvent.prototype, prop, {
      get: new Proxy(d.get, {
        apply(target, self) {
          const v = of(self)[pick];
          return typeof v === "number" ? v : Reflect.apply(target, self, []);
        },
      }),
      configurable: true,
      enumerable: d.enumerable,
    });
  }
})();"#;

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

/// Decides whether the browser may load a page.
#[async_trait]
pub trait Gate: Send {
    /// `Ok` to let the browser load `url` in its main frame; `Err` with the reason not to.
    async fn admit(&mut self, url: &Url) -> Result<(), String>;
}

/// One action on the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Click the element the CSS selector finds, with the mouse. A snapshot ref (`e12` or `@e12`)
    /// is resolved through the accessibility snapshot instead.
    Click(String),
    /// Click the element with this accessibility role and name (case-insensitive).
    ClickAx { role: String, name: String },
    /// Type `text` into the field the selector (or snapshot ref) finds; `submit` presses Enter after.
    Type { selector: String, text: String, submit: bool },
    /// Hover the mouse over the element the selector (or snapshot ref) finds.
    Hover(String),
    /// Check or uncheck a checkbox, radio or ARIA switch.
    Check { target: String, checked: bool },
    /// Choose an option of a `<select>` by value or visible label.
    Select { target: String, value: Option<String>, label: Option<String> },
    /// Press a key: Enter, Tab, Escape, Backspace, Delete, arrows, Home, End, PageUp, PageDown,
    /// Space, or one character.
    Key(String),
    /// Scroll down one screen, or to the bottom.
    Scroll { to_bottom: bool },
    /// Wait this long.
    Wait(Duration),
    /// Wait until the selector finds an element (at most [`MAX_WAIT`]).
    WaitFor(String),
    /// Find a captcha on the page and try to pass it: the free checkbox attempt or the opt-in
    /// paid service configured for the worker.
    Captcha(CaptchaMethod),
}

/// One node of an accessibility snapshot. `id` is a stable reference (`e1`, `e2`, ...) for the
/// call: an action may use it as its target.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AxNode {
    pub id: String,
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    /// State names such as `checked`, `disabled`, `expanded`, `selected`, `level=2`.
    pub properties: Vec<String>,
    /// The backend node id, for resolving an action by ref.
    pub backend_id: Option<i64>,
}

/// How a [`Action::Captcha`] tries to pass a captcha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptchaMethod {
    /// Free: wait for the check to clear on its own, or click its checkbox through the
    /// accessibility tree and real mouse events (at most 25 s, 6 clicks).
    Auto,
    /// The opt-in paid solving service (reCAPTCHA v2/v3/Enterprise and Turnstile only); never
    /// the Cloudflare "Just a moment" page and never hCaptcha.
    Solve,
}

impl CaptchaMethod {
    /// The name the model writes (`auto`, `solve`).
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Solve => "solve",
        }
    }
}

/// How a call handles captchas, and the worker's solver setup.
#[derive(Clone, Debug, Default)]
pub struct CaptchaOptions {
    pub solver: Solver,
    /// Try the free checkbox click on arrival when a captcha widget greets the page.
    pub auto: bool,
}

/// A proxy's credentials for the HTTP proxy-authentication challenge (`Fetch.authRequired`), so
/// they never appear in the browser's command line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxyAuth {
    pub username: String,
    pub password: String,
}

/// What to do in one call.
#[derive(Clone, Debug)]
pub struct Plan {
    pub url: Url,
    /// Wait for this selector after the page loads.
    pub wait_for: Option<String>,
    pub actions: Vec<Action>,
    pub screenshot: bool,
    /// The longest wait for a page to load.
    pub load_timeout: Duration,
    /// Captcha handling for this call.
    pub captcha: CaptchaOptions,
    /// The proxy's credentials, when the configured proxy requires authentication.
    pub proxy_auth: Option<ProxyAuth>,
    /// Take an accessibility snapshot before the actions (giving them refs) and at the end, and
    /// include the final tree in [`Outcome::ax`].
    pub ax: bool,
}

/// What the browser ended on.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    /// The browser's product and version, as it reports them (`Chrome/131.0.6778.85`).
    pub browser: String,
    pub url: String,
    pub title: String,
    /// The rendered document, hidden elements marked `data-andaime-hidden`.
    pub html: String,
    /// The main document's HTTP status and headers, when it came over HTTP.
    pub status: Option<u16>,
    pub headers: Vec<(String, String)>,
    pub screenshot: Option<Vec<u8>>,
    /// The same view as a JPEG in base64, at most 1600 pixels on its longest side: small enough
    /// to show to a model.
    pub picture: Option<String>,
    /// What happened along the way: each action's result, dialogs, pop-ups, slow loads.
    pub notes: Vec<String>,
    /// A navigation the gate refused, and why.
    pub refused: Option<String>,
    /// What happened with a captcha on the page (kind, state, method, cost), when one was found.
    pub captcha: Option<Value>,
    /// The accessibility snapshot taken after the actions, when requested.
    pub ax: Vec<AxNode>,
    /// The snapshot stopped at [`MAX_AX_NODES`].
    pub ax_truncated: bool,
    /// Page console errors and uncaught exceptions seen during the call (first few kept).
    pub console_errors: Vec<String>,
    /// Failed network requests seen during the call (first few kept).
    pub failed_requests: Vec<String>,
    pub console_error_count: u32,
    pub failed_request_count: u32,
}

/// Why the call could not finish.
#[derive(Debug, thiserror::Error)]
pub enum BrowseError {
    #[error(transparent)]
    Cdp(#[from] CdpError),
    /// The browser failed while starting: it never reached the first page. A call can start a
    /// fresh browser once more before reporting a failure.
    #[error("the browser did not start ({method}): {detail}")]
    Startup { method: String, detail: String },
    #[error("the browser refused {method}: {message}")]
    Command { method: String, message: String },
    #[error("the browser did not answer {0} in time")]
    Timeout(String),
    #[error("the page could not be loaded: {0}")]
    Navigation(String),
    #[error("the page's tab crashed or was closed")]
    Crashed,
    #[error("a script on the page failed: {0}")]
    Script(String),
}

/// Runs `plan` on a freshly started browser behind `cdp`. The browser is asked to close at the
/// end, whatever happened.
///
/// # Errors
/// The browser failed or the first page could not be loaded. A refusal by the gate is not an
/// error: the outcome says what was refused.
pub async fn drive<T: Transport>(cdp: Cdp<T>, plan: &Plan, gate: &mut dyn Gate) -> Result<Outcome, BrowseError> {
    let mut d = Driver::new(cdp, gate);
    let result = d.run(plan).await;
    // Ask the browser to quit; it also quits when its pipe closes.
    let _ = d.cdp.send(None, "Browser.close", json!({})).await;
    result
}

struct Driver<'g, T> {
    cdp: Cdp<T>,
    gate: &'g mut dyn Gate,
    /// Answers to the commands waited for, by id.
    answers: std::collections::HashMap<u64, Option<Result<Value, String>>>,
    target: String,
    session: String,
    frame: String,
    /// The main frame's current document and the lifecycle events it reached.
    loader: Option<String>,
    lifecycle: HashSet<String>,
    load_at: Option<Instant>,
    /// Main-frame loads begun.
    started: u32,
    pages: u32,
    out: Outcome,
    crashed: bool,
    /// The browser's own user agent, as `Browser.getVersion` reports it.
    user_agent: String,
    /// Out-of-process iframe sessions attached to this page (a captcha widget's frame, a
    /// sign-in provider's). Only this page's frames.
    children: Vec<String>,
    /// Captcha handling for this call.
    captcha: CaptchaOptions,
    /// Set once the browser is set up and the first page is about to load: failures before it
    /// are start-up failures (the browser never loaded anything, so a retry is safe).
    ready: bool,
    /// The proxy's credentials, answered to a proxy authentication challenge.
    proxy_auth: Option<ProxyAuth>,
    /// Snapshot refs (`e1`, `e2`, ...) to backend node ids from the latest snapshot.
    refs: HashMap<String, i64>,
    /// The latest accessibility snapshot, whether or not it is reported in the outcome.
    ax_nodes: Vec<AxNode>,
    /// Network requests by id, for naming failed requests.
    requests: HashMap<String, String>,
    /// Set for [`look`]: what its pages load. They are the agent's own, served to nobody else.
    own: Option<look::Watch>,
}

impl<'g, T: Transport> Driver<'g, T> {
    fn new(cdp: Cdp<T>, gate: &'g mut dyn Gate) -> Self {
        Self {
            cdp,
            gate,
            answers: std::collections::HashMap::new(),
            target: String::new(),
            session: String::new(),
            frame: String::new(),
            loader: None,
            lifecycle: HashSet::new(),
            load_at: None,
            started: 0,
            pages: 0,
            out: Outcome::default(),
            crashed: false,
            user_agent: String::new(),
            children: Vec::new(),
            captcha: CaptchaOptions::default(),
            ready: false,
            proxy_auth: None,
            refs: HashMap::new(),
            ax_nodes: Vec::new(),
            requests: HashMap::new(),
            own: None,
        }
    }

    /// Opens the call's tab and turns on what every page needs reported.
    async fn open_tab(&mut self) -> Result<(), BrowseError> {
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

    /// Has every document the tab asks for go through [`Driver::on_paused`] from now on.
    async fn pause_documents(&mut self) -> Result<(), BrowseError> {
        let documents = |stage: &str| json!({"urlPattern": "*", "resourceType": "Document", "requestStage": stage});
        self.page(
            "Fetch.enable",
            json!({"patterns": [documents("Request"), documents("Response")], "handleAuthRequests": true}),
        )
        .await?;
        let tree = self.page("Page.getFrameTree", json!({})).await?;
        self.frame = tree.pointer("/frameTree/frame/id").and_then(Value::as_str).unwrap_or_default().to_owned();
        Ok(())
    }

    async fn run(&mut self, plan: &Plan) -> Result<Outcome, BrowseError> {
        self.captcha = plan.captcha.clone();
        self.proxy_auth = plan.proxy_auth.clone();
        self.open_tab().await?;
        // A page-script hook, focus and front: under Xvfb a document has no window-manager focus
        // (`document.hasFocus()` is false) and a browser check ignores clicks in an unfocused
        // document; CDP mouse events also carry no screen coordinates without a real screen.
        let _ = self.page("Page.addScriptToEvaluateOnNewDocument", json!({"source": INIT_JS})).await;
        let _ = self.page("Emulation.setFocusEmulationEnabled", json!({"enabled": true})).await;
        let _ = self.page("Page.bringToFront", json!({})).await;
        // Attach the page's out-of-process iframes (a captcha widget's own frame) so the free
        // click can read and click their checkbox. Never wait at start: these are not tabs.
        let _ = self
            .page("Target.setAutoAttach", json!({"autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true}))
            .await;
        self.pause_documents().await?;
        self.ready = true;

        self.navigate(&plan.url, plan.load_timeout).await?;
        if self.out.refused.is_none() {
            self.out.url = plan.url.to_string();
        }
        if let Some(selector) = &plan.wait_for {
            self.wait_for(selector, MAX_WAIT).await?;
        }
        if plan.captcha.auto && self.out.refused.is_none() {
            self.auto_captcha(plan.load_timeout).await?;
        }
        if plan.ax
            && self.out.refused.is_none()
            && let Err(e) = self.snapshot_ax(false).await
        {
            self.out.notes.push(format!("the accessibility tree could not be read: {e}"));
        }
        for (i, action) in plan.actions.iter().take(MAX_ACTIONS).enumerate() {
            if self.out.refused.is_some() {
                self.out.notes.push(format!("actions {} and after were not run", i + 1));
                break;
            }
            if let Err(stop) = self.act(action, plan.load_timeout).await? {
                self.out.notes.push(format!("action {}: {stop}; the actions after it were not run", i + 1));
                break;
            }
        }
        self.extract().await?;
        if plan.ax
            && let Err(e) = self.snapshot_ax(true).await
        {
            self.out.notes.push(format!("the accessibility tree could not be read: {e}"));
        }
        if plan.screenshot {
            let shot = self.page("Page.captureScreenshot", json!({"format": "png"})).await?;
            let data = text(&shot, "data");
            match base64::engine::general_purpose::STANDARD.decode(data) {
                Ok(bytes) if !bytes.is_empty() => self.out.screenshot = Some(bytes),
                _ => self.out.notes.push("the screenshot could not be taken".to_owned()),
            }
            self.out.picture = self.picture().await;
        }
        Ok(std::mem::take(&mut self.out))
    }

    /// What the window shows now as a JPEG in base64, at most [`PICTURE_SIDE`] on its longest
    /// side. `None` when the browser cannot take it: the screenshot was saved all the same.
    async fn picture(&mut self) -> Option<String> {
        let metrics = self.page("Page.getLayoutMetrics", json!({})).await.ok()?;
        let view = metrics.get("cssVisualViewport")?;
        let (width, height) = (num(view, "clientWidth"), num(view, "clientHeight"));
        let longest = width.max(height);
        if longest < 1.0 {
            return None;
        }
        let clip = json!({
            "x": num(view, "pageX"),
            "y": num(view, "pageY"),
            "width": width,
            "height": height,
            "scale": (PICTURE_SIDE / longest).min(1.0),
        });
        let shot = json!({"format": "jpeg", "quality": PICTURE_QUALITY, "clip": clip});
        let shot = self.page("Page.captureScreenshot", shot).await.ok()?;
        Some(text(&shot, "data").to_owned()).filter(|data| !data.is_empty())
    }

    /// A command to the page's session.
    async fn page(&mut self, method: &str, params: Value) -> Result<Value, BrowseError> {
        let session = self.session.clone();
        self.call(Some(&session), method, params).await
    }

    /// Sends a command and waits for its answer, handling events meanwhile.
    async fn call(&mut self, session: Option<&str>, method: &str, params: Value) -> Result<Value, BrowseError> {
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
    async fn pump_until(&mut self, deadline: Instant, done: impl Fn(&Self) -> bool) -> Result<bool, BrowseError> {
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
    async fn pump(&mut self) -> Result<(), BrowseError> {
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
        if ours && let Some(own) = &mut self.own {
            own.event(method, params);
        }
        let main = |p: &Value| p.get("frameId").and_then(Value::as_str) == Some(self.frame.as_str());
        match method {
            "Fetch.requestPaused" if ours => self.on_paused(params).await?,
            "Fetch.authRequired" if ours => {
                let id = text(params, "requestId").to_owned();
                let proxy = params.pointer("/authChallenge/source").and_then(Value::as_str) == Some("Proxy");
                let answer = match (&self.proxy_auth, proxy) {
                    (Some(auth), true) => {
                        json!({"response": "ProvideCredentials", "username": auth.username, "password": auth.password})
                    }
                    _ => json!({"response": "Default"}),
                };
                let session = self.session.clone();
                self.fire(
                    Some(&session),
                    "Fetch.continueWithAuth",
                    json!({"requestId": id, "authChallengeResponse": answer}),
                )
                .await?;
            }
            "Page.lifecycleEvent" if ours && main(params) => {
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
            "Page.frameStartedLoading" if ours && main(params) => self.started += 1,
            "Page.javascriptDialogOpening" if ours => {
                let kind = text(params, "type").to_owned();
                let session = self.session.clone();
                self.fire(Some(&session), "Page.handleJavaScriptDialog", json!({"accept": false})).await?;
                self.out.notes.push(format!("a {kind} dialog was dismissed"));
            }
            "Runtime.exceptionThrown" if ours => {
                let details = params.get("exceptionDetails").cloned().unwrap_or(Value::Null);
                let desc = details
                    .pointer("/exception/description")
                    .and_then(Value::as_str)
                    .or_else(|| details.get("text").and_then(Value::as_str))
                    .unwrap_or("an uncaught exception");
                let first = desc.lines().next().unwrap_or(desc).trim();
                let url = text(&details, "url");
                let line = details.get("lineNumber").and_then(Value::as_u64).map(|l| l + 1);
                let message = match (url.is_empty(), line) {
                    (false, Some(line)) => format!("{first} ({url}:{line})"),
                    (false, None) => format!("{first} ({url})"),
                    _ => first.to_owned(),
                };
                self.note_console_error(&message);
            }
            "Runtime.consoleAPICalled" if ours => {
                let kind = text(params, "type");
                if kind == "error" || kind == "assert" {
                    let args = params.get("args").and_then(Value::as_array).cloned().unwrap_or_default();
                    let text_of_arg = |arg: &Value| -> String {
                        arg.get("value")
                            .map(|v| match v {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            })
                            .or_else(|| arg.get("description").and_then(Value::as_str).map(str::to_owned))
                            .unwrap_or_default()
                    };
                    let joined: Vec<String> = args.iter().map(text_of_arg).filter(|s| !s.is_empty()).collect();
                    let body = if joined.is_empty() { "console error".to_owned() } else { joined.join(" ") };
                    self.note_console_error(&format!("console.{kind}: {body}"));
                }
            }
            "Log.entryAdded" if ours || session.is_none() => {
                let entry = params.get("entry").cloned().unwrap_or(Value::Null);
                if text(&entry, "level").eq_ignore_ascii_case("error") {
                    let message = text(&entry, "text").trim();
                    let url = text(&entry, "url");
                    let line = text(&entry, "lineNumber");
                    if !message.is_empty() {
                        let full = if url.is_empty() {
                            message.to_owned()
                        } else if line.is_empty() || line == "0" {
                            format!("{message} ({url})")
                        } else {
                            format!("{message} ({url}:{line})")
                        };
                        self.note_console_error(&full);
                    }
                }
            }
            "Network.requestWillBeSent" if ours => {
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
            "Network.responseReceived" if ours => {
                let status = params.pointer("/response/status").and_then(Value::as_u64).unwrap_or(0);
                if status >= 400 {
                    let url = params.pointer("/response/url").and_then(Value::as_str).unwrap_or_default();
                    self.note_failed_request(&format!("HTTP {status} {}", shorten_line(url, 160)));
                }
            }
            "Network.loadingFailed" if ours => {
                let id = text(params, "requestId");
                let reason = text(params, "errorText");
                if !reason.is_empty() && reason != "net::ERR_ABORTED" {
                    let what = self.requests.remove(id).unwrap_or_else(|| format!("request {id}"));
                    self.note_failed_request(&format!("{what}: {reason}"));
                }
            }
            "Target.targetCreated" => {
                let info = params.get("targetInfo").cloned().unwrap_or(Value::Null);
                let id = text(&info, "targetId").to_owned();
                if text(&info, "type") == "page" && !self.target.is_empty() && id != self.target {
                    self.fire(None, "Target.closeTarget", json!({"targetId": id})).await?;
                    self.out.notes.push("a pop-up window was closed".to_owned());
                }
            }
            "Inspector.targetCrashed" | "Inspector.detached" if ours => self.crashed = true,
            "Target.attachedToTarget" if ours => {
                let info = params.get("targetInfo").cloned().unwrap_or(Value::Null);
                let child = text(params, "sessionId").to_owned();
                if text(&info, "type") == "iframe" && !child.is_empty() && !self.children.contains(&child) {
                    self.children.push(child);
                }
            }
            "Target.detachedFromTarget" => {
                let child = text(params, "sessionId");
                self.children.retain(|s| s != child);
                if child == self.session {
                    self.crashed = true;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// A document request paused by `Fetch`: before it is sent, the gate decides for the main
    /// frame; once answered, the main frame's status and headers are kept.
    async fn on_paused(&mut self, params: &Value) -> Result<(), BrowseError> {
        let id = text(params, "requestId").to_owned();
        let session = self.session.clone();
        let main = text(params, "frameId") == self.frame;
        if let Some(status) = params.get("responseStatusCode").and_then(Value::as_u64) {
            if main {
                self.out.status = u16::try_from(status).ok();
                self.out.headers = params
                    .get("responseHeaders")
                    .and_then(Value::as_array)
                    .map(|hs| hs.iter().map(|h| (text(h, "name").to_owned(), text(h, "value").to_owned())).collect())
                    .unwrap_or_default();
            }
            return self.fire(Some(&session), "Fetch.continueRequest", json!({"requestId": id})).await;
        }
        if params.get("responseErrorReason").is_some() || !main {
            return self.fire(Some(&session), "Fetch.continueRequest", json!({"requestId": id})).await;
        }
        let raw = params.pointer("/request/url").and_then(Value::as_str).unwrap_or_default();
        self.pages += 1;
        let verdict = if self.pages > MAX_PAGES {
            Err(format!("this call already loaded {MAX_PAGES} pages, the most one call may"))
        } else {
            match Url::parse(raw) {
                Ok(url) => self.gate.admit(&url).await,
                Err(_) => Err(format!("`{raw}` is not a web address")),
            }
        };
        match verdict {
            Ok(()) => self.fire(Some(&session), "Fetch.continueRequest", json!({"requestId": id})).await,
            Err(reason) => {
                self.out.refused = Some(format!("{raw}: {reason}"));
                self.fire(
                    Some(&session),
                    "Fetch.failRequest",
                    json!({"requestId": id, "errorReason": "BlockedByClient"}),
                )
                .await
            }
        }
    }

    /// Loads `url` and waits until it settles.
    async fn navigate(&mut self, url: &Url, timeout: Duration) -> Result<(), BrowseError> {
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
    async fn settle(&mut self, timeout: Duration) -> Result<(), BrowseError> {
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

    /// Runs one action. `Ok(Err(why))` when it could not be done on this page.
    async fn act(&mut self, action: &Action, timeout: Duration) -> Result<Result<(), String>, BrowseError> {
        match action {
            Action::Click(target) => {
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
            }
            Action::ClickAx { role, name } => {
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
            }
            Action::Hover(target) => {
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
            }
            Action::Check { target, checked } => {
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
                if currently == *checked {
                    let word = if *checked { "checked" } else { "unchecked" };
                    self.out.notes.push(format!("`{target}` was already {word}"));
                } else {
                    self.click_at(num(&state, "x"), num(&state, "y")).await?;
                    self.settle(timeout).await?;
                    let word = if *checked { "checked" } else { "unchecked" };
                    self.out.notes.push(format!("{word} `{target}`"));
                }
            }
            Action::Select { target, value, label } => {
                let result = match self.select_option(target, value.as_deref(), label.as_deref()).await {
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
                    }
                    Some("notselect") => return Ok(Err(format!("`{target}` is not a <select> element"))),
                    Some("disabled") => return Ok(Err(format!("`{target}` is disabled"))),
                    Some("nomatch") => {
                        let options: Vec<String> = result
                            .get("options")
                            .and_then(Value::as_array)
                            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                            .unwrap_or_default();
                        return Ok(Err(format!(
                            "`{target}` has no matching option{}",
                            if options.is_empty() {
                                String::new()
                            } else {
                                format!("; options: {}", options.join(", "))
                            }
                        )));
                    }
                    _ => return Ok(Err(format!("`{target}` could not be set"))),
                }
            }
            Action::Key(key) => {
                let press = match key_press(key) {
                    Ok(press) => press,
                    Err(why) => return Ok(Err(why)),
                };
                let session = self.session.clone();
                let mut down = json!({
                    "type": "keyDown",
                    "key": press.key,
                    "code": press.code,
                    "windowsVirtualKeyCode": press.vk,
                    "nativeVirtualKeyCode": press.vk,
                });
                if let Some(text) = &press.text
                    && let Some(map) = down.as_object_mut()
                {
                    map.insert("text".to_owned(), json!(text));
                    map.insert("unmodifiedText".to_owned(), json!(text));
                }
                self.call(Some(&session), "Input.dispatchKeyEvent", down).await?;
                let up = json!({
                    "type": "keyUp",
                    "key": press.key,
                    "code": press.code,
                    "windowsVirtualKeyCode": press.vk,
                    "nativeVirtualKeyCode": press.vk,
                });
                self.call(Some(&session), "Input.dispatchKeyEvent", up).await?;
                self.settle(timeout).await?;
                self.out.notes.push(format!("pressed {key}"));
            }
            Action::Type { selector, text, submit } => {
                let backend = match self.resolve_ref(selector).await {
                    Ok(backend) => backend,
                    Err(why) => return Ok(Err(why)),
                };
                let field = if let Some(backend) = backend {
                    match self.node_call(backend, REF_FIELD_JS, json!([])).await {
                        Some(Value::String(status)) => status,
                        _ => "none".to_owned(),
                    }
                } else {
                    let field = self.eval(&format!("({FIELD_JS})({})", js_string(selector))).await?;
                    field.as_str().unwrap_or("none").to_owned()
                };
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
                if *submit {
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
                    if *submit { " and pressed Enter" } else { "" }
                ));
            }
            Action::Scroll { to_bottom } => {
                let script = if *to_bottom {
                    "window.scrollTo(0, document.documentElement.scrollHeight)"
                } else {
                    "window.scrollBy(0, Math.round(window.innerHeight * 0.9))"
                };
                self.eval(script).await?;
                self.settle(timeout).await?;
                self.out.notes.push(if *to_bottom { "scrolled to the bottom" } else { "scrolled down" }.to_owned());
            }
            Action::Wait(time) => {
                let time = (*time).min(MAX_WAIT);
                self.pump_until(Instant::now() + time, |_| false).await?;
                self.out.notes.push(format!("waited {} ms", time.as_millis()));
            }
            Action::WaitFor(selector) => {
                if !self.wait_for(selector, MAX_WAIT).await? {
                    return Ok(Err(format!("`{selector}` did not appear within {} s", MAX_WAIT.as_secs())));
                }
            }
            Action::Captcha(method) => {
                if self.out.refused.is_some() {
                    return Ok(Err("the page was not loaded".to_owned()));
                }
                return self.captcha_action(*method, timeout).await;
            }
        }
        Ok(Ok(()))
    }

    /// The CSS selector or snapshot ref resolved to a backend node id, if it is a ref. `None`
    /// means a CSS selector. A snapshot is taken lazily when an action uses a ref and none exists.
    async fn resolve_ref(&mut self, target: &str) -> Result<Option<i64>, String> {
        let Some(key) = ref_key(target) else { return Ok(None) };
        if self.refs.is_empty() {
            self.snapshot_ax(false).await.map_err(|e| format!("the accessibility tree could not be read: {e}"))?;
        }
        match self.refs.get(key).copied() {
            Some(backend) => Ok(Some(backend)),
            None => Err(format!("the accessibility snapshot has no element `{key}`; use a CSS selector or `click_ax`")),
        }
    }

    /// The centre of an element the CSS selector or snapshot ref names, or `None` when nothing
    /// matches.
    async fn target_center(&mut self, target: &str) -> Result<Option<(f64, f64)>, String> {
        if let Some(backend) = self.resolve_ref(target).await? {
            return Ok(self.center_of(backend).await);
        }
        let at = self.eval(&format!("({CLICK_JS})({})", js_string(target))).await.map_err(|e| e.to_string())?;
        if at.is_null() {
            return Ok(None);
        }
        if at.get("hidden").and_then(Value::as_bool) == Some(true) {
            return Err(format!("the element `{target}` is not visible"));
        }
        Ok(Some((num(&at, "x"), num(&at, "y"))))
    }

    async fn hover_point(&mut self, target: &str) -> Result<Option<(f64, f64)>, String> {
        if let Some(backend) = self.resolve_ref(target).await? {
            return Ok(self.center_of(backend).await);
        }
        let at = self.eval(&format!("({HOVER_JS})({})", js_string(target))).await.map_err(|e| e.to_string())?;
        if at.is_null() {
            return Ok(None);
        }
        if at.get("hidden").and_then(Value::as_bool) == Some(true) {
            return Err(format!("the element `{target}` is not visible"));
        }
        Ok(Some((num(&at, "x"), num(&at, "y"))))
    }

    /// The state of a checkbox/switch the selector or snapshot ref names, for [`Action::Check`].
    async fn check_state(&mut self, target: &str) -> Result<Option<Value>, String> {
        if let Some(backend) = self.resolve_ref(target).await? {
            let state = self.node_call(backend, CHECK_REF_JS, json!([])).await.unwrap_or(Value::Null);
            if state.is_null() {
                return Err(format!("the element `{target}` from the snapshot is not on the page now"));
            }
            return Ok(Some(state));
        }
        let state = self.eval(&format!("({CHECK_JS})({})", js_string(target))).await.map_err(|e| e.to_string())?;
        if state.is_null() {
            return Ok(None);
        }
        Ok(Some(state))
    }

    /// Chooses an option of a `<select>` the selector or snapshot ref names.
    async fn select_option(
        &mut self,
        target: &str,
        value: Option<&str>,
        label: Option<&str>,
    ) -> Result<Option<Value>, String> {
        if let Some(backend) = self.resolve_ref(target).await? {
            let args = json!([
                {"value": value.unwrap_or_default(), "type": "string"},
                {"value": label.unwrap_or_default(), "type": "string"}
            ]);
            let result = self.node_call(backend, SELECT_REF_JS, args).await.unwrap_or(Value::Null);
            if result.is_null() {
                return Err(format!("the element `{target}` from the snapshot is not on the page now"));
            }
            return Ok(Some(result));
        }
        let result = self
            .eval(&format!(
                "({SELECT_JS})({}, {}, {})",
                js_string(target),
                js_string(value.unwrap_or_default()),
                js_string(label.unwrap_or_default())
            ))
            .await
            .map_err(|e| e.to_string())?;
        if result.is_null() {
            return Ok(None);
        }
        Ok(Some(result))
    }

    /// An element's centre in the main frame, after scrolling it into view.
    async fn center_of(&mut self, backend: i64) -> Option<(f64, f64)> {
        let session = self.session.clone();
        let _ = self.call(Some(&session), "DOM.scrollIntoViewIfNeeded", json!({"backendNodeId": backend})).await;
        let bm = self.call(Some(&session), "DOM.getBoxModel", json!({"backendNodeId": backend})).await.ok()?;
        let q = bm.pointer("/model/content")?.as_array()?;
        if q.len() < 8 {
            return None;
        }
        let xs: Vec<f64> = [0, 2, 4, 6].iter().filter_map(|i| q.get(*i)?.as_f64()).collect();
        let ys: Vec<f64> = [1, 3, 5, 7].iter().filter_map(|i| q.get(*i)?.as_f64()).collect();
        if xs.len() != 4 || ys.len() != 4 {
            return None;
        }
        let (min_x, max_x) =
            xs.iter().copied().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)));
        let (min_y, max_y) =
            ys.iter().copied().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)));
        if !(min_x.is_finite() && max_x.is_finite() && min_y.is_finite() && max_y.is_finite()) {
            return None;
        }
        Some(((min_x + max_x) / 2.0, (min_y + max_y) / 2.0))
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

    /// Takes an accessibility snapshot of the main page, assigning refs `e1`, `e2`, ... that later
    /// actions in the same call can use. `report` also stores it as the outcome's snapshot; refs
    /// alone are updated either way.
    async fn snapshot_ax(&mut self, report: bool) -> Result<(), BrowseError> {
        let session = self.session.clone();
        let _ = self.call(Some(&session), "Accessibility.enable", json!({})).await;
        let tree = self.call(Some(&session), "Accessibility.getFullAXTree", json!({})).await?;
        let nodes = tree.get("nodes").and_then(Value::as_array).cloned().unwrap_or_default();
        let max = u32::try_from(MAX_AX_NODES).unwrap_or(u32::MAX);
        let mut out = Vec::new();
        let mut refs = HashMap::new();
        let mut counter = 0u32;
        let mut truncated = false;
        for node in &nodes {
            if node.get("ignored").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let role = node.pointer("/role/value").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
            if role.is_empty() || noise_role(&role) {
                continue;
            }
            let name = node.pointer("/name/value").and_then(Value::as_str).unwrap_or("").trim().to_owned();
            let value = ax_value(node);
            let properties = ax_properties(node);
            if name.is_empty()
                && value.is_none()
                && properties.is_empty()
                && !landmark_role(&role)
                && !interactive_role(&role)
            {
                continue;
            }
            if counter >= max {
                truncated = true;
                break;
            }
            counter += 1;
            let id = format!("e{counter}");
            let backend = node.get("backendDOMNodeId").and_then(Value::as_i64);
            if let Some(backend) = backend {
                refs.insert(id.clone(), backend);
            }
            out.push(AxNode { id, role, name, value, properties, backend_id: backend });
        }
        self.refs = refs;
        self.ax_nodes = out;
        if report {
            self.out.ax = self.ax_nodes.clone();
            self.out.ax_truncated = truncated;
        }
        Ok(())
    }

    /// Finds a node by accessibility role and name in the latest snapshot.
    fn find_ax(&self, role: &str, name: &str) -> Result<AxNode, String> {
        let role = role.trim().to_ascii_lowercase();
        let wanted = normalize_space(name);
        if wanted.is_empty() {
            return Err("click_ax needs a non-empty name".to_owned());
        }
        if let Some(node) = self.ax_nodes.iter().find(|n| n.role == role && normalize_space(&n.name) == wanted) {
            return Ok(node.clone());
        }
        let contains: Vec<&AxNode> =
            self.ax_nodes.iter().filter(|n| n.role == role && normalize_space(&n.name).contains(&wanted)).collect();
        match contains.len() {
            1 => contains.first().map(|n| (*n).clone()).ok_or_else(|| "no matching element".to_owned()),
            0 => Err(format!("no {role} named \"{name}\" was found in the accessibility snapshot")),
            count => Err(format!("{count} {role}s match \"{name}\"; use a CSS selector or a more exact name")),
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

    /// Waits until `selector` finds an element. Returns whether it did.
    async fn wait_for(&mut self, selector: &str, max: Duration) -> Result<bool, BrowseError> {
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
    async fn sleep(&mut self, time: Duration) -> Result<(), BrowseError> {
        self.pump_until(Instant::now() + time, |_| false).await.map(drop)
    }

    /// Detects a captcha on the page: the DOM with shadow roots pierced, then the response field
    /// token check in the page world. `None` when the page could not be read (it is between
    /// documents).
    async fn detect_captcha(&mut self) -> Option<Detected> {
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

    /// Calls `function` on the DOM node a backend id names (a response field may sit in a closed
    /// shadow root, where `document.querySelectorAll` cannot see it and a `value` attribute is
    /// not the live property). Returns the function's value.
    async fn node_call(&mut self, backend: i64, function: &str, args: Value) -> Option<Value> {
        let obj = self.page("DOM.resolveNode", json!({"backendNodeId": backend})).await.ok()?;
        let object_id = obj.pointer("/object/objectId")?.as_str()?.to_owned();
        let r = self
            .page(
                "Runtime.callFunctionOn",
                json!({"objectId": object_id, "functionDeclaration": function, "arguments": args,
                       "returnByValue": true}),
            )
            .await
            .ok()?;
        r.pointer("/result/value").cloned()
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
    async fn set_turnstile_value(&mut self, backend: i64, token: &str) -> bool {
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
    async fn ax_checkbox(&mut self, session: &str, require_name: bool) -> Option<(i64, bool)> {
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
    async fn node_box(&mut self, session: &str, backend: i64) -> Option<(f64, f64)> {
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
    async fn press_space(&mut self, session: &str) {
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
    async fn click_in_frame(&mut self, session: &str, x: f64, y: f64) {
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

    /// The page is showing a finished document: not blank, not the browser's error page, not
    /// still loading. A pass is not believed on a page in between.
    async fn page_settled(&mut self) -> bool {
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
    async fn solve_wall(&mut self, budget: Duration) -> (bool, u32) {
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

    /// The free pass: the widget is driven from its own accessibility tree. The checkbox
    /// appearing is the moment to click it; the checked state, a token in the page's field, or
    /// the wall's own page being replaced by the site is the verdict.
    async fn free_click(&mut self, kind: Kind, budget: Duration) -> (bool, u32) {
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

    /// Finds a captcha that greets the page the call just arrived on and tries the free pass
    /// once, for a short budget. A check that remains is reported for the model to ask for
    /// `solve` (when a service is set up) or move on.
    async fn auto_captcha(&mut self, timeout: Duration) -> Result<(), BrowseError> {
        let Some(d) = self.detect_captcha().await else { return Ok(()) };
        if !d.found() {
            return Ok(());
        }
        let Some(kind) = d.kind else { return Ok(()) };
        if d.passed {
            self.out.captcha = Some(json!({"kind": kind.id(), "state": "passed", "method": "auto"}));
            return Ok(());
        }
        let greets = kind == Kind::CloudflareChallenge
            || (d.challenge.is_none() && (d.checkbox.is_some() || d.widget.is_some()));
        if !greets {
            self.out.notes.push(format!("{} Use {{\"captcha\": \"auto\"}} to try it.", d.describe()));
            self.out.captcha = Some(json!({"kind": kind.id(), "state": captcha_state(&d), "method": "auto"}));
            return Ok(());
        }
        let (passed, clicks) = if kind == Kind::CloudflareChallenge {
            self.solve_wall(AUTO_WALL_BUDGET).await
        } else {
            self.free_click(kind, AUTO_BUDGET).await
        };
        if passed {
            self.out.notes.push(format!("captcha: the {} passed for free ({})", kind.label(), click_phrase(clicks)));
            self.out.captcha = Some(json!({"kind": kind.id(), "state": "passed", "method": "auto"}));
            if self.out.refused.is_none() {
                self.settle(timeout).await?;
            }
        } else {
            let after = self.detect_captcha().await.unwrap_or_default();
            let challenge = after.challenge.is_some();
            let next = if matches!(kind, Kind::HCaptcha | Kind::CloudflareChallenge) {
                "the free attempt is all there is for it: use another source"
            } else {
                "use {\"captcha\": \"solve\"} when a solving service is set up on the worker, or another source"
            };
            self.out.notes.push(format!(
                "captcha: the {} did not pass{}; {next}",
                kind.label(),
                if challenge { " (it shows a challenge)" } else { "" }
            ));
            self.out.captcha = Some(
                json!({"kind": kind.id(), "state": if challenge { "challenge" } else { "waiting" }, "method": "auto"}),
            );
        }
        Ok(())
    }

    /// The `captcha` action: detect, then the free attempt or the paid solver.
    async fn captcha_action(
        &mut self,
        method: CaptchaMethod,
        timeout: Duration,
    ) -> Result<Result<(), String>, BrowseError> {
        let Some(d) = self.detect_captcha().await else {
            self.out.notes.push("the page could not be read for a captcha".to_owned());
            return Ok(Ok(()));
        };
        let Some(kind) = d.kind else {
            self.out.captcha = Some(json!({"kind": null, "state": "none", "method": method.id()}));
            self.out.notes.push("no captcha found on the page".to_owned());
            return Ok(Ok(()));
        };
        if d.passed {
            self.out.captcha = Some(json!({"kind": kind.id(), "state": "passed", "method": method.id()}));
            self.out.notes.push(format!("captcha: the {} has passed already", kind.label()));
            return Ok(Ok(()));
        }
        match method {
            CaptchaMethod::Auto => {
                let (passed, clicks) = if kind == Kind::CloudflareChallenge {
                    self.solve_wall(WALL_BUDGET).await
                } else {
                    self.free_click(kind, ATTEMPT_BUDGET).await
                };
                if passed {
                    self.out.captcha = Some(json!({"kind": kind.id(), "state": "passed", "method": "auto"}));
                    self.out.notes.push(format!(
                        "captcha: the {} passed for free ({})",
                        kind.label(),
                        click_phrase(clicks)
                    ));
                    if self.out.refused.is_none() {
                        self.settle(timeout).await?;
                    }
                    return Ok(Ok(()));
                }
                let after = self.detect_captcha().await.unwrap_or_default();
                let challenge = after.challenge.is_some();
                self.out.captcha = Some(
                    json!({"kind": kind.id(), "state": if challenge { "challenge" } else { "waiting" }, "method": "auto"}),
                );
                let why = if challenge {
                    ": it shows a challenge (images or a puzzle)"
                } else if clicks > 0 {
                    " after a click on its checkbox"
                } else {
                    " yet"
                };
                let next = if matches!(kind, Kind::HCaptcha | Kind::CloudflareChallenge) {
                    "the free attempt is all there is for it: use another source"
                } else {
                    "try {\"captcha\": \"solve\"} when a solving service is set up on the worker, or use another source"
                };
                self.out.notes.push(format!("captcha: the {} did not pass{why}; {next}", kind.label()));
                Ok(Ok(()))
            }
            CaptchaMethod::Solve => match self.paid_solve(kind, &d).await {
                Ok(text) => {
                    if self.out.refused.is_none() {
                        self.settle(timeout).await?;
                    }
                    self.out.notes.push(text);
                    Ok(Ok(()))
                }
                Err(e) => {
                    self.out.captcha = Some(json!({"kind": kind.id(), "state": "failed", "method": "solve"}));
                    Ok(Err(e))
                }
            },
        }
    }

    /// The paid solve: asks the configured service (reCAPTCHA v2/v3/Enterprise and Turnstile
    /// only, never the Cloudflare "Just a moment" page or hCaptcha), under the daily cap, then
    /// hands the token to the page. Nothing is sent unless a key and a spend file are configured.
    async fn paid_solve(&mut self, kind: Kind, d: &Detected) -> Result<String, String> {
        if matches!(kind, Kind::CloudflareChallenge | Kind::HCaptcha) {
            return Err(captcha_solver::unsupported(Service::TwoCaptcha, kind));
        }
        // A cloned setup: the driver is borrowed mutably below.
        let solver = self.captcha.solver.clone();
        let Some(service) = solver.service() else {
            return Err(
                "no captcha solving service is set up on this worker: set TWOCAPTCHA_API_KEY or CAPMONSTER_API_KEY (and \
                 ANDAIME_CAPTCHA_SERVICE when both are set) in the worker's environment; the free attempt is \
                 {\"captcha\": \"auto\"}, or use another source"
                    .to_owned(),
            );
        };
        let cap = solver.daily_cap_usd();
        if cap <= 0.0 || !cap.is_finite() {
            return Err("paid captcha solving is turned off on this worker (ANDAIME_CAPTCHA_DAILY_CAP_USD=0): use \
                 {\"captcha\": \"auto\"} or another source"
                .to_owned());
        }
        let Some(price) = captcha_solver::max_price(service, kind) else {
            return Err(captcha_solver::unsupported(service, kind));
        };
        let Some(spend) = solver.spend() else {
            return Err("paid captcha solving needs a data directory to record today's spend; none is set".to_owned());
        };
        let site_key = d.site_key.clone().unwrap_or_default();
        if site_key.is_empty() {
            return Err(format!(
                "the {}'s site key was not found on the page, so it cannot be sent to a service; use another source",
                kind.label()
            ));
        }
        let url = self.current_url().await;
        let task = captcha_solver::Task {
            kind,
            page_url: captcha_solver::page_address(&url),
            site_key,
            user_agent: self.user_agent.clone(),
            action: d.action.clone(),
            enterprise_s: None,
        };
        if let Err(spent) = spend.reserve(price, cap) {
            return Err(format!(
                "today's captcha budget is used up ({} of {}; raise ANDAIME_CAPTCHA_DAILY_CAP_USD on the worker); use \
                 {{\"captcha\": \"auto\"}} or another source",
                usd(spent),
                usd(cap)
            ));
        }
        let solved = match captcha_solver::solve(&solver, service, &task).await {
            Ok(s) => s,
            Err(e) => {
                // A task the service got may be charged for even when it failed or timed out: it
                // stays counted at its list price.
                spend.settle(price, if e.created { price } else { 0.0 });
                return Err(format!("{e}. Nothing was handed to the page"));
            }
        };
        spend.settle(price, solved.cost_usd);
        if kind == Kind::Turnstile {
            for backend in &d.turnstile_inputs {
                let _ = self.set_turnstile_value(*backend, &solved.token).await;
            }
        }
        let did =
            self.eval(&captcha::inject_js(&solved.token, kind, d.callback.as_deref())).await.unwrap_or(Value::Null);
        let callback = did.as_array().is_some_and(|a| a.iter().any(|v| v.as_str() == Some("callback")));
        let cost =
            if solved.reported { usd(solved.cost_usd) } else { format!("{} (list price)", usd(solved.cost_usd)) };
        let spent = spend.today();
        self.out.captcha = Some(json!({
            "kind": kind.id(), "state": "passed", "method": "solve",
            "cost_usd": solved.cost_usd, "service": service.id(),
        }));
        Ok(format!(
            "captcha: the {} solved by {} for {cost}; the token is in the page{}. Today's solving spend: {} of {}.",
            kind.label(),
            service.label(),
            if callback { " and its callback was called" } else { "'s response field (submit the form now)" },
            usd(spent),
            usd(cap)
        ))
    }

    /// The page's current address, as the browser reports it.
    async fn current_url(&mut self) -> String {
        match self.eval("location.href").await {
            Ok(Value::String(s)) if !s.is_empty() => s,
            _ => self.out.url.clone(),
        }
    }

    /// Takes the final URL, title and rendered HTML, hidden elements marked.
    async fn extract(&mut self) -> Result<(), BrowseError> {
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
    async fn eval(&mut self, expression: &str) -> Result<Value, BrowseError> {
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

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn num(v: &Value, key: &str) -> f64 {
    v.get(key).and_then(Value::as_f64).unwrap_or_default()
}

/// `s` as a JavaScript string literal.
fn js_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned())
}

/// The snapshot ref named by `target` (`e12`, `@e12` or `ref=e12`), else `None` (a CSS selector).
fn ref_key(target: &str) -> Option<&str> {
    let trimmed = target.trim();
    let rest = trimmed.strip_prefix("ref=").or_else(|| trimmed.strip_prefix('@')).unwrap_or(trimmed);
    let digits = rest.strip_prefix('e')?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(rest)
}

/// A key to press: Chromium's key/code/virtual-key fields and optional text.
struct KeyPress {
    key: String,
    code: String,
    vk: u32,
    text: Option<String>,
}

fn key_press(raw: &str) -> Result<KeyPress, String> {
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

/// A single line of text, whitespace collapsed and cut to `max` characters.
fn shorten_line(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = flat.chars().take(max).collect();
    if flat.chars().count() > max {
        out.push_str("...");
    }
    out
}

fn normalize_space(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

fn noise_role(role: &str) -> bool {
    matches!(
        role,
        "none" | "generic" | "statictext" | "inlinetextbox" | "rootwebarea" | "ignored" | "linebreak" | "paragraph"
    )
}

fn landmark_role(role: &str) -> bool {
    matches!(
        role,
        "heading"
            | "navigation"
            | "main"
            | "form"
            | "region"
            | "banner"
            | "contentinfo"
            | "complementary"
            | "dialog"
            | "alert"
            | "status"
            | "table"
            | "list"
            | "toolbar"
            | "search"
    )
}

fn interactive_role(role: &str) -> bool {
    matches!(
        role,
        "link"
            | "button"
            | "checkbox"
            | "radio"
            | "switch"
            | "textbox"
            | "searchbox"
            | "combobox"
            | "listbox"
            | "option"
            | "menuitem"
            | "menuitemcheckbox"
            | "menuitemradio"
            | "tab"
            | "slider"
            | "spinbutton"
            | "treeitem"
    )
}

fn ax_value(node: &Value) -> Option<String> {
    match node.pointer("/value/value")? {
        Value::String(s) if !s.trim().is_empty() => Some(shorten_line(s, 120)),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn ax_properties(node: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(properties) = node.get("properties").and_then(Value::as_array) else { return out };
    for property in properties {
        let Some(name) = property.get("name").and_then(Value::as_str) else { continue };
        let value = property.pointer("/value/value");
        match (name, value) {
            ("checked", Some(Value::Bool(true))) => out.push("checked".to_owned()),
            ("checked", Some(Value::String(s))) if s == "mixed" => out.push("checked=mixed".to_owned()),
            ("pressed", Some(Value::String(s))) if s == "mixed" => out.push("pressed=mixed".to_owned()),
            ("level", Some(Value::Number(n))) => out.push(format!("level={n}")),
            (
                "disabled" | "expanded" | "focused" | "selected" | "required" | "invalid" | "modal" | "readonly",
                Some(Value::Bool(true)),
            ) => out.push(name.to_owned()),
            ("expanded" | "selected" | "pressed", Some(Value::Bool(false))) => {
                out.push(format!("{name}=false"));
            }
            _ => {}
        }
    }
    out
}

/// Dollars as people write them: cents for whole amounts, up to five places for fractions of a
/// cent ($1.00, $0.0013, $0.00145).
fn usd(x: f64) -> String {
    if !x.is_finite() || x <= 0.0 || x >= 0.995 {
        return format!("${x:.2}");
    }
    let s = format!("{x:.5}");
    format!("${}", s.trim_end_matches('0').trim_end_matches('.'))
}

/// How the free pass ended, for a note.
fn click_phrase(clicks: u32) -> String {
    match clicks {
        0 => "it cleared on its own".to_owned(),
        1 => "after one click on its checkbox".to_owned(),
        n => format!("after {n} clicks on its checkbox"),
    }
}

/// A short state name for metadata.
fn captcha_state(d: &Detected) -> &'static str {
    if d.passed {
        "passed"
    } else if d.challenge.is_some() {
        "challenge"
    } else {
        "waiting"
    }
}

/// Finds the element, keeps links from opening new windows, scrolls it into view and returns
/// its centre: `null` if nothing matches, `{hidden: true}` if it takes no room.
const CLICK_JS: &str = r"(sel) => {
  const el = document.querySelector(sel);
  if (!el) return null;
  for (const t of document.querySelectorAll('a[target], form[target]')) t.removeAttribute('target');
  el.scrollIntoView({block: 'center', inline: 'center'});
  const r = el.getBoundingClientRect();
  if (r.width === 0 && r.height === 0) return {hidden: true};
  return {x: r.left + r.width / 2, y: r.top + r.height / 2};
}";

/// Focuses a text field: `ok`, `none` (no match), `login` (a credential field, a field named
/// like a user name / email / login / account, or a field of a form or root with a password) or
/// `other` (not a text field). It looks into shadow roots too.
const FIELD_JS: &str = r"(sel) => {
  const find = (root, s) => {
    const hit = root.querySelector(s);
    if (hit) return hit;
    for (const el of root.querySelectorAll('*')) {
      if (el.shadowRoot) {
        const inner = find(el.shadowRoot, s);
        if (inner) return inner;
      }
    }
    return null;
  };
  const el = find(document, sel);
  if (!el) return 'none';
  const low = (v) => (v || '').toLowerCase().trim();
  const attr = (n) => low(el.getAttribute(n));
  const type = attr('type');
  const auto = attr('autocomplete');
  const credential = /(^|[^a-z0-9])(user(name)?|email|e-mail|login|account)([^a-z0-9]|$)/;
  if (type === 'password' || type === 'email' ||
      /(current-password|new-password|one-time-code|username|cc-)/.test(auto) ||
      credential.test(auto)) return 'login';
  // A plain input named or labelled like a login field is refused even without a password
  // field on the same form (two-step logins: the email/username step comes first).
  const meta = [attr('name'), attr('id'), attr('aria-label')].join(' ');
  if (credential.test(meta)) return 'login';
  let form = el.form || (el.closest ? el.closest('form') : null);
  if (!form) {
    const fid = el.getAttribute('form');
    const doc = el.ownerDocument || document;
    if (fid) form = doc.getElementById(fid);
  }
  if (form && form.querySelector('input[type=password]')) return 'login';
  const root = el.getRootNode ? el.getRootNode() : document;
  if (!form && root && root.querySelector && root.querySelector('input[type=password]')) return 'login';
  const field = el.isContentEditable || el.tagName === 'TEXTAREA' ||
    (el.tagName === 'INPUT' && ['', 'text', 'search', 'url', 'tel', 'number'].includes(type));
  if (!field) return 'other';
  el.scrollIntoView({block: 'center'});
  el.focus();
  return 'ok';
}";

/// Focuses a field reached by a snapshot ref (the node is `this`). Same credential refusal as
/// [`FIELD_JS`]: `ok`, `login` or `other`.
const REF_FIELD_JS: &str = r"function() {
  const el = this;
  const low = (v) => (v || '').toLowerCase().trim();
  const attr = (n) => low(el.getAttribute(n));
  const type = attr('type');
  const auto = attr('autocomplete');
  const credential = /(^|[^a-z0-9])(user(name)?|email|e-mail|login|account)([^a-z0-9]|$)/;
  if (type === 'password' || type === 'email' ||
      /(current-password|new-password|one-time-code|username|cc-)/.test(auto) ||
      credential.test(auto)) return 'login';
  const meta = [attr('name'), attr('id'), attr('aria-label')].join(' ');
  if (credential.test(meta)) return 'login';
  let form = el.form || (el.closest ? el.closest('form') : null);
  if (!form) {
    const fid = el.getAttribute('form');
    const doc = el.ownerDocument || document;
    if (fid) form = doc.getElementById(fid);
  }
  if (form && form.querySelector('input[type=password]')) return 'login';
  const root = el.getRootNode ? el.getRootNode() : document;
  if (!form && root && root.querySelector && root.querySelector('input[type=password]')) return 'login';
  const field = el.isContentEditable || el.tagName === 'TEXTAREA' ||
    (el.tagName === 'INPUT' && ['', 'text', 'search', 'url', 'tel', 'number'].includes(type));
  if (!field) return 'other';
  el.scrollIntoView({block: 'center'});
  el.focus();
  return 'ok';
}";

/// Hover target: centre of the first element matching `sel`, or `{hidden: true}`.
const HOVER_JS: &str = r"(sel) => {
  const el = document.querySelector(sel);
  if (!el) return null;
  el.scrollIntoView({block: 'center', inline: 'center'});
  const r = el.getBoundingClientRect();
  if (r.width === 0 && r.height === 0) return {hidden: true};
  return {x: r.left + r.width / 2, y: r.top + r.height / 2};
}";

/// Checkbox/switch state and centre for a CSS selector.
const CHECK_JS: &str = r"(sel) => {
  const el = document.querySelector(sel);
  if (!el) return null;
  const tag = (el.tagName || '').toUpperCase();
  const type = (el.getAttribute('type') || '').toLowerCase();
  const role = (el.getAttribute('role') || '').toLowerCase();
  const checkable = (tag === 'INPUT' && (type === 'checkbox' || type === 'radio')) ||
    role === 'checkbox' || role === 'switch' || role === 'radio' || el.hasAttribute('aria-checked');
  if (!checkable) return {notcheckable: true};
  if (el.disabled || el.getAttribute('aria-disabled') === 'true') return {disabled: true};
  el.scrollIntoView({block: 'center', inline: 'center'});
  const r = el.getBoundingClientRect();
  if (r.width === 0 && r.height === 0) return {hidden: true};
  const checked = el.checked !== undefined ? !!el.checked : el.getAttribute('aria-checked') === 'true';
  return {x: r.left + r.width / 2, y: r.top + r.height / 2, checked};
}";

/// Checkbox/switch state and centre for a snapshot ref (the node is `this`).
const CHECK_REF_JS: &str = r"function() {
  const el = this;
  const tag = (el.tagName || '').toUpperCase();
  const type = (el.getAttribute('type') || '').toLowerCase();
  const role = (el.getAttribute('role') || '').toLowerCase();
  const checkable = (tag === 'INPUT' && (type === 'checkbox' || type === 'radio')) ||
    role === 'checkbox' || role === 'switch' || role === 'radio' || el.hasAttribute('aria-checked');
  if (!checkable) return {notcheckable: true};
  if (el.disabled || el.getAttribute('aria-disabled') === 'true') return {disabled: true};
  el.scrollIntoView({block: 'center', inline: 'center'});
  const r = el.getBoundingClientRect();
  if (r.width === 0 && r.height === 0) return {hidden: true};
  const checked = el.checked !== undefined ? !!el.checked : el.getAttribute('aria-checked') === 'true';
  return {x: r.left + r.width / 2, y: r.top + r.height / 2, checked};
}";

/// Selects an option by value or label for a CSS selector.
const SELECT_JS: &str = r"(sel, value, label) => {
  const el = document.querySelector(sel);
  if (!el) return {status: 'none'};
  if (el.tagName !== 'SELECT') return {status: 'notselect'};
  if (el.disabled) return {status: 'disabled'};
  const opts = Array.from(el.options || []);
  let hit = null;
  if (value) hit = opts.find((o) => o.value === value);
  if (!hit && label) hit = opts.find((o) => (o.text || '').trim() === label.trim());
  if (!hit && value) hit = opts.find((o) => (o.text || '').trim() === value.trim());
  if (!hit) return {status: 'nomatch', options: opts.slice(0, 8).map((o) => o.value + '=' + (o.text || '').trim())};
  el.value = hit.value;
  el.dispatchEvent(new Event('input', {bubbles: true}));
  el.dispatchEvent(new Event('change', {bubbles: true}));
  return {status: 'ok', value: hit.value, text: (hit.text || '').trim()};
}";

/// Selects an option by value or label for a snapshot ref (the node is `this`).
const SELECT_REF_JS: &str = r"function(value, label) {
  const el = this;
  if (el.tagName !== 'SELECT') return {status: 'notselect'};
  if (el.disabled) return {status: 'disabled'};
  const opts = Array.from(el.options || []);
  let hit = null;
  if (value) hit = opts.find((o) => o.value === value);
  if (!hit && label) hit = opts.find((o) => (o.text || '').trim() === label.trim());
  if (!hit && value) hit = opts.find((o) => (o.text || '').trim() === value.trim());
  if (!hit) return {status: 'nomatch', options: opts.slice(0, 8).map((o) => o.value + '=' + (o.text || '').trim())};
  el.value = hit.value;
  el.dispatchEvent(new Event('input', {bubbles: true}));
  el.dispatchEvent(new Event('change', {bubbles: true}));
  return {status: 'ok', value: hit.value, text: (hit.text || '').trim()};
}";

/// Marks what the reader does not see (computed `display: none`, `visibility: hidden`) and
/// returns the final URL, the title and the document's HTML, cut at `max` characters.
const EXTRACT_JS: &str = r"(max) => {
  const root = document.body || document.documentElement;
  let seen = 0;
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT, {
    acceptNode(el) {
      if (++seen > 200000) return NodeFilter.FILTER_REJECT;
      const s = getComputedStyle(el);
      if (s.display === 'none' || s.visibility === 'hidden' || s.visibility === 'collapse') {
        el.setAttribute('data-andaime-hidden', '');
        return NodeFilter.FILTER_REJECT;
      }
      return NodeFilter.FILTER_ACCEPT;
    }
  });
  while (walker.nextNode()) {}
  let html = document.documentElement ? document.documentElement.outerHTML : '';
  const cut = html.length > max;
  if (cut) html = html.slice(0, max);
  return {url: location.href, title: document.title, html, cut};
}";

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    /// A scripted browser: answers each command from a table and sends the events a real one
    /// would, so the driver's handling of navigation, the gate and actions can be checked
    /// without Chromium.
    struct Fake {
        log: Arc<Mutex<Vec<Value>>>,
        queue: VecDeque<String>,
        /// The document `extract` finds.
        html: String,
        /// The DOM root `DOM.getDocument` returns (`null`: an empty answer).
        document: Value,
        /// The checkbox nodes `Accessibility.getFullAXTree` returns.
        ax_nodes: Value,
        /// The content quad `DOM.getBoxModel` returns (`None`: an error).
        box_model: Option<Value>,
        /// Whether the page's response fields hold a token (set by a mouse press).
        token: bool,
        /// The page's address.
        location: String,
        /// Whether `Target.setAutoAttach` attaches an iframe session, as a real page would.
        iframe: bool,
        /// A Cloudflare "Just a moment" wall is showing until the mouse press clears it.
        wall: bool,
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

    struct Gatekeeper {
        refuse: Option<String>,
        seen: Vec<String>,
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

    fn fake(log: &Arc<Mutex<Vec<Value>>>) -> Cdp<Fake> {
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

    fn plan_with(actions: Vec<Action>, captcha: CaptchaOptions) -> Plan {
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

    fn plan(actions: Vec<Action>) -> Plan {
        plan_with(actions, CaptchaOptions::default())
    }

    fn methods(log: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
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
        // Nothing that changes the browser's identity is ever sent; the new-document script only
        // gives CDP-injected mouse events screen coordinates (see INIT_JS).
        for forbidden in ["Network.setUserAgentOverride", "Emulation.setUserAgentOverride"] {
            assert!(!m.contains(&forbidden.to_owned()), "{forbidden}");
        }
        assert!(m.contains(&"Page.addScriptToEvaluateOnNewDocument".to_owned()));
        assert!(m.contains(&"Emulation.setFocusEmulationEnabled".to_owned()));
    }

    fn wall_page() -> Value {
        json!({"nodeName": "#document", "backendNodeId": 1, "children": [
            {"nodeName": "HTML", "backendNodeId": 2, "children": [
                {"nodeName": "HEAD", "backendNodeId": 3, "children": [
                    {"nodeName": "TITLE", "backendNodeId": 4, "children": [
                        {"nodeName": "#text", "backendNodeId": 5, "nodeValue": "Just a moment..."}
                    ]}
                ]},
                {"nodeName": "BODY", "backendNodeId": 6, "children": [
                    {"nodeName": "SCRIPT", "backendNodeId": 7,
                     "attributes": ["src", "/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1"]},
                    {"nodeName": "IFRAME", "backendNodeId": 8,
                     "attributes": ["src", "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/g/turnstile/if/ov2/av0/rcv/abc/0x4AAAAAAABkMYinukE8nzY/light/normal"]}
                ]}
            ]}
        ]})
    }

    #[tokio::test(start_paused = true)]
    async fn a_cloudflare_wall_is_clicked_once_in_its_own_frame_and_clears() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let cdp = Cdp::new(Fake {
            log: Arc::clone(&log),
            queue: VecDeque::new(),
            html: "<p>it works!</p>".into(),
            document: wall_page(),
            ax_nodes: json!([{"role": {"value": "checkbox"}, "name": {"value": "Verify you are human"},
                "backendDOMNodeId": 33, "properties": []}]),
            box_model: Some(json!([0.0, 0.0, 300.0, 0.0, 300.0, 65.0, 0.0, 65.0])),
            token: false,
            location: "https://example.org/".into(),
            iframe: false,
            wall: true,
        });
        let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
        let out = drive(cdp, &plan(vec![Action::Captcha(CaptchaMethod::Auto)]), &mut gate).await.unwrap();
        assert_eq!(out.captcha.as_ref().and_then(|c| c["state"].as_str()), Some("passed"));
        let sent = log.lock().unwrap().clone();
        let pressed: Vec<&Value> = sent
            .iter()
            .filter(|m| m["method"] == "Input.dispatchMouseEvent" && m["params"]["type"] == "mousePressed")
            .collect();
        assert_eq!(pressed.len(), 1, "one clean click");
        assert_eq!(pressed[0]["sessionId"], "C1", "the click goes to the challenge frame's own session");
        assert_eq!((pressed[0]["params"]["x"].as_f64(), pressed[0]["params"]["y"].as_f64()), (Some(13.0), Some(33.0)));
        let m = methods(&log);
        assert!(m.contains(&"Page.addScriptToEvaluateOnNewDocument".to_owned()));
        assert!(m.contains(&"Emulation.setFocusEmulationEnabled".to_owned()));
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

    #[tokio::test(start_paused = true)]
    async fn actions_click_with_the_mouse_and_never_fill_logins() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
        let actions = vec![
            Action::Click("#more".into()),
            Action::Type { selector: "#q".into(), text: "vps".into(), submit: true },
            Action::Scroll { to_bottom: true },
            Action::Type { selector: "#password".into(), text: "hunter2".into(), submit: false },
            Action::Click("#never".into()),
        ];
        let out = drive(fake(&log), &plan(actions), &mut gate).await.unwrap();
        let m = methods(&log);
        assert_eq!(m.iter().filter(|m| *m == "Input.dispatchMouseEvent").count(), 3);
        assert_eq!(m.iter().filter(|m| *m == "Input.insertText").count(), 1, "the password was never typed");
        assert!(out.notes.iter().any(|n| n.contains("never fills in credentials")), "{:?}", out.notes);
        let typed = log
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["method"] == "Input.insertText")
            .map(|m| m["params"]["text"].clone())
            .collect::<Vec<_>>();
        assert_eq!(typed, [json!("vps")]);
        let missing = drive(fake(&log), &plan(vec![Action::Click("#missing".into())]), &mut gate).await.unwrap();
        assert!(missing.notes.iter().any(|n| n.contains("no element matches `#missing`")), "{:?}", missing.notes);
        // Two-step logins: a username or email field is refused even without a password field,
        // while a plain search box remains usable.
        let log = Arc::new(Mutex::new(Vec::new()));
        let out = drive(
            fake(&log),
            &plan(vec![Action::Type { selector: "#search".into(), text: "rust".into(), submit: false }]),
            &mut gate,
        )
        .await
        .unwrap();
        let typed: Vec<Value> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["method"] == "Input.insertText")
            .map(|m| m["params"]["text"].clone())
            .collect();
        assert_eq!(typed, [json!("rust")], "the plain search field is still typed into");
        assert!(out.notes.iter().any(|n| n.contains("typed 4 characters into `#search`")), "{:?}", out.notes);
        for refused in ["#email", "#username", "#account", "#aria-user", "#form-user"] {
            let out = drive(
                fake(&log),
                &plan(vec![Action::Type { selector: refused.into(), text: "alice".into(), submit: false }]),
                &mut gate,
            )
            .await
            .unwrap();
            assert!(
                out.notes.iter().any(|n| n.contains(&format!("`{refused}` is a login or password field"))),
                "{refused}: {:?}",
                out.notes
            );
        }
        let typed: Vec<Value> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["method"] == "Input.insertText")
            .map(|m| m["params"]["text"].clone())
            .collect();
        assert_eq!(typed, [json!("rust")], "no credential field was typed into");
    }

    fn turnstile_page() -> Value {
        json!({"nodeName": "#document", "backendNodeId": 1, "children": [
            {"nodeName": "HTML", "backendNodeId": 2, "children": [
                {"nodeName": "HEAD", "backendNodeId": 3, "children": []},
                {"nodeName": "BODY", "backendNodeId": 6, "children": [
                    {"nodeName": "DIV", "backendNodeId": 10,
                     "attributes": ["class", "cf-turnstile", "data-sitekey", "0x4AAAAAAABkMYinukE8nzY"],
                     "children": [
                         {"nodeName": "IFRAME", "backendNodeId": 11, "attributes": ["src", "https://challenges.cloudflare.com/turnstile/if/abc/0x4AAAAAAABkMYinukE8nzY/light/normal/x"], "children": []},
                         {"nodeName": "INPUT", "backendNodeId": 13, "attributes": ["type", "hidden", "name", "cf-turnstile-response"], "children": []}
                     ]}
                ]}
            ]}
        ]})
    }

    fn cloudflare_page() -> Value {
        json!({"nodeName": "#document", "backendNodeId": 1, "children": [
            {"nodeName": "HTML", "backendNodeId": 2, "children": [
                {"nodeName": "HEAD", "backendNodeId": 3, "children": [
                    {"nodeName": "TITLE", "backendNodeId": 4, "children": [
                        {"nodeName": "#text", "backendNodeId": 5, "nodeValue": "Just a moment..."}
                    ]}
                ]},
                {"nodeName": "BODY", "backendNodeId": 6, "children": [
                    {"nodeName": "SCRIPT", "backendNodeId": 20, "attributes": [], "children": [
                        {"nodeName": "#text", "backendNodeId": 21, "nodeValue": "window._cf_chl_opt={cvId:'3'}"}
                    ]},
                    {"nodeName": "IFRAME", "backendNodeId": 23, "attributes": ["src", "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/g/turnstile/if/ov2/av0/rcv0/0/xyz/0x4AAAAAAADnPIDROrmt1Wwj/light/normal"], "children": []}
                ]}
            ]}
        ]})
    }

    fn checkbox_ax() -> Value {
        json!([{"ignored": false, "role": {"value": "checkbox"}, "name": {"value": "Verify you are human"},
                "backendDOMNodeId": 14, "properties": [{"name": "checked", "value": {"value": false}}]}])
    }

    #[tokio::test(start_paused = true)]
    async fn a_captcha_checkbox_is_clicked_through_the_frame_accessibility_tree() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
        let fake = Fake {
            log: Arc::clone(&log),
            queue: VecDeque::new(),
            html: "<p>Sign up</p>".into(),
            document: turnstile_page(),
            ax_nodes: checkbox_ax(),
            box_model: Some(json!([100.0, 200.0, 120.0, 200.0, 120.0, 220.0, 100.0, 220.0])),
            token: false,
            location: "https://example.org/form".into(),
            iframe: true,
            wall: false,
        };
        let out = drive(Cdp::new(fake), &plan(vec![Action::Captcha(CaptchaMethod::Auto)]), &mut gate).await.unwrap();
        assert_eq!(out.captcha.as_ref().and_then(|c| c["state"].as_str()), Some("passed"), "{:?}", out.captcha);
        assert_eq!(out.captcha.as_ref().and_then(|c| c["kind"].as_str()), Some("turnstile"));
        assert!(
            out.notes.iter().any(|n| n.contains("passed for free (after one click on its checkbox)")),
            "{:?}",
            out.notes
        );
        let calls = log.lock().unwrap().clone();
        // The DOM is read with shadow roots pierced.
        assert!(
            calls.iter().any(|m| m["method"] == "DOM.getDocument"
                && m["params"]["depth"] == -1
                && m["params"]["pierce"] == true)
        );
        // The widget's own frame session is read first, then clicked there with real mouse events.
        let ax = calls.iter().find(|m| m["method"] == "Accessibility.getFullAXTree").unwrap();
        assert_eq!(ax["sessionId"], "C1");
        let press = calls
            .iter()
            .find(|m| m["method"] == "Input.dispatchMouseEvent" && m["params"]["type"] == "mousePressed")
            .unwrap();
        assert_eq!(press["sessionId"], "C1");
        assert_eq!((press["params"]["x"].as_f64(), press["params"]["y"].as_f64()), (Some(113.0), Some(210.0)));
        // The token was handed to the response field by the page script, never by an override.
        assert!(calls.iter().any(|m| m["method"] == "Runtime.evaluate"
            && m["params"]["expression"].as_str().is_some_and(|e| e.contains("cf-turnstile-response"))));
    }

    #[tokio::test(start_paused = true)]
    async fn a_captcha_on_arrival_gets_the_short_free_attempt_and_is_reported() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
        let fake = Fake {
            log: Arc::clone(&log),
            queue: VecDeque::new(),
            html: "<p>Checking</p>".into(),
            document: cloudflare_page(),
            ax_nodes: Value::Null,
            box_model: None,
            token: false,
            location: "https://example.org/".into(),
            iframe: false,
            wall: true,
        };
        let options = CaptchaOptions { solver: Solver::default(), auto: true };
        let out = drive(Cdp::new(fake), &plan_with(vec![], options), &mut gate).await.unwrap();
        assert_eq!(out.captcha.as_ref().and_then(|c| c["kind"].as_str()), Some("cloudflare_challenge"));
        assert!(
            out.notes.iter().any(|n| n.contains("did not pass") && n.contains("use another source")),
            "{:?}",
            out.notes
        );
    }

    #[tokio::test(start_paused = true)]
    async fn captcha_actions_report_no_captcha_and_refuse_unsupported_solves() {
        let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
        // A page with no captcha.
        let log = Arc::new(Mutex::new(Vec::new()));
        let fake = Fake {
            log: Arc::clone(&log),
            queue: VecDeque::new(),
            html: "<p>Hello</p>".into(),
            document: json!({"nodeName": "#document", "backendNodeId": 1, "children": [
                {"nodeName": "HTML", "backendNodeId": 2, "children": [{"nodeName": "BODY", "backendNodeId": 3, "children": []}]}
            ]}),
            ax_nodes: Value::Null,
            box_model: None,
            token: false,
            location: "https://example.org/".into(),
            iframe: false,
            wall: false,
        };
        let out = drive(Cdp::new(fake), &plan(vec![Action::Captcha(CaptchaMethod::Auto)]), &mut gate).await.unwrap();
        assert!(out.notes.iter().any(|n| n.contains("no captcha found")), "{:?}", out.notes);
        assert_eq!(out.captcha.as_ref().and_then(|c| c["state"].as_str()), Some("none"));

        // The Cloudflare interstitial is never sent to a service.
        let log = Arc::new(Mutex::new(Vec::new()));
        let fake = Fake {
            log: Arc::clone(&log),
            queue: VecDeque::new(),
            html: "<p>Checking</p>".into(),
            document: cloudflare_page(),
            ax_nodes: Value::Null,
            box_model: None,
            token: false,
            location: "https://example.org/".into(),
            iframe: false,
            wall: false,
        };
        let options = CaptchaOptions {
            solver: Solver::default().with_key(Service::TwoCaptcha, "k").with_service(Service::TwoCaptcha),
            auto: false,
        };
        let out = drive(Cdp::new(fake), &plan_with(vec![Action::Captcha(CaptchaMethod::Solve)], options), &mut gate)
            .await
            .unwrap();
        assert!(out.notes.iter().any(|n| n.contains("not sent to a solving service")), "{:?}", out.notes);
        assert_eq!(out.captcha.as_ref().and_then(|c| c["state"].as_str()), Some("failed"));

        // A widget with no service set up: nothing is sent.
        let turnstile_fake = || Fake {
            log: Arc::new(Mutex::new(Vec::new())),
            queue: VecDeque::new(),
            html: "<p>Form</p>".into(),
            document: turnstile_page(),
            ax_nodes: Value::Null,
            box_model: None,
            token: false,
            location: "https://example.org/form".into(),
            iframe: false,
            wall: false,
        };
        let out = drive(Cdp::new(turnstile_fake()), &plan(vec![Action::Captcha(CaptchaMethod::Solve)]), &mut gate)
            .await
            .unwrap();
        assert!(out.notes.iter().any(|n| n.contains("no captcha solving service is set up")), "{:?}", out.notes);

        // A spend file already at the daily cap: refused before any request.
        let dir = tempfile::tempdir().unwrap();
        let spend = captcha_solver::Spend::new(dir.path().join("web").join("captcha-spend.json"));
        spend.add(1.0);
        let solver = Solver::default()
            .with_key(Service::TwoCaptcha, "k")
            .with_service(Service::TwoCaptcha)
            .with_daily_cap(1.0)
            .with_spend(spend);
        let out = drive(
            Cdp::new(turnstile_fake()),
            &plan_with(vec![Action::Captcha(CaptchaMethod::Solve)], CaptchaOptions { solver, auto: false }),
            &mut gate,
        )
        .await
        .unwrap();
        assert!(out.notes.iter().any(|n| n.contains("budget is used up")), "{:?}", out.notes);

        // A cap of zero turns paid solving off.
        let dir = tempfile::tempdir().unwrap();
        let solver = Solver::default()
            .with_key(Service::TwoCaptcha, "k")
            .with_service(Service::TwoCaptcha)
            .with_daily_cap(0.0)
            .with_spend(captcha_solver::Spend::new(dir.path().join("captcha-spend.json")));
        let out = drive(
            Cdp::new(turnstile_fake()),
            &plan_with(vec![Action::Captcha(CaptchaMethod::Solve)], CaptchaOptions { solver, auto: false }),
            &mut gate,
        )
        .await
        .unwrap();
        assert!(out.notes.iter().any(|n| n.contains("turned off")), "{:?}", out.notes);
    }

    fn ax_page() -> Value {
        json!([
            {"ignored": false, "role": {"value": "heading"}, "name": {"value": "Example"},
             "properties": [{"name": "level", "value": {"value": 1}}]},
            {"ignored": false, "role": {"value": "textbox"}, "name": {"value": "Search"},
             "value": {"value": "rust"}, "backendDOMNodeId": 21, "properties": []},
            {"ignored": false, "role": {"value": "button"}, "name": {"value": "Go"},
             "backendDOMNodeId": 22, "properties": [{"name": "disabled", "value": {"value": false}}]},
            {"ignored": true, "role": {"value": "button"}, "name": {"value": "Hidden"}, "backendDOMNodeId": 23}
        ])
    }

    fn fake_with_ax(log: &Arc<Mutex<Vec<Value>>>) -> Cdp<Fake> {
        Cdp::new(Fake {
            log: Arc::clone(log),
            queue: VecDeque::new(),
            html: "<p>Hello</p>".into(),
            document: Value::Null,
            ax_nodes: ax_page(),
            box_model: Some(json!([100.0, 200.0, 300.0, 200.0, 300.0, 260.0, 100.0, 260.0])),
            token: false,
            location: "https://example.org/".into(),
            iframe: false,
            wall: false,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn an_ax_snapshot_gives_refs_and_actions_click_by_ref_or_role() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
        let mut ax_plan =
            plan(vec![Action::Click("e3".into()), Action::ClickAx { role: "button".into(), name: "go".into() }]);
        ax_plan.ax = true;
        let out = drive(fake_with_ax(&log), &ax_plan, &mut gate).await.unwrap();
        assert_eq!(out.ax.len(), 3, "ignored nodes are left out: {:?}", out.ax);
        assert_eq!(
            (out.ax[0].id.as_str(), out.ax[0].role.as_str(), out.ax[0].name.as_str()),
            ("e1", "heading", "Example")
        );
        assert_eq!(out.ax[0].properties, ["level=1"]);
        assert_eq!(out.ax[1].value.as_deref(), Some("rust"));
        assert_eq!(out.ax[2].backend_id, Some(22));
        assert!(!out.ax_truncated);
        assert!(out.notes.iter().any(|n| n == "clicked `e3`"), "{:?}", out.notes);
        assert!(out.notes.iter().any(|n| n.contains("clicked button \"Go\"")), "{:?}", out.notes);
        let calls = log.lock().unwrap().clone();
        let pressed: Vec<&Value> = calls
            .iter()
            .filter(|m| m["method"] == "Input.dispatchMouseEvent" && m["params"]["type"] == "mousePressed")
            .collect();
        assert_eq!(pressed.len(), 2, "one click each for the ref and click_ax actions");
        assert_eq!(
            (pressed[0]["params"]["x"].as_f64(), pressed[0]["params"]["y"].as_f64()),
            (Some(200.0), Some(230.0))
        );
        let boxes: Vec<&Value> =
            calls.iter().filter(|m| m["method"] == "DOM.getBoxModel" && m["params"]["backendNodeId"] == 22).collect();
        assert!(!boxes.is_empty(), "the ref resolved through its backend node id");

        // click_ax takes a snapshot to find its element, but without `ax: true` the result does
        // not report that internal (now stale) tree.
        let log = Arc::new(Mutex::new(Vec::new()));
        let out = drive(
            fake_with_ax(&log),
            &plan(vec![Action::ClickAx { role: "button".into(), name: "Go".into() }]),
            &mut gate,
        )
        .await
        .unwrap();
        assert!(out.ax.is_empty(), "{:?}", out.ax);
        assert!(out.notes.iter().any(|n| n.contains("clicked button \"Go\"")), "{:?}", out.notes);
        assert!(methods(&log).contains(&"Accessibility.getFullAXTree".to_owned()));
    }

    #[tokio::test(start_paused = true)]
    async fn hover_check_select_and_key_actions_dispatch_real_input() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
        let actions = vec![
            Action::Hover("#go".into()),
            Action::Check { target: "#agree".into(), checked: true },
            Action::Select { target: "#choice".into(), value: Some("b".into()), label: None },
            Action::Key("Enter".into()),
            Action::Check { target: "#missing".into(), checked: true },
        ];
        let out = drive(fake(&log), &plan(actions), &mut gate).await.unwrap();
        assert!(out.notes.iter().any(|n| n == "hovered `#go`"), "{:?}", out.notes);
        assert!(out.notes.iter().any(|n| n == "checked `#agree`"), "{:?}", out.notes);
        assert!(out.notes.iter().any(|n| n == "selected \"Beta\" (b) in `#choice`"), "{:?}", out.notes);
        assert!(out.notes.iter().any(|n| n == "pressed Enter"), "{:?}", out.notes);
        assert!(out.notes.iter().any(|n| n.contains("no element matches `#missing`")), "{:?}", out.notes);
        let calls = log.lock().unwrap().clone();
        assert_eq!(
            calls
                .iter()
                .filter(|m| m["method"] == "Input.dispatchMouseEvent" && m["params"]["type"] == "mousePressed")
                .count(),
            1,
            "the check clicks once; hover only moves"
        );
        let keys: Vec<&Value> = calls.iter().filter(|m| m["method"] == "Input.dispatchKeyEvent").collect();
        assert_eq!(keys.len(), 2, "keyDown and keyUp");
        assert_eq!(keys[0]["params"]["key"], "Enter");
        assert_eq!(keys[0]["params"]["type"], "keyDown");
    }

    #[tokio::test(start_paused = true)]
    async fn ref_targets_work_for_type_check_select_and_hover() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
        let cdp = Cdp::new(Fake {
            log: Arc::clone(&log),
            queue: VecDeque::new(),
            html: "<p>Hello</p>".into(),
            document: Value::Null,
            ax_nodes: json!([
                {"ignored": false, "role": {"value": "textbox"}, "name": {"value": "Search"}, "backendDOMNodeId": 21},
                {"ignored": false, "role": {"value": "checkbox"}, "name": {"value": "Agree"}, "backendDOMNodeId": 22},
                {"ignored": false, "role": {"value": "combobox"}, "name": {"value": "Choice"}, "backendDOMNodeId": 23}
            ]),
            box_model: Some(json!([0.0, 0.0, 100.0, 0.0, 100.0, 40.0, 0.0, 40.0])),
            token: false,
            location: "https://example.org/".into(),
            iframe: false,
            wall: false,
        });
        let mut step_plan = plan(vec![
            Action::Type { selector: "@e1".into(), text: "rust".into(), submit: false },
            Action::Hover("e1".into()),
            Action::Check { target: "e2".into(), checked: true },
            Action::Select { target: "e3".into(), value: Some("b".into()), label: None },
        ]);
        step_plan.ax = true;
        let out = drive(cdp, &step_plan, &mut gate).await.unwrap();
        assert!(out.notes.iter().any(|n| n.contains("typed 4 characters into `@e1`")), "{:?}", out.notes);
        assert!(out.notes.iter().any(|n| n == "hovered `e1`"), "{:?}", out.notes);
        assert!(out.notes.iter().any(|n| n == "checked `e2`"), "{:?}", out.notes);
        assert!(out.notes.iter().any(|n| n.contains("selected \"Beta\" (b) in `e3`")), "{:?}", out.notes);
        let calls = log.lock().unwrap().clone();
        assert!(calls.iter().any(|m| m["method"] == "Input.insertText" && m["params"]["text"] == "rust"));
        let funs: Vec<&str> = calls
            .iter()
            .filter(|m| m["method"] == "Runtime.callFunctionOn")
            .filter_map(|m| m["params"]["functionDeclaration"].as_str())
            .collect();
        assert!(funs.iter().any(|f| f.contains("const meta")), "ref type used the credential check");
        assert!(funs.iter().any(|f| f.contains("checkable")), "ref check used the checkable check");
        assert!(funs.iter().any(|f| f.contains("el.options")), "ref select used the option lookup");
        let missing = drive(fake(&log), &plan(vec![Action::Click("e99".into())]), &mut gate).await.unwrap();
        assert!(missing.notes.iter().any(|n| n.contains("snapshot has no element `e99`")), "{:?}", missing.notes);
    }

    #[tokio::test(start_paused = true)]
    async fn console_errors_and_failed_requests_are_collected() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut gate = Gatekeeper { refuse: None, seen: Vec::new() };
        let mut d = Driver::new(fake(&log), &mut gate);
        d.session = "S".into();
        d.on_event(
            "Runtime.exceptionThrown",
            &json!({"exceptionDetails": {"text": "Uncaught", "exception": {"description": "TypeError: x is not a function\n  at app.js"}, "url": "https://example.org/app.js", "lineNumber": 2}}),
            Some("S"),
        )
        .await
        .unwrap();
        d.on_event(
            "Runtime.consoleAPICalled",
            &json!({"type": "error", "args": [{"value": "bad"}, {"value": 3}]}),
            Some("S"),
        )
        .await
        .unwrap();
        d.on_event(
            "Log.entryAdded",
            &json!({"entry": {"level": "error", "text": "Failed to load resource", "url": "https://example.org/x"}}),
            None,
        )
        .await
        .unwrap();
        d.on_event(
            "Network.requestWillBeSent",
            &json!({"requestId": "r1", "request": {"url": "https://example.org/missing", "method": "GET"}}),
            Some("S"),
        )
        .await
        .unwrap();
        d.on_event(
            "Network.loadingFailed",
            &json!({"requestId": "r1", "errorText": "net::ERR_NAME_NOT_RESOLVED"}),
            Some("S"),
        )
        .await
        .unwrap();
        d.on_event(
            "Network.responseReceived",
            &json!({"response": {"url": "https://example.org/gone", "status": 404}}),
            Some("S"),
        )
        .await
        .unwrap();
        d.on_event("Network.loadingFailed", &json!({"requestId": "r2", "errorText": "net::ERR_ABORTED"}), Some("S"))
            .await
            .unwrap();
        assert_eq!(d.out.console_errors.len(), 3, "{:?}", d.out.console_errors);
        assert!(
            d.out.console_errors[0].contains("TypeError: x is not a function")
                && d.out.console_errors[0].contains("app.js:3"),
            "{:?}",
            d.out.console_errors
        );
        assert!(d.out.console_errors[1].contains("console.error: bad 3"), "{:?}", d.out.console_errors);
        assert!(d.out.console_errors[2].contains("Failed to load resource"), "{:?}", d.out.console_errors);
        assert_eq!(d.out.console_error_count, 3);
        assert_eq!(d.out.failed_requests.len(), 2, "{:?}", d.out.failed_requests);
        assert!(
            d.out.failed_requests[0].contains("GET https://example.org/missing")
                && d.out.failed_requests[0].contains("ERR_NAME_NOT_RESOLVED"),
            "{:?}",
            d.out.failed_requests
        );
        assert!(d.out.failed_requests[1].contains("HTTP 404 https://example.org/gone"), "{:?}", d.out.failed_requests);
        assert_eq!(d.out.failed_request_count, 2);
    }
}
