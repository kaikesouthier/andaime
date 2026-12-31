//! `browse`: a page in a real Chromium, for pages that need JavaScript.
//!
//! The browser runs where the agent's commands run (its container), started by [`HELPER`] and
//! driven over the DevTools protocol through its standard input and output
//! (`--remote-debugging-pipe`): no WebDriver, no debugging port. It is Chromium as it is: its
//! own user agent, no fingerprint spoofing, no stealth patch. Like Codado, its launch leaves
//! out `--enable-automation` and turns off `AutomationControlled` (so `navigator.webdriver` is
//! not set by the automation flag), and allows software WebGL where there is no GPU. Each call
//! gets a new, empty profile that is deleted at the end: no cookie or login outlives the call,
//! and none is ever entered.
//!
//! A captcha on the page (Cloudflare Turnstile, reCAPTCHA, hCaptcha, the Cloudflare "Just a
//! moment" check) is detected and reported; a widget that greets the page gets one short free
//! attempt on arrival, `{"captcha": "auto"}` runs the full free attempt (clicking the checkbox
//! through the accessibility tree and real mouse events), and `{"captcha": "solve"}` uses the
//! worker's opt-in paid service (2Captcha or CapMonster Cloud; reCAPTCHA and Turnstile only)
//! under its daily cap.

mod action;
mod launch;
mod report;

pub(super) use action::{ACTIONS, ActionInput};
pub(super) use launch::HELPER;

use super::browser::{self, Failure, Reach};
use super::fetch::stopped;
use super::part::{self, Part};
use super::{Stop, Web};
use crate::error::ToolError;
use crate::input::{asks_help, or_help, parse};
use crate::{Tool, ToolCtx};
use andaime_core::{ToolOutput, ToolSpec};
use andaime_web::browse::{self as driver, CaptchaOptions, Gate, Plan, ProxyAuth};
use async_trait::async_trait;
use report::respond;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

/// The longest a whole call may take.
const BUDGET: Duration = Duration::from_secs(150);
/// The longest a page may take to load.
const LOAD: Duration = Duration::from_secs(20);

