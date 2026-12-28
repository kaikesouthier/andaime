//! Looking at pages that are being built: each page is opened from the agent's own server, at a
//! width and in a theme, as a phone or a desktop shows it, photographed, and measured by a script
//! ([`PROBLEMS_JS`]) that names what is wrong with it.
//!
//! - **Only the agent's own pages**: the tab opens documents from loopback, on the port of the
//!   agent's server, and nothing else ([`OwnPages`]). What a page loads from other hosts is let
//!   through and listed.
//! - **The picture first**: settling and the call's actions come before it, everything that
//!   disturbs the page (measuring, following links, tabbing through) after it.
//! - The scripts run in an isolated world: the page's own scripts can neither see nor mislead
//!   them, and its content security policy does not concern them.
//! - No captcha handling, no pacing and no disguise: none of it means anything here.

use super::{Action, BrowseError, Driver, Gate, MAX_WAIT, Outcome, num, shorten_line, text};
use crate::cdp::{Cdp, Transport};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::time::Duration;
use tokio::time::Instant;
use url::{Host, Position, Url};

/// The most of a page a picture shows, in CSS pixels from the top.
pub const MAX_HEIGHT: u32 = 6000;
/// Below this width a view is a phone's or a small tablet's: touch, no hover, double density.
pub const TOUCH_BELOW: u32 = 768;
/// The most links one call follows to see whether they lead somewhere.
pub const MAX_LINKS: usize = 60;
/// The longest side of a picture, in pixels.
const SIDE: u32 = 1600;
/// The most bytes of a picture.
const MAX_BYTES: u32 = 150 * 1024;
/// How long following the links of one page may take.
const LINKS_BUDGET: Duration = Duration::from_secs(20);
/// How long a page that says it is loading is waited for: its data may come after its load.
const PATIENCE: Duration = Duration::from_secs(8);
/// The same for a page that did not finish within [`PATIENCE`] in an earlier view.
const LESS_PATIENCE: Duration = Duration::from_secs(2);
/// How long a server that nobody finds any more is waited for, and how often it is asked. Many a build
/// tries what it built on the very port the server gets afterwards: something answers, and is gone again.
const COMES_BACK: Duration = Duration::from_secs(45);
const ASKED_EVERY: Duration = Duration::from_secs(1);
/// How many controls a page is tabbed through.
const FOCUS_STOPS: usize = 5;
/// A layout that moved more than this while loading is a problem (the web vitals' "good" limit).
const MOVED: f64 = 0.1;

/// What the scripts share.
const PAGE_JS: &str = include_str!("look/page.js");
/// Fonts, lazy pictures, animations: until the page is as a visitor sees it.
const SETTLE_JS: &str = include_str!("look/settle.js");
/// The measuring.
const PROBLEMS_JS: &str = include_str!("look/problems.js");
/// A capture of the page as one small JPEG.
const PICTURE_JS: &str = include_str!("look/picture.js");
/// The control the keyboard is on.
const FOCUS_JS: &str = include_str!("look/focus.js");
/// What the bars at the top offer at the width of now.
const BETWEEN_JS: &str = include_str!("look/between.js");
/// The widths a page is also tried at, between a phone and a desktop: a small laptop or a tablet on
/// its side, and a tablet held upright. Most pages change their header somewhere there, and nobody looks.
const BETWEEN: [u32; 2] = [1024, 800];
/// The views that are tried so: those wider than every width between.
const WIDE_FROM: u32 = 1200;
/// After an action: until what it started moving stands still.
const STILL_JS: &str = "async (page) => { await page.drawn(); await page.still(1000); await page.drawn(); }";

/// A color scheme a page is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    Light,
    Dark,
}

impl Theme {
    /// `light` or `dark`.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

/// One page, as one kind of visitor sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    /// The page's path and query, starting with `/`.
    pub path: String,
    /// The window's width in CSS pixels.
    pub width: u32,
    pub theme: Theme,
}

impl View {
    /// Whether the visitor has a touch screen.
    #[must_use]
    pub fn touch(&self) -> bool {
        self.width < TOUCH_BELOW
    }

    fn height(&self) -> u32 {
        match self.width {
            ..600 => 812,
            600..1200 => 1024,
            1200.. => 900,
        }
    }
}

impl fmt::Display for View {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {} px, {}", self.path, self.width, self.theme.id())
    }
}

