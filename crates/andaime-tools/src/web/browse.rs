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

use super::browser::{self, Failure, Reach};
use super::fetch::stopped;
use super::part::{self, Part};
use super::{Stop, Web};
use crate::beneath::Target;
use crate::error::{ToolError, blocking};
use crate::input::{asks_help, or_help, parse};
use crate::{Tool, ToolCtx};
use andaime_core::{Picture, ToolOutput, ToolSpec};
use andaime_web::browse::{self as driver, Action, CaptchaMethod, CaptchaOptions, Gate, Outcome, Plan, ProxyAuth};
use andaime_web::{block, content, render};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

/// The longest a whole call may take.
const BUDGET: Duration = Duration::from_secs(150);
/// The longest a page may take to load.
const LOAD: Duration = Duration::from_secs(20);
/// Where screenshots go, in the agent's folder (never in a task's checkout).
const SCREENSHOTS: &str = "screenshots";
/// The most bytes the accessibility tree section adds to a result.
const MAX_AX_TEXT: usize = 6 * 1024;
/// The most bytes the console errors and failed requests section adds to a result.
const MAX_REPORT_TEXT: usize = 3 * 1024;

/// The least of a page's text shown beside those two, in bytes: with it all three fit in what a
/// call usually returns.
const LEAST_PAGE_TEXT: usize = 2_700;

/// What an action may be, for the tools that take actions.
pub(super) const ACTIONS: &str = r##"Each action has exactly one of these:
{"click": target}
{"click_ax": {"role": "button", "name": "Sign in"}}: finds it by its accessibility role and name
{"type": target, "text": "...", "submit": true}: submit presses Enter afterwards
{"hover": target}
{"check": target, "checked": true}: a checkbox, radio or switch; false unchecks it
{"select": target, "value": "..."}: an option of a <select>, or by its visible text with "label"
{"key": "Enter"}: also Tab, Escape, Backspace, Delete, ArrowUp, ArrowDown, ArrowLeft, ArrowRight, Home, End, PageUp, PageDown, Space, or one character
{"scroll": "down" | "bottom"}
{"wait_ms": 2000}: at most 10000
{"wait_for": "css selector"}: at most 10 s"##;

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

/// Unique screenshot names within the process.
static SHOT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Starts Chromium with the DevTools protocol on its descriptors 3 and 4, which are this
/// script's standard input and output, in a fresh profile under `/tmp` that is removed when it
/// exits. With Xvfb it runs as a normal, headed browser on a virtual screen; without, in
/// Chromium's own headless mode.
///
/// - `--no-sandbox`: Chromium's sandbox needs user namespaces (Docker's default seccomp profile
///   refuses them) or a setuid helper (`no-new-privileges` refuses that). The container is the
///   sandbox instead: no capabilities, no new privileges, a read-only root, limits on memory
///   and processes, its own network, and a user of its own that cannot touch the agent's files.
/// - `--disable-blink-features=AutomationControlled`: attached over the DevTools protocol,
///   Chromium sets the automation flag sites read (`navigator.webdriver`); Codado turns that
///   one flag off, and so does this, with no user-agent override, no fingerprint spoofing and
///   no other stealth patch. `--enable-automation` is left out (it shows an automation infobar
///   and sets the flag too).
/// - `--enable-unsafe-swiftshader --use-gl=angle --use-angle=swiftshader`: without a GPU,
///   recent Chromium refuses WebGL contexts and its GPU process can exit during start-up;
///   software rendering (SwiftShader through ANGLE) gives the page a real WebGL context and a
///   stable browser in the container.
/// - The proxy of the agent's network, when it has one, so the egress profile applies.
/// - A managed policy in the sandbox image allows session-only cookies (needed by bot checks;
///   the profile is fresh per call and deleted after), and turns off passwords, autofill and
///   downloads.
pub(super) const HELPER: &str = r#"set -u
b=
for c in chromium chromium-browser google-chrome; do
  if command -v "$c" >/dev/null 2>&1; then b=$(command -v "$c"); break; fi
done
if [ -z "$b" ]; then echo "andaime-browse: no chromium" >&2; exit 3; fi
d=$(mktemp -d /tmp/andaime-browse.XXXXXX) || exit 4
x=
w=
y=
cleanup() {
  if [ -n "$y" ]; then kill "$y" 2>/dev/null; fi
  if [ -n "$w" ]; then kill "$w" 2>/dev/null; fi
  if [ -n "$x" ]; then kill "$x" 2>/dev/null; fi
  rm -rf "$d"
}
trap cleanup EXIT
trap 'exit 143' TERM INT
export HOME="$d" XDG_CONFIG_HOME="$d/config" XDG_CACHE_HOME="$d/cache"
mode=--headless=new
if command -v Xvfb >/dev/null 2>&1 && mkfifo "$d/display"; then
  Xvfb -displayfd 5 -screen 0 1920x1080x24 -nolisten tcp -ac -terminate 5>"$d/display" >/dev/null 2>&1 &
  x=$!
  n=$(head -n 1 "$d/display")
  if [ -n "$n" ]; then
    export DISPLAY=":$n"
    mode=
  fi