/// What `help: true` answers, together with [`ACTIONS`].
const HELP: &str = r##"browse opens `url` and waits until its network is quiet (at most 20 s), then for the CSS selector `wait_for` (at most 10 s). Then `actions` run in their order (at most 20, over at most 10 pages), and you get the page's visible text, its final URL and title, console errors and failed requests.
- find, offset, limit: which part of the text you get, as with web_fetch. Each call opens the page anew and does its actions again.
- screenshot: true shows you the final view as a picture and saves it as a PNG in your folder; the result names its path.
- ax: true adds the accessibility tree, top to bottom, with state (checked, disabled, expanded) and refs e1, e2, ...
Nothing is kept between calls, and it never fills in logins or passwords.
A target is a CSS selector, or a ref (`e3`) when a snapshot was taken; one is taken after loading for the actions and again at the end.
{ACTIONS}
{"captcha": "auto" | "solve"}: a captcha on the page (Cloudflare Turnstile, reCAPTCHA, hCaptcha, Cloudflare "Just a moment") is detected and reported, and a widget that greets the page gets a short free checkbox attempt on arrival. "auto" runs the full free attempt (up to 25 s); "solve" uses an opt-in paid solving service if the worker has one set up (reCAPTCHA and Turnstile only, under a daily spend cap; never Cloudflare's "Just a moment" or hCaptcha).
When a bot check remains unsolved, or a site answers with a refusal or a rate limit, the result says "This site blocks automated access: use another source": do not retry it blindly or work around it."##;

pub(crate) struct BrowseTool {
    web: Arc<Web>,
}

impl BrowseTool {
    pub(crate) fn new(web: Arc<Web>) -> Self {
        Self { web }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    url: String,
    #[serde(default)]
    wait_for: Option<String>,
    #[serde(default)]
    actions: Vec<ActionInput>,
    #[serde(default)]
    screenshot: bool,
    #[serde(default)]
    ax: Option<bool>,
    #[serde(default)]
    find: Option<String>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for BrowseTool {
    fn spec(&self) -> ToolSpec {
        let mut properties = json!({
            "url": {"type": "string"},
            "wait_for": {"type": "string", "description": "CSS selector to wait for"},
            "actions": {
                "type": "array", "items": {"type": "object"},
                "description": "Such as {\"click\": \"#more\"}, {\"type\": \"#q\", \"text\": \"vps\", \"submit\": true}, {\"scroll\": \"bottom\"}"
            },
            "screenshot": {"type": "boolean", "description": "See the page as a picture"},
            "ax": {"type": "boolean", "description": "Its accessibility tree too, with refs such as e3 to click"},
            "help": {"type": "boolean", "description": "Only explain all options"}
        });
        part::describe(&mut properties);
        ToolSpec {
            name: "browse".to_owned(),
            description: "Open a web page in a real browser and read it as web_fetch does. Use it only for pages \
                          that need JavaScript or an action first, such as a click: web_fetch is faster. It never \
                          signs in anywhere. When a site blocks access, use another source instead of trying again."
                .to_owned(),
            parameters: json!({"type": "object", "properties": properties, "required": ["url"]}),
        }
    }

    async fn run(&self, mut input: Value, ctx: &ToolCtx) -> ToolOutput {
        if asks_help(&mut input) {
            return ToolOutput::ok(HELP.replace("{ACTIONS}", ACTIONS));
        }
        let wrong = |e: ToolError| ToolOutput::from(or_help(e, "browse"));
        let input = match parse::<Input>(input) {
            Ok(input) => input,
            Err(e) => return wrong(e),
        };
        let url = match self.web.url(&input.url) {
            Ok(url) => url,
            Err(stop) => return ToolOutput::from(ToolError::Input(stop.message())),
        };
        if input.actions.len() > driver::MAX_ACTIONS {
            return wrong(ToolError::Input(format!("at most {} actions", driver::MAX_ACTIONS)));
        }
        let mut actions = Vec::new();
        for (i, a) in input.actions.into_iter().enumerate() {
            match a.action(i + 1) {
                Ok(a) => actions.push(a),
                Err(e) => return wrong(ToolError::Input(e)),
            }
        }
        // The browser runs without its own sandbox (see HELPER): only a container may hold it.
        if ctx.shell_host.is_none() {
            return ToolOutput::error(
                "browse runs only in an agent's sandbox, and this call has none: use web_fetch. (The owner \
                 turns sandboxes on with [sandbox] enabled = true.)",
            );
        }
        let wait_for = input.wait_for.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let captcha = CaptchaOptions { solver: self.web.solver().clone(), auto: self.web.auto_captcha() };
        let proxy_auth = ctx.web_proxy.as_deref().and_then(proxy_auth);
        let plan = Plan {
            url,
            wait_for,
            actions,
            screenshot: input.screenshot,
            load_timeout: LOAD,
            captcha,
            proxy_auth,
            ax: input.ax.unwrap_or(false),
        };
        browse(&self.web, &plan, &Part { find: input.find, offset: input.offset, limit: input.limit }, ctx).await
    }

    fn read_only(&self) -> bool {
        true
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["sandbox", "network"]
    }
}

/// Lets the browser load a page only when the web rules allow it, and lets a page it shows
/// request only what those rules allow it to.
struct WebGate<'a> {
    web: &'a Web,
}

#[async_trait]
impl Gate for WebGate<'_> {
    async fn admit(&mut self, url: &Url) -> Result<(), String> {
        // The browser sends the request as soon as this returns: the turn ends here.
        self.web.admit(url).await.map(drop).map_err(|stop| stop.message())
    }

    async fn admit_resource(&mut self, url: &Url) -> Result<(), String> {
        self.web.admit_resource(url).await.map_err(|stop| stop.message())
    }
}

async fn browse(web: &Web, plan: &Plan, part: &Part, ctx: &ToolCtx) -> ToolOutput {
    let started = Instant::now();
    let shown = plan.url.to_string();
    let _browser = web.browser().await;
    let driven = browser::run(Reach::Web, BUDGET, ctx, |cdp| async move {
        let mut gate = WebGate { web };
        driver::drive(cdp, plan, &mut gate).await
    });
    match driven.await {
        Ok(outcome) => respond(plan, part, outcome, ctx, started).await,
        Err(Failure::Stop(stop)) => stopped(&stop, &shown),
        Err(Failure::Time) => ToolOutput::error(format!(
            "Could not read {shown}: the browser did not finish within {} s.",
            BUDGET.as_secs()
        )),
        Err(Failure::Missing) => ToolOutput::error(
            "This sandbox image has no Chromium, so browse cannot run here: use web_fetch. (The owner names \
             another image, or none for the worker to build its own.)",
        ),
        Err(Failure::Browser { error: driver::BrowseError::Navigation(e), .. })
            if e.contains("TUNNEL_CONNECTION_FAILED") && ctx.web_proxy.is_none() =>
        {
            let host = plan.url.host_str().unwrap_or_default().to_owned();
            stopped(&Stop::Net(super::curl::Failure::Egress(host)), &shown)
        }
        Err(Failure::Browser { error, ended }) => {
            ToolOutput::error(format!("Could not read {shown}: {error}. {ended}"))
        }
    }
}

/// A proxy URL's credentials, when it has them: answered to the proxy's authentication challenge
/// over the protocol, never put on the browser's command line.
fn proxy_auth(raw: &str) -> Option<ProxyAuth> {
    let url = Url::parse(raw).ok()?;
    let username = url.username();
    if username.is_empty() {
        return None;
    }
    let password = url.password().unwrap_or_default();
    let decode = |s: &str| {
        // Percent-decode the userinfo (as URL parsers encode it), keeping anything malformed.
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0usize;
        while let Some(&b) = bytes.get(i) {
            if b == b'%'
                && let Some(v) = bytes
                    .get(i + 1..i + 3)
                    .and_then(|h| std::str::from_utf8(h).ok())
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                i += 3;
                continue;
            }
            out.push(b);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    Some(ProxyAuth { username: decode(username), password: decode(password) })
}

#[cfg(test)]
#[path = "browse_tests.rs"]
mod tests;
