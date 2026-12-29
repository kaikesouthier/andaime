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

mod between;
mod focus;
mod follow;
mod picture;
mod problems;
mod report;
mod sign_in;
mod watch;

pub use follow::MAX_LINKS;
pub use picture::{MAX_HEIGHT, Shot};
pub use report::{Kind, Problem, Report, Seen};
pub use sign_in::SignIn;
pub(super) use watch::Watch;

use super::{Action, BrowseError, Driver, MAX_WAIT, Outcome};
use crate::cdp::{Cdp, Transport};
use between::WIDE_FROM;
use follow::Link;
use problems::PROBLEMS_JS;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt;
use std::time::Duration;
use tokio::time::Instant;
use url::Url;
use watch::{OwnPages, shown};

/// Below this width a view is a phone's or a small tablet's: touch, no hover, double density.
pub const TOUCH_BELOW: u32 = 768;
/// How long a page that says it is loading is waited for: its data may come after its load.
const PATIENCE: Duration = Duration::from_secs(8);
/// The same for a page that did not finish within [`PATIENCE`] in an earlier view.
const LESS_PATIENCE: Duration = Duration::from_secs(2);
/// How long a server that nobody finds any more is waited for, and how often it is asked. Many a build
/// tries what it built on the very port the server gets afterwards: something answers, and is gone again.
const COMES_BACK: Duration = Duration::from_secs(45);
const ASKED_EVERY: Duration = Duration::from_secs(1);
/// A layout that moved more than this while loading is a problem (the web vitals' "good" limit).
const MOVED: f64 = 0.1;

/// What the scripts share.
const PAGE_JS: &str = include_str!("look/page.js");
/// Fonts, lazy pictures, animations: until the page is as a visitor sees it.
const SETTLE_JS: &str = include_str!("look/settle.js");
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
    /// Done once, before the first view.
    pub sign_in: Option<SignIn>,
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
            if n == 0
                && let Ok(refused) = tokio::time::timeout_at(visit.deadline, self.sign_in(visit, &mut once)).await
                && let Some(refused) = refused?
            {
                report.seen.push(refused);
                break;
            }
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
        self.actions(&visit.actions, visit.load_timeout).await?;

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
                 `sign_in`, or with the `cookies` of a session that the server knows from its start",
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

    /// Runs `actions`, as far as they can be run on this page. Returns whether all could.
    async fn actions(&mut self, actions: &[Action], load_timeout: Duration) -> Result<bool, BrowseError> {
        let mut all = true;
        for (i, action) in actions.iter().enumerate() {
            let done = self.act(action, load_timeout).await;
            let done = self.lost(done)?.and_then(|done| done);
            if let Err(stop) = done {
                self.out.notes.push(format!("action {}: {stop}; the actions after it were not run", i + 1));
                all = false;
                break;
            }
        }
        if !actions.is_empty() {
            let still = self.script(STILL_JS, &[]).await;
            let _: Value = self.answer(still, "the page did not come to rest after the actions")?;
        }
        Ok(all)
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

/// Whether `url` is where visitors sign in.
fn signs_in(url: &Url) -> bool {
    is_sign_in(url.path())
}

/// Whether the page at `path` is the one where visitors sign in, as such pages are commonly named.
#[must_use]
pub fn is_sign_in(path: &str) -> bool {
    path.split(['?', '#']).next().unwrap_or_default().split('/').any(|part| {
        let part: String = part.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect();
        matches!(part.as_str(), "login" | "signin" | "logon" | "signon" | "sso" | "authenticate")
    })
}

/// `x` as a whole number of pixels, never negative.
fn whole(x: f64) -> u32 {
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to what a u32 holds")]
    let n = x.round().clamp(0.0, f64::from(u32::MAX)) as u32;
    n
}

#[cfg(test)]
mod tests;