/// What to look at in one call.
#[derive(Clone, Debug)]
pub struct Visit {
    /// The agent's server, on loopback.
    pub origin: Url,
    pub views: Vec<View>,
    /// Set anew before each view, as names and values: a test session, for pages behind a sign-in.
    pub cookies: Vec<(String, String)>,
    /// Wait for this selector after each page loads.
    pub wait_for: Option<String>,
    /// Done on each view before its picture is taken.
    pub actions: Vec<Action>,
    /// The whole page, not only the first screen.
    pub full_page: bool,
    /// The longest wait for a page to load.
    pub load_timeout: Duration,
    /// Views that are not done by then are left out.
    pub deadline: Instant,
}

/// What can be wrong with a page, worst first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Blank,
    /// The page asked for sent the browser to a sign-in page.
    SignIn,
    StillLoading,
    /// It says that something failed, so nobody has seen how it looks when it works.
    ErrorShown,
    FailedRequest,
    ConsoleError,
    NoViewport,
    SidewaysScroll,
    Overlap,
    CutText,
    HiddenColumns,
    NamelessCells,
    BrokenWord,
    GluedText,
    /// Two boxes, or a box and the words beside it, with no room between them.
    StuckTogether,
    BrokenImage,
    BrokenLink,
    PlaceholderText,
    WrongLanguage,
    Unstyled,
    MissingFont,
    PlainHeading,
    NoMargin,
    NoPadding,
    UnevenCards,
    UnevenSections,
    /// What stands in one row, or below each other, is a few pixels off: a logo's sign and its word.
    OutOfLine,
    /// A button as wide as the page, for one word.
    Stretched,
    /// Two fields of one form with so much air between them that they look like two forms.
    FarApart,
    /// It can be pressed, and nothing about it says so.
    PlainAction,
    /// "Create your first one", and nothing on the page that does it.
    DeadEnd,
    TwinActions,
    /// Two neighbours name the same things, such as a drawing and the list below it.
    ShownTwice,
    TallHeader,
    /// The bar at the top offers less on a narrower screen, and no menu has the rest.
    LostActions,
    /// Something scrolls by a pixel or two, and has a scroll bar for it.
    StrayScroll,
    /// An hour costs nothing beside a month that costs money: too few decimals.
    ZeroPrice,
    LowContrast,
    NoName,
    DefaultLink,
    DeadLink,
    SmallTarget,
    NoFocusStyle,
    LayoutShift,
    MissingAlt,
    Headings,
    SmallText,
    UnevenLines,
    LongLines,
    MissingIcon,
}

/// One finding: what is wrong, where, and how many elements it is about.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Problem {
    pub kind: Kind,
    pub text: String,
    #[serde(default = "one")]
    pub count: u32,
    /// The page of the same site that a dead link leads to.
    #[serde(default)]
    pub to: Option<String>,
}

fn one() -> u32 {
    1
}

impl Problem {
    fn new(kind: Kind, text: impl Into<String>, count: usize) -> Self {
        Self { kind, text: text.into(), count: u32::try_from(count).unwrap_or(u32::MAX), to: None }
    }
}

/// A picture of a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shot {
    /// The JPEG, in base64.
    pub jpeg: String,
    /// The columns the page is laid out in, to be read from left to right.
    pub columns: u32,
    /// The page goes on below what is shown: at most [`MAX_HEIGHT`] is.
    pub cut: bool,
}

/// One view, as it was seen.
#[derive(Clone, Debug)]
pub struct Seen {
    pub view: View,
    /// Where the browser ended, when it is not where it was sent (path and query).
    pub at: Option<String>,
    pub status: Option<u16>,
    pub title: String,
    /// The page's height in CSS pixels.
    pub height: u32,
    /// Why there is nothing to see. The other fields are then empty.
    pub failed: Option<String>,
    /// Worst first.
    pub problems: Vec<Problem>,
    /// What the actions did, dialogs, slow loads.
    pub notes: Vec<String>,
    pub shot: Option<Shot>,
}

impl Seen {
    fn failed(view: &View, why: String, notes: Vec<String>) -> Self {
        Self {
            view: view.clone(),
            at: None,
            status: None,
            title: String::new(),
            height: 0,
            failed: Some(why),
            problems: Vec::new(),
            notes,
            shot: None,
        }
    }

    /// Whether the page asked for was there and shown: an error page is not.
    #[must_use]
    pub fn shown(&self) -> bool {
        self.failed.is_none() && self.shot.is_some() && self.status.is_none_or(|s| s < 400)
    }
}

/// What one call saw.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// The browser's product and version.
    pub browser: String,
    pub seen: Vec<Seen>,
    /// Views there was no time left for.
    pub left_out: usize,
    /// Other hosts the pages load from, and whether something from there failed to load.
    pub hosts: BTreeMap<String, bool>,
    /// Links of the pages that were not followed: too many, or too slow.
    pub links_left: usize,
}