fi
set -- --no-sandbox --disable-blink-features=AutomationControlled --enable-unsafe-swiftshader \
  --use-gl=angle --use-angle=swiftshader \
  --no-first-run --no-default-browser-check \
  --disable-dev-shm-usage --disable-gpu-compositing --password-store=basic --disable-sync \
  --disable-background-networking --disable-component-update --disable-default-apps \
  --disable-breakpad --mute-audio --window-size=1920,1080 \
  --disable-background-timer-throttling --disable-backgrounding-occluded-windows \
  --disable-features=Translate,MediaRouter,OptimizationHints,AcceptCHFrame,BackForwardCache,InterestCohort \
  --no-service-autorun --disable-search-engine-choice-screen \
  --user-data-dir="$d/profile" --remote-debugging-pipe
p=${HTTPS_PROXY:-${https_proxy:-}}
case "$p" in
  *@*)
    # An authenticated proxy: a local relay adds the Proxy-Authorization header from the URL in
    # the environment (never in a command line, so no password appears in /proc), and Chromium
    # talks to the relay on loopback without credentials. One relay per browser call.
    cat > "$d/relay.py" <<'PYEOF'
import asyncio, base64, os, secrets, sys, urllib.parse

raw = os.environ.get("HTTPS_PROXY") or os.environ.get("https_proxy") or ""
u = urllib.parse.urlsplit(raw)
UP_HOST = u.hostname or "127.0.0.1"
UP_PORT = u.port or 8080
USER = urllib.parse.unquote(u.username) if u.username is not None else None
PASS = urllib.parse.unquote(u.password or "")

def auth_for(user):
    if user is None:
        return ""
    cred = (user + ":" + PASS).encode()
    return "Proxy-Authorization: Basic " + base64.b64encode(cred).decode() + "\r\n"

AUTH = auth_for(USER)
CURRENT = [AUTH]

def auth_variants():
    # The first try is the session token already in use (so every connection of the browser
    # call leaves by the same exit). If the proxy answers a failed tunnel (a dead exit node),
    # a sticky session URL (`...-sid-<token>-ttl-...`) gets new tokens; the one that works is
    # kept for the rest of the call.
    yield CURRENT[0]
    if CURRENT[0] == AUTH and USER and "-sid-" in USER:
        head, rest = USER.split("-sid-", 1)
        cut = rest.find("-ttl-")
        if cut > 0:
            tail = rest[cut:]
            for _ in range(6):
                yield auth_for(head + "-sid-an" + secrets.token_hex(8) + tail)

async def pipe(reader, writer):
    try:
        while True:
            data = await reader.read(65536)
            if not data:
                break
            writer.write(data)
            await writer.drain()
    except Exception:
        pass
    finally:
        try:
            writer.close()
        except Exception:
            pass

