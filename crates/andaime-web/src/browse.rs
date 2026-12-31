//! Driving one page of a real Chromium over the DevTools protocol: load it, wait until its
//! network is idle (or for a selector), run a few simple actions, then take the rendered
//! document, its title and final URL, and optionally a screenshot.
//!
//! - **Every request goes through a [`Gate`]** before it leaves the browser (`Fetch`, every
//!   resource type): a main-frame document is checked as a page (the caller checks the URL
//!   rules, paces the host and counts pages), and what a page loads (a sub-frame's document,
//!   a script, an image, an XHR/fetch) is checked by [`Gate::admit_resource`] (the URL rules
//!   and address checks). A refused navigation fails in the browser (`BlockedByClient`) and
//!   the call says why; a refused resource fails just that request. Redirects are paused and
//!   checked one by one.
//! - **The browser is a real one, not a disguised one**: nothing here changes its user agent,
//!   hides DevTools traces, or spoofs a fingerprint. Its launch flags (in the `browse` tool)
//!   drop Chromium's automation flag and turn off `AutomationControlled`, as Codado does.
//! - **Captchas are handled** ([`captcha`]): detection on arrival, a free checkbox click through
//!   the accessibility tree and real input events, and the opt-in paid solver for reCAPTCHA and
//!   Turnstile widgets. A Cloudflare "Just a moment" page and hCaptcha get the free attempt only.
//! - **No logins**: `type` refuses password, one-time-code and username fields and any field of
//!   a form that has a password field.
//! - Pop-up windows are closed as they open; JavaScript dialogs are dismissed.

mod act;
mod ax;
mod captchas;
mod checkbox;
mod events;
mod load;
pub mod look;
mod scripts;
mod wall;

pub use ax::AxNode;

use crate::captcha_solver::Solver;
use crate::cdp::{Cdp, CdpError, Transport};
use async_trait::async_trait;
use base64::Engine as _;
use scripts::INIT_JS;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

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

/// Decides whether the browser may load a page, and what a page it shows may request.
#[async_trait]
pub trait Gate: Send {
    /// `Ok` to let the browser load `url` in its main frame; `Err` with the reason not to.
    async fn admit(&mut self, url: &Url) -> Result<(), String>;

    /// `Ok` to let a page the browser is showing request `url` (a sub-frame's document, a
    /// script, an image, an XHR/fetch); `Err` with the reason not to.
    ///
    /// The default lets it through: a gate that only judges pages has nothing to say about
    /// what those pages load.
    async fn admit_resource(&mut self, _url: &Url) -> Result<(), String> {
        Ok(())
    }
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
    /// Every attached child target session (those iframes and the page's workers), whose
    /// requests are intercepted with the page's.
    attached: Vec<String>,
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
            attached: Vec::new(),
            captcha: CaptchaOptions::default(),
            ready: false,
            proxy_auth: None,
            refs: HashMap::new(),
            ax_nodes: Vec::new(),
            requests: HashMap::new(),
            own: None,
        }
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
        // Attach the page's out-of-process iframes (a captcha widget's own frame) and workers,
        // paused until `Fetch` is on for them too: their contents can be read, and no request
        // of theirs slips past the gate. Never wait at start: these are not tabs.
        let _ = self
            .page("Target.setAutoAttach", json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}))
            .await;
        self.pause_requests().await?;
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

/// A single line of text, whitespace collapsed and cut to `max` characters.
fn shorten_line(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = flat.chars().take(max).collect();
    if flat.chars().count() > max {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests;