/// Opens the pages of `visit` on a freshly started browser behind `cdp`, which is asked to close
/// at the end, whatever happened. A page that cannot be shown is reported, not an error.
///
/// # Errors
/// The browser did not start, or was lost before it had shown anything.
pub async fn look<T: Transport>(cdp: Cdp<T>, visit: &Visit) -> Result<Report, BrowseError> {
    let mut gate = OwnPages { port: visit.origin.port_or_known_default() };
    let mut d = Driver::new(cdp, &mut gate);
    let result = d.visit(visit).await;
    let _ = d.cdp.send(None, "Browser.close", json!({})).await;
    result
}

/// Lets the tab open documents of the agent's own server only.
struct OwnPages {
    port: Option<u16>,
}

#[async_trait]
impl Gate for OwnPages {
    async fn admit(&mut self, url: &Url) -> Result<(), String> {
        if own(url, self.port) {
            Ok(())
        } else {
            Err("`look` shows only the pages of the server it started, and this is somewhere else".to_owned())
        }
    }
}

/// Whether `url` is on the agent's server: this machine (by any of its names) and its port.
fn own(url: &Url, port: Option<u16>) -> bool {
    let here = match url.host() {
        Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    here && matches!(url.scheme(), "http" | "ws") && url.port_or_known_default() == port
}

/// What the page that is open loads.
#[derive(Debug, Default)]
pub(super) struct Watch {
    port: Option<u16>,
    /// The tab's main frame: its document's own answer is the view's status, not a failure.
    frame: String,
    requests: HashMap<String, (String, Url)>,
    hosts: BTreeMap<String, bool>,
    failed: Vec<String>,
    /// The browser asked for `/favicon.ico` and there is none.
    no_icon: bool,
}

impl Watch {
    /// Takes in one event of the page's session.
    pub(super) fn event(&mut self, method: &str, params: &Value) {
        let id = text(params, "requestId");
        match method {
            "Network.requestWillBeSent" => {
                let Some(url) = params.pointer("/request/url").and_then(Value::as_str) else { return };
                let Some(url) = Url::parse(url).ok().filter(Url::has_host) else { return };
                if !own(&url, self.port) {
                    self.hosts.entry(host_of(&url)).or_insert(false);
                }
                let method = params.pointer("/request/method").and_then(Value::as_str).unwrap_or("GET");
                self.requests.insert(id.to_owned(), (method.to_owned(), url));
            }
            "Network.responseReceived" => {
                let status = params.pointer("/response/status").and_then(Value::as_u64).unwrap_or(0);
                let page = text(params, "type") == "Document" && text(params, "frameId") == self.frame;
                if status < 400 || page {
                    return;
                }
                let Some((method, url)) = self.requests.remove(id) else { return };
                if url.path() == "/favicon.ico" {
                    self.no_icon = true;
                } else if own(&url, self.port) {
                    self.fail(format!("{method} {} answered {status}", shown(&url)));
                } else {
                    self.hosts.insert(host_of(&url), true);
                }
            }
            "Network.loadingFailed" => {
                let Some((method, url)) = self.requests.remove(id) else { return };
                let why = text(params, "errorText");
                if let Some(rule) = params.get("blockedReason").and_then(Value::as_str) {
                    self.fail(format!(
                        "{method} {} was blocked by the browser ({rule})",
                        shorten_line(url.as_str(), 160)
                    ));
                } else if why == "net::ERR_ABORTED" || params.get("canceled").and_then(Value::as_bool) == Some(true) {
                    // The page itself let go of it.
                } else if own(&url, self.port) {
                    self.fail(format!("{method} {} failed: {why}", shown(&url)));
                } else {
                    self.hosts.insert(host_of(&url), true);
                }
            }
            _ => {}
        }
    }

    fn fail(&mut self, what: String) {
        if self.failed.len() < 50 && !self.failed.contains(&what) {
            self.failed.push(what);
        }
    }
}

fn host_of(url: &Url) -> String {
    url.host_str().unwrap_or_default().to_owned()
}

/// A URL of the agent's server, without the part that is the same everywhere.
fn shown(url: &Url) -> String {
    let path = url.query().map_or_else(|| url.path().to_owned(), |q| format!("{}?{q}", url.path()));
    shorten_line(&path, 160)
}

/// What a call does only once: following a link, and tabbing through a page.
#[derive(Default)]
struct Once {
    followed: HashSet<String>,
    links_left: usize,
    tabbed: HashSet<String>,
    /// Pages that were still loading when time was up.
    endless: HashSet<String>,
    /// The server went away: whether it came back.
    came_back: Option<bool>,
}

/// What [`SETTLE_JS`] tells.
#[derive(Default, Deserialize)]
struct Settled {
    #[serde(default)]
    moved: f64,
    #[serde(default)]
    pushed: String,
    /// How far a part of the page that scrolls by itself goes on.
    #[serde(default)]
    inside: f64,
    /// What still says that the page is loading, or empty.
    #[serde(default)]
    waiting: String,
}

/// What [`PROBLEMS_JS`] tells.
#[derive(Default, Deserialize)]
struct Measured {
    #[serde(default)]
    title: String,
    #[serde(default)]
    found: Vec<Problem>,
    #[serde(default)]
    links: Vec<Link>,
}

/// What [`BETWEEN_JS`] tells.
#[derive(Default, Deserialize)]
struct Bars {
    /// How far the page scrolls sideways, in pixels.
    #[serde(default)]
    past: u32,
    /// The names of the links and buttons in the bars at the top.
    #[serde(default)]
    shown: Vec<String>,
    /// Those of them that lie over one another, by two.
    #[serde(default)]
    crossed: Vec<(String, String)>,
}

#[derive(Deserialize)]
struct Link {
    to: String,
    from: String,
}

impl<T: Transport> Driver<'_, T> {
    async fn visit(&mut self, visit: &Visit) -> Result<Report, BrowseError> {
        self.open_tab().await?;
        let mut report = Report { browser: std::mem::take(&mut self.out.browser), ..Report::default() };
        // Under a virtual screen no window has the focus by itself, and its scroll bars would take
        // width a phone's do not.
        for (method, params) in [
            ("Emulation.setFocusEmulationEnabled", json!({"enabled": true})),
            ("Emulation.setScrollbarsHidden", json!({"hidden": true})),
            ("Page.bringToFront", json!({})),
        ] {
            let _ = self.page(method, params).await;
        }
        self.pause_documents().await?;
        self.ready = true;
        let mut once = Once::default();
        let mut n = 0;
        while let Some(view) = visit.views.get(n) {
            let away = once.came_back;
            let Ok(seen) = tokio::time::timeout_at(visit.deadline, self.view(view, visit, &mut once)).await else {
                report.left_out = visit.views.len() - n;
                break;
            };
            if n > 0 && away.is_none() && once.came_back == Some(true) {
                // What was seen so far was another server's.
                report.seen.clear();
                report.hosts.clear();
                once = Once { came_back: once.came_back, ..Once::default() };
                n = 0;
                continue;
            }
            n += 1;
            if let Some(own) = &mut self.own {
                for (host, failed) in std::mem::take(&mut own.hosts) {
                    *report.hosts.entry(host).or_insert(false) |= failed;
                }
            }
            match seen {
                Ok(seen) => report.seen.push(seen),
                // The browser is gone: what was seen before is still worth telling.
                Err(e) if report.seen.is_empty() => return Err(e),
                Err(e) => {
                    report.seen.push(Seen::failed(view, e.to_string(), std::mem::take(&mut self.out.notes)));
                    report.left_out = visit.views.len() - n;
                    break;
                }
            }
        }
        report.links_left = once.links_left;
        Ok(report)
    }

    /// Forgets the page before.
    fn begin(&mut self, visit: &Visit) {
        self.out = Outcome::default();
        self.pages = 0;
        self.own =
            Some(Watch { port: visit.origin.port_or_known_default(), frame: self.frame.clone(), ..Watch::default() });
    }

    /// Loads `url`. Where nobody listens any more, it waits for the server to come back, once in a call.
    async fn open(&mut self, url: &Url, visit: &Visit, once: &mut Once) -> Result<(), BrowseError> {
        let until = (Instant::now() + COMES_BACK).min(visit.deadline);
        let mut asked_again = false;
        loop {
            let opened = self.navigate(url, visit.load_timeout).await;
            let gone = match &opened {
                Err(BrowseError::Navigation(why)) if why.contains("ERR_CONNECTION_REFUSED") => true,
                // It was going when it was asked.
                Err(BrowseError::Navigation(why)) => {
                    !asked_again && (why.contains("ERR_CONNECTION_RESET") || why.contains("ERR_EMPTY_RESPONSE"))
                }
                _ => false,
            };
            if !gone || once.came_back.is_some() || Instant::now() + ASKED_EVERY >= until {
                if asked_again {
                    once.came_back = Some(opened.is_ok());
                }
                return opened;
            }
            asked_again = true;
            tokio::time::sleep(ASKED_EVERY).await;
            self.begin(visit);
        }
    }

    /// Opens, photographs and measures one view.
    ///
    /// # Errors
    /// The browser or its tab is gone. Anything else that goes wrong is part of the answer.
    async fn view(&mut self, view: &View, visit: &Visit, once: &mut Once) -> Result<Seen, BrowseError> {
        self.begin(visit);
        self.pretend(view, 0).await?;
        let url = match visit.origin.join(&view.path) {
            Ok(url) => url,
            Err(e) => return Ok(Seen::failed(view, format!("`{}` is not a path: {e}", view.path), Vec::new())),
        };
        if !visit.cookies.is_empty() {
            let origin = visit.origin.as_str();
            let cookies: Vec<Value> = visit
                .cookies
                .iter()
                .map(|(name, value)| json!({"name": name, "value": value, "url": origin}))
                .collect();
            let set = self.page("Network.setCookies", json!({"cookies": cookies})).await;
            if let Err(e) = self.lost(set)? {
                return Ok(Seen::failed(view, format!("the cookies could not be set: {e}"), Vec::new()));
            }
        }
        let opened = self.open(&url, visit, once).await;
        if let Some(why) = self.lost(opened)?.err().or_else(|| self.out.refused.take()) {
            return Ok(Seen::failed(view, why, std::mem::take(&mut self.out.notes)));
        }
        let status = self.out.status;
        if let Some(selector) = &visit.wait_for
            && !self.wait_for(selector, MAX_WAIT).await?
        {
            self.out.notes.push(format!("`{selector}` did not appear within {} s", MAX_WAIT.as_secs()));
        }
        let patience = if once.endless.contains(&view.path) { LESS_PATIENCE } else { PATIENCE };
        let patience_ms = json!({"patience": u64::try_from(patience.as_millis()).unwrap_or(u64::MAX)});
        let settled = self.script(SETTLE_JS, &[patience_ms]).await;
        let settled: Settled = self.answer(settled, "the page could not be scrolled through")?;
        self.actions(visit).await?;

        let inside = if visit.full_page { settled.inside.max(0.0) } else { 0.0 };
        let (shot, height) = self.photograph(view, visit.full_page, inside).await?;
        if inside > 0.0 {
            self.pretend(view, 0).await?;
        }

        let measured =
            self.script(PROBLEMS_JS, &[json!({"touch": view.touch(), "asked": !visit.actions.is_empty()})]).await;
        let mut measured: Measured = self.answer(measured, "the page could not be measured")?;
        let mut problems = std::mem::take(&mut measured.found);
        if !settled.waiting.is_empty() {
            once.endless.insert(view.path.clone());
            let text = format!(
                "the page still says that it is loading, {} s after it opened, and is shown that way: {}",
                patience.as_secs(),
                settled.waiting
            );
            problems.push(Problem::new(Kind::StillLoading, text, 1));
        }
        if settled.moved >= MOVED {
            let who = if settled.pushed.is_empty() { String::new() } else { format!(": {}", settled.pushed) };
            let text = format!(
                "the layout jumps while the page loads (shift {:.2}, good is under {MOVED}){who}",
                settled.moved
            );
            problems.push(Problem::new(Kind::LayoutShift, text, 1));
        }
        self.loading_problems(&mut problems);
        self.follow(&measured.links, once, &mut problems).await?;
        // A focus style rarely depends on the width: once per page, where there is a keyboard.
        let desk = visit.views.iter().any(|v| v.path == view.path && !v.touch());
        if (!view.touch() || !desk) && once.tabbed.insert(view.path.clone()) {
            self.tab_through(&mut problems).await?;
            if view.width >= WIDE_FROM {
                self.between(view, &mut problems).await?;
            }
        }
        let at = Url::parse(&self.current_url().await).ok();
        let at = at.filter(|at| (at.path(), at.query()) != (url.path(), url.query()));
        if let Some(at) = at.as_ref().filter(|at| signs_in(at) && !signs_in(&url)) {
            let text = format!(
                "this is the sign-in page, not {}: whoever is not signed in is sent to {}. Look at the page itself with \
                 the `cookies` of a test session, or `actions` that sign in with a test account",
                view.path,
                shown(at)
            );
            problems.push(Problem::new(Kind::SignIn, text, 1));
        }
        let at = at.map(|at| shown(&at));
        merge(&mut problems);

        let mut notes = std::mem::take(&mut self.out.notes);
        if let Some(refused) = self.out.refused.take() {
            notes.push(format!("not opened: {refused}"));
        }
        Ok(Seen { view: view.clone(), at, status, title: measured.title, height, failed: None, problems, notes, shot })
    }

    /// Makes the tab the screen of `view`, `taller` pixels higher than that kind of screen is.
    async fn pretend(&mut self, view: &View, taller: u32) -> Result<(), BrowseError> {
        let touch = view.touch();
        let metrics = json!({
            "width": view.width,
            "height": view.height() + taller,
            "deviceScaleFactor": if touch { 2 } else { 1 },
            "mobile": touch,
        });
        self.page("Emulation.setDeviceMetricsOverride", metrics).await?;
        self.page("Emulation.setTouchEmulationEnabled", json!({"enabled": touch, "maxTouchPoints": 5})).await?;
        let theme = json!({"features": [{"name": "prefers-color-scheme", "value": view.theme.id()}]});
        self.page("Emulation.setEmulatedMedia", theme).await?;
        Ok(())
    }

    /// Runs the call's actions, as far as they can be run on this page.
    async fn actions(&mut self, visit: &Visit) -> Result<(), BrowseError> {
        for (i, action) in visit.actions.iter().enumerate() {
            let done = self.act(action, visit.load_timeout).await;
            let done = self.lost(done)?.and_then(|done| done);
            if let Err(stop) = done {
                self.out.notes.push(format!("action {}: {stop}; the actions after it were not run", i + 1));
                break;
            }
        }
        if !visit.actions.is_empty() {
            let still = self.script(STILL_JS, &[]).await;
            let _: Value = self.answer(still, "the page did not come to rest after the actions")?;
        }
        Ok(())
    }

    /// The view's picture, and the page's height. `inside` is how far a part of the page that
    /// scrolls by itself goes on: the screen is made that much higher, so the part is seen whole.
    async fn photograph(&mut self, view: &View, full: bool, inside: f64) -> Result<(Option<Shot>, u32), BrowseError> {
        let room = MAX_HEIGHT.saturating_sub(view.height());
        if inside > 0.0 {
            self.pretend(view, whole(inside).min(room)).await?;
            let still = self.script(STILL_JS, &[]).await;
            let _: Value = self.answer(still, "the page did not come to rest")?;
        }
        let metrics = self.page("Page.getLayoutMetrics", json!({})).await;
        let metrics: Value = self.answer(metrics, "the page's size could not be read")?;
        let at = |path: &str| metrics.pointer(path).and_then(Value::as_f64).unwrap_or_default();
        let width = at("/cssLayoutViewport/clientWidth");
        let page_height = at("/cssContentSize/height");
        let shown = at("/cssVisualViewport/clientHeight");
        let (top, height) =
            if full { (0.0, page_height.min(f64::from(MAX_HEIGHT))) } else { (at("/cssVisualViewport/pageY"), shown) };
        let real_height = whole(if inside > 0.0 { f64::from(view.height()) + inside } else { page_height });
        if width < 1.0 || height < 1.0 {
            return Ok((None, real_height));
        }
        let clip = json!({"x": 0, "y": top, "width": width, "height": height, "scale": 1});
        let capture = json!({"format": "png", "optimizeForSpeed": true, "captureBeyondViewport": true, "clip": clip});
        let capture = self.page("Page.captureScreenshot", capture).await;
        let capture: Value = self.answer(capture, "the page's picture could not be taken")?;
        let limits = json!({"width": width, "side": SIDE, "bytes": MAX_BYTES});
        let made = self.script(PICTURE_JS, &[json!(text(&capture, "data")), limits]).await;
        let made: Value = self.answer(made, "the page's picture could not be made")?;
        let jpeg = text(&made, "data").to_owned();
        let shot = (!jpeg.is_empty()).then(|| Shot {
            jpeg,
            columns: whole(num(&made, "columns")).max(1),
            cut: full && real_height > whole(height),
        });
        Ok((shot, real_height))
    }

    /// The page's own errors and what it could not load.
    fn loading_problems(&mut self, problems: &mut Vec<Problem>) {
        if let Some(own) = &mut self.own {
            let failed = std::mem::take(&mut own.failed);
            problems.extend(failed.into_iter().map(|what| Problem::new(Kind::FailedRequest, what, 1)));
            if std::mem::take(&mut own.no_icon) {
                problems.push(Problem::new(Kind::MissingIcon, "the site has no icon: /favicon.ico answers 404", 1));
            }
        }
        // A failed request also shows in the console: it is told once, with what failed.
        let errors = std::mem::take(&mut self.out.console_errors);
        let errors = errors.into_iter().filter(|e| !e.starts_with("Failed to load resource"));
        problems.extend(errors.map(|e| Problem::new(Kind::ConsoleError, e, 1)));
    }

    /// Asks the server for each page the links lead to that this call has not asked for yet.
    async fn follow(
        &mut self,
        links: &[Link],
        once: &mut Once,
        problems: &mut Vec<Problem>,
    ) -> Result<(), BrowseError> {
        let until = Instant::now() + LINKS_BUDGET;
        for link in links {
            if once.followed.contains(&link.to) || changes_something(&link.to) {
                continue;
            }
            if once.followed.len() >= MAX_LINKS || Instant::now() >= until {
                once.links_left += 1;
                continue;
            }
            once.followed.insert(link.to.clone());
            // The page's own rules (its content security policy) do not concern this request.
            let Some(url) = self.current_url_joined(&link.to).await else { continue };
            let frame = self.frame.clone();
            let ask = json!({
                "frameId": frame,
                "url": url.as_str(),
                "options": {"disableCache": false, "includeCredentials": true},
            });
            let asked = self.page("Network.loadNetworkResource", ask).await;
            let Ok(answer) = self.lost(asked)? else { continue };
            if let Some(stream) = answer.pointer("/resource/stream").and_then(Value::as_str) {
                let _ = self.page("IO.close", json!({"handle": stream})).await;
            }
            let status = answer.pointer("/resource/httpStatusCode").and_then(Value::as_f64).map_or(0, whole);
            if matches!(status, 404 | 410 | 500..) {
                let text = format!("{} leads to {}, which answers {status}", link.from, shorten_line(&link.to, 120));
                let to = Some(url[Position::BeforePath..Position::AfterQuery].to_owned());
                problems.push(Problem { to, ..Problem::new(Kind::BrokenLink, text, 1) });
            }
        }
        Ok(())
    }

    async fn current_url_joined(&mut self, to: &str) -> Option<Url> {
        let here = self.current_url().await;
        Url::parse(&here).ok()?.join(to).ok()
    }

    /// Moves the keyboard through the first controls and compares each one's picture with and
    /// without the focus: when they are the same, nobody can see where the keyboard is.
    async fn tab_through(&mut self, problems: &mut Vec<Problem>) -> Result<(), BrowseError> {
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

    /// Makes the window of a wide view narrower, and names what is lost there.
    async fn between(&mut self, view: &View, problems: &mut Vec<Problem>) -> Result<(), BrowseError> {
        let bars = self.script(BETWEEN_JS, &[]).await;
        let Ok(bars) = self.lost(bars)? else { return Ok(()) };
        let whole: Bars = serde_json::from_value(bars).unwrap_or_default();
        let mut lost: Vec<(Vec<String>, Vec<u32>)> = Vec::new();
        let mut crossed: Option<(String, u32)> = None;
        for width in BETWEEN {
            self.pretend(&View { width, ..view.clone() }, 0).await?;
            let bars = self.script(BETWEEN_JS, &[]).await;
            let Ok(bars) = self.lost(bars)? else { break };
            let now: Bars = serde_json::from_value(bars).unwrap_or_default();
            if now.past > 1 && whole.past == 0 {
                let text =
                    format!("in a window {width} px wide the page scrolls sideways, {} px past its edge", now.past);
                problems.push(Problem::new(Kind::SidewaysScroll, text, 1));
            }
            if let Some((one, other)) = now.crossed.first().filter(|_| whole.crossed.is_empty() && crossed.is_none()) {
                crossed = Some((format!("\"{one}\" and \"{other}\""), width));
            }
            // A button that came instead opens a menu with the rest.
            let gone: Vec<String> = whole.shown.iter().filter(|name| !now.shown.contains(name)).cloned().collect();
            if gone.is_empty() || now.shown.iter().any(|name| !whole.shown.contains(name)) {
                continue;
            }
            match lost.iter_mut().find(|(names, _)| *names == gone) {
                Some((_, widths)) => widths.push(width),
                None => lost.push((gone, vec![width])),
            }
        }
        self.pretend(view, 0).await?;
        if let Some((names, width)) = crossed {
            let text = format!(
                "in a window {width} px wide {names} in the bar at the top lie over one another: it has more in one row \
                 than fits. Make room there: fewer entries, or the short menu up to a wider screen"
            );
            problems.push(Problem::new(Kind::Overlap, text, 1));
        }
        for (names, widths) in lost {
            let widths: Vec<String> = widths.iter().map(ToString::to_string).collect();
            let few: Vec<String> = names.iter().take(4).map(|name| format!("\"{name}\"")).collect();
            let more = if names.len() > 4 { format!(" and {} more", names.len() - 4) } else { String::new() };
            let text = format!(
                "in a window {} px wide the bar at the top no longer offers {}{more}, which it does at {} px, and no menu \
                 button comes instead: nobody with such a screen finds them there",
                widths.join(" or "),
                few.join(", "),
                view.width
            );
            problems.push(Problem::new(Kind::LostActions, text, names.len()));
        }
        Ok(())
    }

    /// A lossless picture of a piece of the page, to compare with another.
    async fn piece(&mut self, clip: &Value) -> Result<Option<String>, BrowseError> {
        let shot = json!({"format": "png", "captureBeyondViewport": true, "clip": clip});
        let shot = self.page("Page.captureScreenshot", shot).await;
        Ok(self.lost(shot)?.ok().map(|s| text(&s, "data").to_owned()).filter(|data| !data.is_empty()))
    }

    /// Runs one of the scripts in the open page, in a world of its own, and returns its answer.
    async fn script(&mut self, script: &str, args: &[Value]) -> Result<Value, BrowseError> {
        let frame = self.frame.clone();
        let world =
            self.page("Page.createIsolatedWorld", json!({"frameId": frame, "worldName": "andaime-look"})).await?;
        let args: Vec<Value> = args.iter().map(|value| json!({"value": value})).collect();
        let answer = self
            .page(
                "Runtime.callFunctionOn",
                json!({
                    "functionDeclaration": format!("function (...given) {{ return ({script})(({PAGE_JS})(), ...given); }}"),
                    "executionContextId": world.get("executionContextId"),
                    "arguments": args,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        if let Some(e) = answer.get("exceptionDetails") {
            let what = e.pointer("/exception/description").or_else(|| e.get("text")).and_then(Value::as_str);
            return Err(BrowseError::Script(
                what.unwrap_or("an exception").lines().take(2).collect::<Vec<_>>().join(" "),
            ));
        }
        Ok(answer.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    /// Moves the keyboard to the field `selector` finds. For the agent's own pages only: elsewhere
    /// login fields are never touched.
    pub(super) async fn focus(&mut self, selector: &str) -> Result<(), BrowseError> {
        let find = format!("document.querySelector({})", super::js_string(selector));
        self.eval(&format!("(() => {{ const el = {find}; el?.scrollIntoView({{block: 'center'}}); el?.focus(); }})()"))
            .await?;
        Ok(())
    }

    /// `Err` only when the browser or its tab is gone; any other failure is told in the page's
    /// notes, and the default stands in for the answer.
    fn answer<A: Default + serde::de::DeserializeOwned>(
        &mut self,
        got: Result<Value, BrowseError>,
        failure: &str,
    ) -> Result<A, BrowseError> {
        let got = self.lost(got)?.and_then(|value| {
            if value.is_null() { Ok(A::default()) } else { serde_json::from_value(value).map_err(|e| e.to_string()) }
        });
        Ok(got.unwrap_or_else(|why| {
            tracing::warn!(%failure, %why, "look");
            self.out.notes.push(format!("{failure}: {why}"));
            A::default()
        }))
    }

    /// Tells a browser that is gone (`Err`) from a request it refused (`Ok(Err(why))`).
    #[expect(clippy::unused_self, reason = "read with the calls whose answers it sorts")]
    fn lost<A>(&self, got: Result<A, BrowseError>) -> Result<Result<A, String>, BrowseError> {
        match got {
            Ok(answer) => Ok(Ok(answer)),
            Err(e @ (BrowseError::Cdp(_) | BrowseError::Crashed | BrowseError::Startup { .. })) => Err(e),
            Err(e) => Ok(Err(e.to_string())),
        }
    }
}

/// Puts the worst first, and what was found twice only once, with the two counts together.
fn merge(problems: &mut Vec<Problem>) {
    let mut merged: Vec<Problem> = Vec::with_capacity(problems.len());
    for problem in problems.drain(..) {
        match merged.iter_mut().find(|p| p.kind == problem.kind && p.text == problem.text) {
            Some(same) => same.count = same.count.saturating_add(problem.count),
            None => merged.push(problem),
        }
    }
    merged.sort_by_key(|p| p.kind);
    *problems = merged;
}

/// Whether `url` is where visitors sign in, as such pages are commonly named.
fn signs_in(url: &Url) -> bool {
    url.path_segments().into_iter().flatten().any(|part| {
        let part: String = part.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect();
        matches!(part.as_str(), "login" | "signin" | "logon" | "signon" | "sso" | "authenticate")
    })
}

/// Whether following the link `to` may do more than show a page.
fn changes_something(to: &str) -> bool {
    let to = to.to_ascii_lowercase();
    ["logout", "log-out", "signout", "sign-out", "delete", "remove", "unsubscribe"].iter().any(|word| to.contains(word))
}

/// `x` as a whole number of pixels, never negative.
fn whole(x: f64) -> u32 {
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to what a u32 holds")]
    let n = x.round().clamp(0.0, f64::from(u32::MAX)) as u32;
    n
}

#[cfg(test)]
mod tests;