async def handle(cr, cw):
    try:
        head = await asyncio.wait_for(cr.readuntil(b"\r\n\r\n"), 15)
        lines = head.split(b"\r\n")
        first = lines[0].decode("latin1")
        parts = first.split(" ")
        method = parts[0] if parts else ""
        target = parts[1] if len(parts) > 1 else ""
        ur = uw = None
        if method.upper() == "CONNECT":
            for auth in auth_variants():
                try:
                    ur, uw = await asyncio.open_connection(UP_HOST, UP_PORT)
                    req = ("CONNECT " + target + " HTTP/1.1\r\nHost: " + target + "\r\n" + auth +
                           "Proxy-Connection: Keep-Alive\r\n\r\n").encode("latin1")
                    uw.write(req)
                    await uw.drain()
                    resp = await asyncio.wait_for(ur.readuntil(b"\r\n\r\n"), 20)
                except Exception:
                    if uw is not None:
                        uw.close()
                    ur = uw = None
                    continue
                if resp.startswith(b"HTTP/1.1 200") or resp.startswith(b"HTTP/1.0 200"):
                    CURRENT[0] = auth
                    break
                uw.close()
                ur = uw = None
            if uw is None:
                cw.write(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                await cw.drain()
                cw.close()
                return
            cw.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            await cw.drain()
        elif target.startswith("http://"):
            ur, uw = await asyncio.open_connection(UP_HOST, UP_PORT)
            rest = b"\r\n".join(
                l for l in lines[1:] if not l.lower().startswith(b"proxy-authorization:")
            )
            uw.write(lines[0] + b"\r\n" + CURRENT[0].encode("latin1") + rest)
            await uw.drain()
        else:
            cw.write(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            await cw.drain()
            cw.close()
            return
        await asyncio.gather(pipe(cr, uw), pipe(ur, cw))
    except Exception:
        try:
            cw.close()
        except Exception:
            pass

async def main():
    path = sys.argv[1]
    srv = await asyncio.start_server(handle, "127.0.0.1", 0)
    port = srv.sockets[0].getsockname()[1]
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        f.write(str(port))
    os.replace(tmp, path)
    async with srv:
        await srv.serve_forever()

asyncio.run(main())
PYEOF
    python3 "$d/relay.py" "$d/relay.port" >/dev/null 2>&1 &
    y=$!
    i=0
    while [ ! -s "$d/relay.port" ] && [ "$i" -lt 60 ]; do sleep 0.05; i=$((i+1)); done
    r=$(cat "$d/relay.port" 2>/dev/null || true)
    if [ -n "$r" ]; then set -- "$@" --proxy-server="127.0.0.1:$r"; fi
    ;;
  ?*)
    # No credentials: host:port (the scheme is dropped; Chromium takes only host:port here).
    p=${p#*://}
    p=${p##*@}
    set -- "$@" --proxy-server="$p"
    ;;
esac
if [ -n "$mode" ]; then set -- "$@" "$mode"; fi
"$b" "$@" about:blank 3<&0 4>&1 </dev/null >&2
"#;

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

/// One action as the model writes it: exactly one of `click`, `click_ax`, `type`, `hover`,
/// `check`, `select`, `key`, `scroll`, `wait_ms`, `wait_for`, `captcha`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ActionInput {
    #[serde(default)]
    click: Option<String>,
    #[serde(default)]
    click_ax: Option<ClickAxInput>,
    #[serde(default, rename = "type")]
    type_into: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    submit: bool,
    #[serde(default)]
    hover: Option<String>,
    #[serde(default)]
    check: Option<String>,
    #[serde(default)]
    checked: Option<bool>,
    #[serde(default)]
    select: Option<String>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    scroll: Option<String>,
    #[serde(default)]
    wait_ms: Option<u64>,
    #[serde(default)]
    wait_for: Option<String>,
    #[serde(default)]
    captcha: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClickAxInput {
    role: String,
    name: String,
}

impl ActionInput {
    /// The action, or what is wrong with the `n`th one.
    pub(super) fn action(self, n: usize) -> Result<Action, String> {
        let set = [
            self.click.is_some(),
            self.click_ax.is_some(),
            self.type_into.is_some(),
            self.hover.is_some(),
            self.check.is_some(),
            self.select.is_some(),
            self.key.is_some(),
            self.scroll.is_some(),
            self.wait_ms.is_some(),
            self.wait_for.is_some(),
            self.captcha.is_some(),
        ]
        .iter()
        .filter(|s| **s)
        .count();
        if set != 1 {
            return Err(format!(
                "action {n} must have exactly one of click, click_ax, type, hover, check, select, key, scroll, \
                 wait_ms, wait_for, captcha"
            ));
        }
        if (self.text.is_some() || self.submit) && self.type_into.is_none() {
            return Err(format!("action {n}: text and submit go with type"));
        }
        if self.checked.is_some() && self.check.is_none() {
            return Err(format!("action {n}: checked goes with check"));
        }
        if (self.value.is_some() || self.label.is_some()) && self.select.is_none() {
            return Err(format!("action {n}: value and label go with select"));
        }
        let selector = |s: String| {
            let s = s.trim().to_owned();
            if s.is_empty() || s.len() > 500 {
                Err(format!("action {n}: the selector must be 1 to 500 characters"))
            } else {
                Ok(s)
            }
        };
        if let Some(s) = self.click {
            return Ok(Action::Click(selector(s)?));
        }
        if let Some(ax) = self.click_ax {
            let role = ax.role.trim().to_owned();
            let name = ax.name.trim().to_owned();
            if role.is_empty() || role.len() > 60 {
                return Err(format!("action {n}: click_ax needs a role of 1 to 60 characters"));
            }
            if name.is_empty() || name.len() > 200 {
                return Err(format!("action {n}: click_ax needs a name of 1 to 200 characters"));
            }
            return Ok(Action::ClickAx { role, name });
        }
        if let Some(s) = self.type_into {
            let text = self.text.ok_or_else(|| format!("action {n}: type needs text"))?;
            if text.chars().count() > driver::MAX_TYPED {
                return Err(format!("action {n}: text is longer than {} characters", driver::MAX_TYPED));
            }
            return Ok(Action::Type { selector: selector(s)?, text, submit: self.submit });
        }
        if let Some(s) = self.hover {
            return Ok(Action::Hover(selector(s)?));
        }
        if let Some(s) = self.check {
            return Ok(Action::Check { target: selector(s)?, checked: self.checked.unwrap_or(true) });
        }
        if let Some(s) = self.select {
            let value = self.value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
            let label = self.label.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
            if value.is_none() && label.is_none() {
                return Err(format!("action {n}: select needs value or label"));
            }
            if value.as_ref().is_some_and(|v| v.len() > 500) || label.as_ref().is_some_and(|v| v.len() > 500) {
                return Err(format!("action {n}: select value or label is longer than 500 characters"));
            }
            return Ok(Action::Select { target: selector(s)?, value, label });
        }
        if let Some(key) = self.key {
            let key = key.trim().to_owned();
            if key.is_empty() || key.len() > 40 {
                return Err(format!("action {n}: key must be 1 to 40 characters"));
            }
            return Ok(Action::Key(key));
        }
        if let Some(s) = self.scroll {
            return match s.as_str() {
                "down" => Ok(Action::Scroll { to_bottom: false }),
                "bottom" => Ok(Action::Scroll { to_bottom: true }),
                other => Err(format!("action {n}: scroll is \"down\" or \"bottom\", not `{other}`")),
            };
        }
        if let Some(ms) = self.wait_ms {
            return Ok(Action::Wait(Duration::from_millis(ms).min(driver::MAX_WAIT)));
        }
        if let Some(how) = self.captcha {
            return match how.as_str() {
                "auto" => Ok(Action::Captcha(CaptchaMethod::Auto)),
                "solve" => Ok(Action::Captcha(CaptchaMethod::Solve)),
                other => Err(format!("action {n}: captcha is \"auto\" or \"solve\", not `{other}`")),
            };
        }
        match self.wait_for {
            Some(s) => Ok(Action::WaitFor(selector(s)?)),
            None => Err(format!("action {n} is empty")),
        }
    }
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

/// Lets the browser load a page only when the web rules allow it.
struct WebGate<'a> {
    web: &'a Web,
}

#[async_trait]
impl Gate for WebGate<'_> {
    async fn admit(&mut self, url: &Url) -> Result<(), String> {
        // The browser sends the request as soon as this returns: the turn ends here.
        self.web.admit(url).await.map(drop).map_err(|stop| stop.message())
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

/// The output for what the browser ended on.
async fn respond(plan: &Plan, part: &Part, outcome: Outcome, ctx: &ToolCtx, started: Instant) -> ToolOutput {
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let final_url = if outcome.url.is_empty() { plan.url.to_string() } else { outcome.url.clone() };
    let mut metadata = json!({
        "url": final_url,
        "status": outcome.status,
        "browser": outcome.browser,
        "duration_ms": duration_ms,
        "ax_nodes": outcome.ax.len(),
        "ax_truncated": outcome.ax_truncated,
        "console_errors": outcome.console_error_count,
        "failed_requests": outcome.failed_request_count,
    });
    let set = |metadata: &mut Value, key: &str, value: Value| {
        if let Some(m) = metadata.as_object_mut() {
            m.insert(key.to_owned(), value);
        }
    };
    let ax_text = ax_report(&outcome);
    let report = page_report(&outcome);
    let nowhere = outcome.url.is_empty() || outcome.url == "about:blank" || outcome.url.starts_with("chrome-error:");
    if outcome.refused.is_some() && nowhere {
        let why = outcome.refused.unwrap_or_default();
        set(&mut metadata, "stopped", json!("refused"));
        let mut message = format!("Could not open {}: {why}.", plan.url);
        append_port_sections(&mut message, &ax_text, &report);
        return ToolOutput::error(message).with_metadata(metadata);
    }
    let status = outcome.status.unwrap_or(200);
    if let Some(c) = &outcome.captcha {
        set(&mut metadata, "captcha", c.clone());
    }
    let solved = outcome.captcha.as_ref().is_some_and(|c| c.get("state").and_then(Value::as_str) == Some("passed"));
    if let Some(b) = block::detect(status, &outcome.headers, &outcome.html, &outcome.title)
        && !solved
    {
        set(&mut metadata, "blocked", json!(b.kind()));
        let message = match &outcome.captcha {
            Some(c) if c.get("kind").and_then(Value::as_str).is_some() => {
                let kind = c.get("kind").and_then(Value::as_str).unwrap_or("captcha");
                let state = c.get("state").and_then(Value::as_str).unwrap_or("waiting");
                let what = if matches!(kind, "cloudflare_challenge" | "hcaptcha") {
                    "The captcha's free attempt is all there is for it; use another source."
                } else if state == "challenge" {
                    "The captcha showed a challenge (images or a puzzle). Try {\"captcha\": \"solve\"} when a solving service is set up on the worker."
                } else {
                    "The captcha did not pass. Try {\"captcha\": \"solve\"} when a solving service is set up on the worker, or use another source."
                };
                b.message_captcha(&final_url, status, what)
            }
            _ => b.message(&final_url, status),
        };
        let mut message = message;
        if !outcome.notes.is_empty() {
            message.push_str(&format!("\n\nThe browser reported: {}.", outcome.notes.join("; ")));
        }
        append_port_sections(&mut message, &ax_text, &report);
        return ToolOutput::error(message).with_metadata(metadata);
    }
    let base = Url::parse(&final_url).unwrap_or_else(|_| plan.url.clone());
    let mut rendered = render::render_html(&outcome.html, &base);
    if rendered.title.is_empty() {
        rendered.title.clone_from(&outcome.title);
    }
    let mut page = content::from_rendered(rendered, false);
    let mut notes: Vec<String> = page.note.take().into_iter().collect();
    if let Some(why) = &outcome.refused {
        notes.push(format!("a later page was not opened: {why}"));
    }
    let mut header: Vec<content::HeaderLine> = vec![("URL", final_url.clone())];
    if final_url != plan.url.as_str() {
        header.push(("Opened", plan.url.to_string()));
    }
    if !(200..300).contains(&status) {
        header.push(("Status", format!("HTTP {status}")));
    }
    if let Some(shot) = outcome.screenshot {
        let bytes = shot.len();
        match save_screenshot(shot, ctx).await {
            Ok((shown, path)) => {
                header.push(("Screenshot", shown.clone()));
                set(&mut metadata, "screenshot", json!(path));
                set(&mut metadata, "screenshot_path", json!(shown));
                set(&mut metadata, "screenshot_bytes", json!(bytes));
                set(&mut metadata, "screenshot_mime", json!("image/png"));
            }
            Err(e) => notes.push(format!("the screenshot could not be saved: {e}")),
        }
    }
    let images = outcome.picture.map(|jpeg| Picture::new(final_url.clone(), "image/jpeg", jpeg));
    if !outcome.notes.is_empty() {
        header.push(("Done", outcome.notes.join("; ")));
    }
    page.note = (!notes.is_empty()).then(|| notes.join("; "));
    // A wrong `find` or `offset` does not cost what was done on the page: it is said beside its start.
    let from = match part.start(&page.text) {
        Ok((from, found)) => {
            header.extend(found.map(|found| ("Found", found)));
            from
        }
        Err(why) => {
            header.push(("Found", format!("nothing: {why}")));
            0
        }
    };
    let room = part.most(&ctx.limits).saturating_sub(ax_text.len() + report.len()).max(LEAST_PAGE_TEXT);
    let content::Composed { mut text, part, cut } = content::compose(&header, &page, from, room);
    set(&mut metadata, "cut", json!(cut));
    append_port_sections(&mut text, &ax_text, &report);
    if let Some(part) = part {
        text.push('\n');
        text.push_str(&part);
    }
    if status >= 400 && !solved {
        let text = format!("{final_url} answered HTTP {status}.\n\n{text}");
        return ToolOutput::error(text).with_metadata(metadata).with_images(images.into_iter().collect());
    }
    ToolOutput::ok(text).with_metadata(metadata).truncated(cut).with_images(images.into_iter().collect())
}

/// Appends the accessibility snapshot and page-error sections, when there are any.
fn append_port_sections(text: &mut String, ax: &str, report: &str) {
    if !ax.is_empty() {
        text.push_str("\n\n");
        text.push_str(ax);
    }
    if !report.is_empty() {
        text.push_str("\n\n");
        text.push_str(report);
    }
}

/// The accessibility tree as compact lines: `e3 button "Sign in"`, with value and state.
fn ax_report(outcome: &driver::Outcome) -> String {
    if outcome.ax.is_empty() {
        return String::new();
    }
    let mut out = String::from("Accessibility tree:\n");
    for node in &outcome.ax {
        out.push_str(&node.id);
        out.push(' ');
        out.push_str(&node.role);
        let name = collapse_ws(&node.name);
        if !name.is_empty() {
            out.push_str(&format!(" \"{}\"", escape_quoted(&name)));
        }
        if let Some(value) = &node.value {
            let value = collapse_ws(value);
            if !value.is_empty() && value != name {
                out.push_str(&format!(" value=\"{}\"", escape_quoted(&value)));
            }
        }
        for property in &node.properties {
            out.push(' ');
            out.push_str(property);
        }
        out.push('\n');
    }
    if outcome.ax_truncated {
        out.push_str(&format!("[accessibility tree cut at {} nodes]\n", driver::MAX_AX_NODES));
    }
    cap_section(out, MAX_AX_TEXT)
}

/// Console errors and failed network requests, when any were seen.
fn page_report(outcome: &driver::Outcome) -> String {
    let mut out = String::new();
    if !outcome.console_errors.is_empty() {
        out.push_str("Console errors:\n");
        for error in &outcome.console_errors {
            out.push_str(&format!("- {error}\n"));
        }
        let kept = u32::try_from(outcome.console_errors.len()).unwrap_or(u32::MAX);
        let more = outcome.console_error_count.saturating_sub(kept);
        if more > 0 {
            out.push_str(&format!("- ... and {more} more\n"));
        }
    }
    if !outcome.failed_requests.is_empty() {
        out.push_str("Failed requests:\n");
        for failure in &outcome.failed_requests {
            out.push_str(&format!("- {failure}\n"));
        }
        let kept = u32::try_from(outcome.failed_requests.len()).unwrap_or(u32::MAX);
        let more = outcome.failed_request_count.saturating_sub(kept);
        if more > 0 {
            out.push_str(&format!("- ... and {more} more\n"));
        }
    }
    cap_section(out, MAX_REPORT_TEXT)
}

fn cap_section(mut text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let keep = crate::text::floor_boundary(&text, max.saturating_sub(40));
    text.truncate(keep);
    text.push_str("\n[section cut to fit]\n");
    text
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn escape_quoted(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Writes `png` under the agent's folder, in [`SCREENSHOTS`]. Returns the path as the agent
/// sees it (`/work/screenshots/…` in a sandbox) and as it is on this machine.
async fn save_screenshot(png: Vec<u8>, ctx: &ToolCtx) -> Result<(String, String), String> {
    let stamp =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or_default();
    let n = SHOT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!("{SCREENSHOTS}/browse-{stamp}-{n}.png");
    let (raw, shown) = match ctx.guard.allowed_root() {
        // A sandboxed agent: its folder, which it sees as /work.
        Some(root) => (root.join(&name).to_string_lossy().into_owned(), format!("/work/{name}")),
        None => (name.clone(), name.clone()),
    };
    let path = ctx.guard.resolve(&ctx.cwd, &raw).map_err(|e| e.to_string())?;
    let guard = Arc::clone(&ctx.guard);
    let at = path.clone();
    blocking(move || {
        let target = Target::new(&guard, &at, true).map_err(|e| ToolError::io("create the folder for", &name, e))?;
        target.replace(&png, None).map_err(|e| ToolError::io("write", &name, e))
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok((shown, path.display().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(v: Value) -> Result<Action, String> {
        serde_json::from_value::<ActionInput>(v).map_err(|e| e.to_string())?.action(1)
    }

    #[test]
    fn actions_are_read_strictly() {
        assert_eq!(action(json!({"click": " #more "})), Ok(Action::Click("#more".into())));
        assert_eq!(action(json!({"click": "e12"})), Ok(Action::Click("e12".into())));
        assert_eq!(
            action(json!({"click_ax": {"role": " button ", "name": " Sign in "}})),
            Ok(Action::ClickAx { role: "button".into(), name: "Sign in".into() })
        );
        assert!(action(json!({"click_ax": {"role": "button"}})).unwrap_err().contains("missing field"));
        assert!(action(json!({"click_ax": {"role": "button", "name": " "}})).unwrap_err().contains("needs a name"));
        assert_eq!(
            action(json!({"type": "#q", "text": "vps", "submit": true})),
            Ok(Action::Type { selector: "#q".into(), text: "vps".into(), submit: true })
        );
        assert_eq!(action(json!({"hover": "#go"})), Ok(Action::Hover("#go".into())));
        assert_eq!(action(json!({"check": "#agree"})), Ok(Action::Check { target: "#agree".into(), checked: true }));
        assert_eq!(
            action(json!({"check": "e3", "checked": false})),
            Ok(Action::Check { target: "e3".into(), checked: false })
        );
        assert_eq!(
            action(json!({"select": "#choice", "value": "b"})),
            Ok(Action::Select { target: "#choice".into(), value: Some("b".into()), label: None })
        );
        assert_eq!(
            action(json!({"select": "#choice", "label": " Beta "})),
            Ok(Action::Select { target: "#choice".into(), value: None, label: Some("Beta".into()) })
        );
        assert_eq!(action(json!({"key": "Enter"})), Ok(Action::Key("Enter".into())));
        assert_eq!(action(json!({"scroll": "bottom"})), Ok(Action::Scroll { to_bottom: true }));
        assert_eq!(action(json!({"wait_ms": 99_999})), Ok(Action::Wait(driver::MAX_WAIT)));
        assert_eq!(action(json!({"wait_for": ".x"})), Ok(Action::WaitFor(".x".into())));
        assert_eq!(action(json!({"captcha": "auto"})), Ok(Action::Captcha(CaptchaMethod::Auto)));
        assert_eq!(action(json!({"captcha": "solve"})), Ok(Action::Captcha(CaptchaMethod::Solve)));
        assert!(action(json!({"captcha": "click"})).unwrap_err().contains("\"auto\" or \"solve\""));
        assert!(action(json!({"click": "a", "scroll": "down"})).unwrap_err().contains("exactly one"));
        assert!(action(json!({})).unwrap_err().contains("exactly one"));
        assert!(action(json!({"type": "#q"})).unwrap_err().contains("needs text"));
        assert!(action(json!({"click": "a", "text": "x"})).unwrap_err().contains("go with type"));
        assert!(
            action(json!({"check": "#agree", "checked": true, "scroll": "down"})).unwrap_err().contains("exactly one")
        );
        assert!(action(json!({"hover": "#go", "checked": true})).unwrap_err().contains("checked goes with check"));
        assert!(action(json!({"select": "#choice"})).unwrap_err().contains("needs value or label"));
        assert!(action(json!({"click": "#go", "value": "b"})).unwrap_err().contains("value and label go with select"));
        assert!(action(json!({"scroll": "up"})).unwrap_err().contains("\"down\" or \"bottom\""));
        assert!(action(json!({"click": ""})).unwrap_err().contains("1 to 500"));
        assert!(action(json!({"drag": "a"})).unwrap_err().contains("unknown field"));
    }

    #[test]
    fn the_helper_starts_a_real_browser_with_the_webdriver_flag_off() {
        assert!(HELPER.contains("--remote-debugging-pipe") && HELPER.contains("3<&0 4>&1"));
        assert!(HELPER.contains("--disable-blink-features=AutomationControlled"));
        assert!(HELPER.contains("--enable-unsafe-swiftshader"));
        assert!(HELPER.contains("--use-gl=angle") && HELPER.contains("--use-angle=swiftshader"));
        assert!(HELPER.contains("--headless=new") && HELPER.contains("Xvfb"));
        for never in
            ["--enable-automation", "--user-agent", "webdriver", "--remote-debugging-port", "stealth", "navigator"]
        {
            assert!(!HELPER.contains(never), "{never}");
        }
    }

    #[tokio::test]
    async fn an_unsolved_captcha_block_does_not_forbid_solving_and_a_solved_one_is_not_a_block() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::testutil::ctx_in(dir.path(), &[]);
        let plan = Plan {
            url: Url::parse("https://example.org/").unwrap(),
            wait_for: None,
            actions: Vec::new(),
            screenshot: false,
            load_timeout: Duration::from_secs(5),
            captcha: CaptchaOptions::default(),
            proxy_auth: None,
            ax: false,
        };
        let outcome = |captcha: Value| Outcome {
            browser: "Chrome/131".into(),
            url: "https://example.org/".into(),
            title: "Just a moment...".into(),
            html: include_str!("../../../andaime-web/tests/fixtures/cloudflare-challenge.html").into(),
            status: Some(403),
            headers: vec![("cf-mitigated".into(), "challenge".into())],
            screenshot: None,
            notes: Vec::new(),
            refused: None,
            captcha: Some(captcha),
            ..Outcome::default()
        };
        let out = respond(
            &plan,
            &Part::default(),
            outcome(json!({"kind": "cloudflare_challenge", "state": "waiting", "method": "auto"})),
            &ctx,
            Instant::now(),
        )
        .await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.starts_with(block::BLOCKED), "{}", out.content);
        assert!(out.content.contains("free attempt is all there is"), "{}", out.content);
        assert_eq!(out.metadata["blocked"], "challenge");
        assert_eq!(out.metadata["captcha"]["kind"], "cloudflare_challenge");
        // Once a captcha passed, the old challenge's status and marks are not a block.
        let out = respond(
            &plan,
            &Part::default(),
            outcome(json!({"kind": "cloudflare_challenge", "state": "passed", "method": "auto"})),
            &ctx,
            Instant::now(),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.metadata.get("blocked").is_none());
    }

    #[tokio::test]
    async fn ax_snapshots_page_errors_and_screenshot_metadata_are_in_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::testutil::ctx_in(dir.path(), &[]);
        let plan = Plan {
            url: Url::parse("https://example.org/").unwrap(),
            wait_for: None,
            actions: Vec::new(),
            screenshot: true,
            load_timeout: Duration::from_secs(5),
            captcha: CaptchaOptions::default(),
            proxy_auth: None,
            ax: true,
        };
        let outcome = Outcome {
            browser: "Chrome/131".into(),
            url: "https://example.org/".into(),
            title: "Example".into(),
            html: "<html><body><h1>Hello</h1><a href='/docs'>Docs</a></body></html>".into(),
            status: Some(200),
            headers: vec![("Content-Type".into(), "text/html".into())],
            screenshot: Some(b"\x89PNG\r\n\x1a\nfake".to_vec()),
            picture: Some("/9j/AA".into()),
            notes: vec!["clicked `#go`".into()],
            refused: None,
            captcha: None,
            ax: vec![
                driver::AxNode {
                    id: "e1".into(),
                    role: "heading".into(),
                    name: "Hello".into(),
                    value: None,
                    properties: vec!["level=1".into()],
                    backend_id: Some(10),
                },
                driver::AxNode {
                    id: "e2".into(),
                    role: "link".into(),
                    name: "Docs \"v2\"".into(),
                    value: Some("/docs".into()),
                    properties: vec!["focused".into()],
                    backend_id: Some(11),
                },
            ],
            ax_truncated: false,
            console_errors: vec!["TypeError: boom (https://example.org/app.js:3)".into()],
            failed_requests: vec!["GET https://example.org/missing: net::ERR_FAILED".into()],
            console_error_count: 1,
            failed_request_count: 1,
        };
        let out = respond(&plan, &Part::default(), outcome, &ctx, Instant::now()).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("Accessibility tree:\n"), "{}", out.content);
        assert!(out.content.contains("e1 heading \"Hello\" level=1"), "{}", out.content);
        assert!(out.content.contains("e2 link \"Docs \\\"v2\\\"\" value=\"/docs\" focused"), "{}", out.content);
        assert!(out.content.contains("Console errors:\n- TypeError: boom"), "{}", out.content);
        assert!(out.content.contains("Failed requests:\n- GET https://example.org/missing"), "{}", out.content);
        assert_eq!(out.metadata["ax_nodes"], 2);
        assert_eq!(out.metadata["ax_truncated"], false);
        assert_eq!(out.metadata["console_errors"], 1);
        assert_eq!(out.metadata["failed_requests"], 1);
        assert_eq!(out.metadata["screenshot_mime"], "image/png");
        assert_eq!(out.metadata["screenshot_bytes"], 12);
        let path = out.metadata["screenshot"].as_str().unwrap();
        assert!(std::path::Path::new(path).exists(), "screenshot saved at {path}");
        assert!(out.metadata["screenshot_path"].as_str().unwrap().contains("screenshots/"));
        assert!(out.content.contains("Screenshot: screenshots/"), "{}", out.content);
        assert_eq!(out.images, [Picture::new("https://example.org/", "image/jpeg", "/9j/AA")]);
    }

    #[test]
    fn report_sections_are_bounded() {
        let outcome = Outcome {
            ax: (0..300)
                .map(|i| driver::AxNode {
                    id: format!("e{i}"),
                    role: "link".into(),
                    name: "x".repeat(80),
                    value: None,
                    properties: Vec::new(),
                    backend_id: None,
                })
                .collect(),
            ax_truncated: true,
            console_errors: vec!["e".repeat(400); 10],
            console_error_count: 25,
            failed_requests: vec!["f".repeat(400); 10],
            failed_request_count: 12,
            ..Outcome::default()
        };
        let ax = ax_report(&outcome);
        assert!(ax.len() <= MAX_AX_TEXT + 40, "{}", ax.len());
        assert!(ax.contains("accessibility tree cut at 200 nodes") || ax.contains("section cut to fit"), "{ax}");
        let report = page_report(&outcome);
        assert!(report.len() <= MAX_REPORT_TEXT + 40, "{}", report.len());
        assert!(report.contains("... and 15 more") || report.contains("section cut to fit"), "{report}");
        assert!(ax_report(&Outcome::default()).is_empty());
        assert!(page_report(&Outcome::default()).is_empty());
    }
}
