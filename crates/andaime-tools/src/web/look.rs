//! `look`: shows an agent the pages it is building. It builds the project if asked, serves it
//! ([`server`]), opens the pages in a real Chromium in the same sandbox
//! ([`andaime_web::browse::look`]) and returns their pictures with what is measurably wrong with
//! each ([`report`]). Server and browser are gone when the call ends.

mod report;
#[cfg_attr(not(unix), expect(dead_code, reason = "commands run on Unix only"))]
mod server;

use super::browse::{ACTIONS, ActionInput};
use super::browser::{self, Failure, Reach};
use super::{Web, curl};
use crate::error::{ToolError, blocking};
use crate::hints;
use crate::input::{asks_help, or_help, parse};
use crate::shell::{ScriptRun, run_script};
use crate::{Tool, ToolCtx};
use andaime_core::{MAX_PICTURES, ToolOutput, ToolSpec};
use andaime_web::browse::look::{self as driver, Theme, View, Visit};
use andaime_web::browse::{Action, MAX_ACTIONS};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use server::{Down, Served, Server};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// The longest a whole call takes, so that it ends by itself, with what it has seen, before the
/// controller gives it up (420 s).
const CALL: Duration = Duration::from_secs(390);
/// The longest the build may take.
const BUILD: Duration = Duration::from_secs(240);
/// The longest the pages are looked at.
const SHOW: Duration = Duration::from_secs(120);
/// What the browser is given beyond that to end by itself.
const CLOSING: Duration = Duration::from_secs(10);
/// The longest a page may take to load: a development server compiles it first.
const LOAD: Duration = Duration::from_secs(30);
/// The most pages a call may name; it shows the first [`MAX_PICTURES`] pictures of them.
const MAX_PAGES: usize = 50;
const MAX_COOKIES: usize = 20;
/// The widths a window may have, in CSS pixels.
const WIDTHS: std::ops::RangeInclusive<u32> = 320..=2560;
/// A phone and a desktop.
const USUAL_WIDTHS: [u32; 2] = [375, 1440];
/// The most of a failed build's output shown, in bytes.
const BUILD_OUTPUT: usize = 10_000;

/// What `help: true` answers, together with [`ACTIONS`].
const HELP: &str = r##"look builds the project, serves it, opens each page in a real browser at each width and theme, and returns the pictures with what is measurably wrong. Everything it started is gone when it returns. Paths are relative to your working directory.
- build: a shell command to run first, such as `npm run build` (at most 240 s). If it fails, you get its output and no pictures.
- root: the folder of static files to serve, such as `dist`, with clean addresses: /about finds about.html.
- start and port: for a project that answers with a server of its own (Next.js, say), the command that starts it and the port it listens on, which it also gets as PORT. It is waited for while it prints something new, at most 240 s, so it may build the project first.
- pages: paths that start with /, at most 50. A call shows 8 pictures (pages x widths x themes) and names what is left for the next one. A long page is shown in columns, read from left to right.
- widths: 320 to 2560 px; below 768 it is a touch screen.
- themes: what prefers-color-scheme says; "light" unless you say so.
- full_page: false shows only the screen as it is after the actions, not the whole page.
- cookies: what each page is opened with, such as {"session": "test"}: the project's own test session.
- wait_for: a CSS selector to wait for after each page loads (at most 10 s).
- actions: done in order before the picture, to see a state such as an open menu or an error message. They go with one page. Targets are CSS selectors.
{ACTIONS}
Example: {"start": "npm run dev", "port": 5173, "pages": ["/login"], "themes": ["light", "dark"]}"##;

pub(crate) struct LookTool {
    web: Arc<Web>,
}

impl LookTool {
    pub(crate) fn new(web: Arc<Web>) -> Self {
        Self { web }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    build: Option<String>,
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    start: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    pages: Vec<PageInput>,
    #[serde(default)]
    widths: Option<Vec<u32>>,
    #[serde(default)]
    themes: Option<Vec<Theme>>,
    #[serde(default)]
    full_page: Option<bool>,
    #[serde(default)]
    cookies: BTreeMap<String, String>,
    #[serde(default)]
    actions: Vec<ActionInput>,
    #[serde(default)]
    wait_for: Option<String>,
}

/// A page as models write it: its path, or an object around it with what else they want to see of
/// it (`{"path": "/", "viewport": "phone"}`), which the widths and themes of the call cover.
#[derive(Deserialize)]
#[serde(untagged)]
enum PageInput {
    Path(String),
    Object {
        #[serde(alias = "url", alias = "page")]
        path: String,
    },
}

/// Where the pages come from.
#[derive(Debug, PartialEq, Eq)]
enum Source {
    /// A folder of static files, as the agent names it.
    Folder(String),
    /// A server of the project's own.
    Command { start: String, port: u16 },
}

/// A checked call.
#[derive(Debug)]
struct Request {
    build: Option<String>,
    source: Source,
    views: Vec<View>,
    /// What was asked for beyond what one call shows.
    left: Vec<View>,
    full_page: bool,
    cookies: Vec<(String, String)>,
    actions: Vec<Action>,
    wait_for: Option<String>,
}

/// `items` without the ones that came before.
fn distinct<T: PartialEq>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut kept: Vec<T> = Vec::new();
    for item in items {
        if !kept.contains(&item) {
            kept.push(item);
        }
    }
    kept
}

/// A page's path as the agent wrote it, checked.
fn page(input: &PageInput) -> Result<String, String> {
    let (PageInput::Path(raw) | PageInput::Object { path: raw }) = input;
    // An object may also come as the text of one.
    if let Some(inner) =
        raw.trim_start().starts_with('{').then(|| serde_json::from_str::<PageInput>(raw).ok()).flatten()
    {
        return page(&inner);
    }
    let path = raw.trim();
    if !path.starts_with('/') || path.starts_with("//") || path.contains('\\') || path.len() > 500 {
        return Err(format!("`{path}` is not a page: give its path on the server, such as /pricing"));
    }
    Ok(path.to_owned())
}

/// The cookies as the browser takes them.
fn cookies(input: BTreeMap<String, String>) -> Result<Vec<(String, String)>, String> {
    if input.len() > MAX_COOKIES {
        return Err(format!("at most {MAX_COOKIES} cookies"));
    }
    let bad = |c: char| c.is_control() || c == ';';
    for (name, value) in &input {
        if name.is_empty() || name.contains(|c: char| bad(c) || c.is_whitespace() || c == '=') || value.contains(bad) {
            return Err(format!(
                "`{name}` is not a cookie: give its name and its value, such as {{\"session\": \"test\"}}"
            ));
        }
    }
    Ok(input.into_iter().collect())
}

impl Input {
    fn check(self) -> Result<Request, String> {
        let filled = |s: Option<String>| s.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let source = match (filled(self.root), filled(self.start), self.port) {
            // A server that is started is what answers, whatever folder it serves; and a folder is
            // served on a port of its own, whatever port was named.
            (_, Some(start), Some(port)) if port > 0 => Source::Command { start, port },
            (_, Some(_), _) => return Err("start needs the port its server listens on".into()),
            (Some(root), None, _) => Source::Folder(root),
            (None, None, _) => {
                return Err(
                    "say where the pages come from: {\"root\": \"dist\"} for a folder of files a build wrote, \
                            or {\"start\": \"npm run dev\", \"port\": 3000} for a project with a server of its own; \
                            what runs in the background from another call is not there any more"
                        .into(),
                );
            }
        };
        let pages = distinct(self.pages.iter().map(page).collect::<Result<Vec<_>, _>>()?);
        if pages.is_empty() || pages.len() > MAX_PAGES {
            return Err(format!("give 1 to {MAX_PAGES} pages"));
        }
        let widths = distinct(self.widths.unwrap_or_else(|| USUAL_WIDTHS.to_vec()));
        if widths.is_empty() || widths.iter().any(|w| !WIDTHS.contains(w)) {
            return Err(format!("a width is {} to {} px", WIDTHS.start(), WIDTHS.end()));
        }
        let themes = distinct(self.themes.unwrap_or_else(|| vec![Theme::Light]));
        let count = pages.len() * widths.len() * themes.len();
        if count == 0 {
            return Err("give at least one theme".into());
        }
        if !self.actions.is_empty() && pages.len() > 1 {
            return Err("actions go with one page".into());
        }
        if self.actions.len() > MAX_ACTIONS {
            return Err(format!("at most {MAX_ACTIONS} actions"));
        }
        let actions = self.actions.into_iter().enumerate().map(|(i, a)| match a.action(i + 1)? {
            Action::Captcha(_) => Err(format!("action {}: look has no captcha action", i + 1)),
            action => Ok(action),
        });
        let actions = actions.collect::<Result<Vec<_>, String>>()?;
        let mut views = Vec::with_capacity(count);
        for path in &pages {
            for &width in &widths {
                views.extend(themes.iter().map(|&theme| View { path: path.clone(), width, theme }));
            }
        }
        let left = views.split_off(views.len().min(MAX_PICTURES));
        Ok(Request {
            build: filled(self.build),
            source,
            views,
            left,
            full_page: self.full_page.unwrap_or(true),
            cookies: cookies(self.cookies)?,
            actions,
            wait_for: filled(self.wait_for),
        })
    }
}

#[async_trait]
impl Tool for LookTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "look".to_owned(),
            description: "See the pages you build: their pictures, with a list of what is measurably wrong. Use it \
                          after every change people will see, fix what you find and look again. The pages come from \
                          `root`, a folder of static files, or from `start`, the command of the project's own \
                          server, with its `port`; `build` runs first. Install the packages before. Example: {\"build\": \"npm run build\", \"root\": \"dist\", \"pages\": [\"/\", \"/pricing\"]}"
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "build": {"type": "string"},
                    "root": {"type": "string"},
                    "start": {"type": "string"},
                    "port": {"type": "integer"},
                    "pages": {"type": "array", "items": {"type": "string"}},
                    "widths": {
                        "type": "array", "items": {"type": "integer"},
                        "description": "Default [375, 1440]"
                    },
                    "themes": {"type": "array", "items": {"type": "string", "enum": ["light", "dark"]}},
                    "actions": {
                        "type": "array", "items": {"type": "object"},
                        "description": "Before the picture, on a single page: {\"click\": \"#menu\"}, {\"type\": \"#email\", \"text\": \"x\"}, {\"hover\": \".buy\"}, {\"key\": \"Tab\"}"
                    },
                    "cookies": {"type": "object", "description": "Name to value, for pages behind a sign-in"},
                    "wait_for": {"type": "string", "description": "CSS selector"},
                    "full_page": {"type": "boolean"},
                    "help": {"type": "boolean", "description": "Only explain all options"}
                },
                "required": ["pages"]
            }),
        }
    }

    async fn run(&self, mut input: Value, ctx: &ToolCtx) -> ToolOutput {
        if asks_help(&mut input) {
            return ToolOutput::ok(HELP.replace("{ACTIONS}", ACTIONS));
        }
        let request = match parse::<Input>(input).and_then(|input| input.check().map_err(ToolError::Input)) {
            Ok(request) => request,
            Err(e) => return ToolOutput::from(or_help(e, "look")),
        };
        // The browser runs without its own sandbox (see `browse`): only a container may hold it.
        if ctx.shell_host.is_none() {
            return ToolOutput::error(
                "look runs only in an agent's sandbox, and this call has none: test the pages without seeing them. \
                 (The owner turns sandboxes on with [sandbox] enabled = true.)",
            );
        }
        look(&self.web, request, ctx).await.unwrap_or_else(ToolOutput::from)
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["sandbox"]
    }
}

async fn look(web: &Web, request: Request, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
    let started = Instant::now();
    let deadline = started + CALL;
    let cwd = ctx.guard.resolve(&ctx.cwd, ".")?;
    if let Some(build) = &request.build {
        let reserve = ctx.limits.max_bytes.saturating_sub(BUILD_OUTPUT.min(ctx.limits.usual()));
        let ran = run_script(build, &cwd, BUILD.as_secs(), ctx, reserve).await?;
        if ran.failed || ran.exit_code != Some(0) {
            return Ok(build_failed(&ran, hints::after(&ran.output, ran.exit_code, &cwd).await));
        }
    }
    let mark = format!("andaime-look-{}", curl::nonce());
    let (dir, server) = match &request.source {
        Source::Folder(root) => {
            let dir = ctx.guard.resolve(&cwd, root)?;
            let there = dir.clone();
            if !blocking(move || Ok(there.is_dir())).await? {
                let after = if request.build.is_some() { ", even after the build" } else { "" };
                return Err(ToolError::Input(format!(
                    "root: `{root}` is not a folder in your working directory{after}. Name the folder the build writes, \
                     and give the build as `build` if it has not run yet. A project that answers with a server of its \
                     own writes no such folder: give the server's command as `start`, with its `port`"
                )));
            }
            (dir, Server::of_folder(&mark))
        }
        Source::Command { start, port } => (cwd.clone(), Server::of_command(start, *port, &mark)),
    };
    let left = deadline.saturating_duration_since(Instant::now());
    let show = async |origin| {
        // Other calls of the worker may hold its browsers: this one's time runs meanwhile.
        let Ok(_browser) = tokio::time::timeout_at(deadline - CLOSING * 2, web.browser()).await else {
            return Err(Failure::Time);
        };
        let until = (Instant::now() + SHOW).min(deadline - CLOSING);
        let visit = Visit {
            origin,
            views: request.views.clone(),
            cookies: request.cookies.clone(),
            wait_for: request.wait_for.clone(),
            actions: request.actions.clone(),
            full_page: request.full_page,
            load_timeout: LOAD,
            deadline: until,
        };
        let budget = until.saturating_duration_since(Instant::now()) + CLOSING;
        browser::run(Reach::Own, budget, ctx, |cdp| driver::look(cdp, &visit)).await
    };
    let out = match server::serve(&server, &dir, left, ctx, show).await? {
        Err(down) => {
            let hint = match &down {
                Down::Exited { code, said } => hints::after(said, Some(*code), &cwd).await,
                _ => None,
            };
            return Ok(no_server(&request.source, down, hint));
        }
        Ok(Served { seen: Ok(report), said, stopped }) => {
            let server = report::Server { said, stopped, own: matches!(request.source, Source::Command { .. }) };
            report::output((&request.views, &request.left), &report, &server, (started.elapsed(), ctx.limits.usual()))
        }
        Ok(Served { seen: Err(failure), said, .. }) => no_picture(failure, &said),
    };
    Ok(out)
}

/// `text` with what the tool knows about the failure.
fn hinted(text: String, hint: Option<String>) -> String {
    match hint {
        Some(hint) => text + "\n\n" + &hint,
        None => text,
    }
}

fn build_failed(ran: &ScriptRun, hint: Option<String>) -> ToolOutput {
    let output = ran.output.trim_end();
    let rest = if ran.truncated { "[To see all of its output, run the build with `shell`.]\n" } else { "" };
    let text = format!(
        "The build failed, so nothing was shown. Fix it, then look again.\n\n{output}\n{rest}{}",
        ran.status_line(BUILD.as_secs())
    );
    let text = hinted(text, hint);
    ToolOutput::error(text)
        .with_metadata(json!({"stopped": "build", "exit_code": ran.exit_code, "timed_out": ran.timed_out}))
        .truncated(ran.truncated)
}

fn no_server(source: &Source, down: Down, hint: Option<String>) -> ToolOutput {
    let printed = |said: &str| {
        if said.is_empty() {
            "It printed nothing.".to_owned()
        } else {
            format!("The end of what it printed:\n\n{said}")
        }
    };
    let what = match source {
        Source::Folder(root) => format!("the folder {root}"),
        Source::Command { start, port } => format!("`{start}` (port {port})"),
    };
    let text = match down {
        Down::Exited { code, said } => {
            format!("Nothing was shown: {what} stopped with exit code {code} before it answered. {}", printed(&said))
        }
        Down::Silent { within, said } => format!(
            "Nothing was shown: {what} did not answer within {} s. Check that it listens on that port, on localhost. {}",
            within.as_secs(),
            printed(&said)
        ),
        Down::Host(why) => format!("Nothing was shown: {why}."),
        Down::Cancelled => return ToolOutput::from(ToolError::Cancelled),
    };
    ToolOutput::error(hinted(text, hint)).with_metadata(json!({"stopped": "server"}))
}

fn no_picture(failure: Failure, said: &str) -> ToolOutput {
    let text = match failure {
        Failure::Stop(super::Stop::Cancelled) => return ToolOutput::from(ToolError::Cancelled),
        Failure::Stop(stop) => format!("Nothing was shown: {}.", stop.message().trim_end_matches('.')),
        Failure::Time => "Nothing was shown: there was no time left for the browser. Look at fewer pages, or run the \
                          build with `shell` before this call."
            .to_owned(),
        Failure::Missing => {
            "This sandbox image has no Chromium, so look cannot run here: test the pages without seeing \
                             them. (The owner names another image, or none for the worker to build its own.)"
                .to_owned()
        }
        Failure::Browser { error, ended } => {
            let said = if said.is_empty() { String::new() } else { format!("\n\nThe server printed:\n\n{said}") };
            format!("Nothing was shown: {error}. {ended}{said}")
        }
    };
    ToolOutput::error(text).with_metadata(json!({"stopped": "browser"}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{ctx_in, run_err};

    fn check(input: Value) -> Result<Request, String> {
        serde_json::from_value::<Input>(input).map_err(|e| e.to_string())?.check()
    }

    #[test]
    fn a_call_names_a_source_and_pages_and_gets_a_phone_and_a_desktop() {
        let r = check(json!({"build": " npm run build ", "root": "dist", "pages": ["/", "/pricing", "/"]})).unwrap();
        assert_eq!((r.build.as_deref(), &r.source), (Some("npm run build"), &Source::Folder("dist".into())));
        let views: Vec<String> = r.views.iter().map(ToString::to_string).collect();
        let light =
            ["/ at 375 px, light", "/ at 1440 px, light", "/pricing at 375 px, light", "/pricing at 1440 px, light"];
        assert_eq!(views, light);
        assert!(r.full_page && r.actions.is_empty() && r.wait_for.is_none() && r.cookies.is_empty());

        let r = check(json!({"start": "npm run dev", "port": 5173, "pages": ["/a?b=1"], "widths": [800],
            "themes": ["dark", "light"], "full_page": false, "wait_for": "#app h1", "cookies": {"session": "a=b"},
            "actions": [{"click": "#menu"}, {"key": "Tab"}]}))
        .unwrap();
        assert_eq!(r.source, Source::Command { start: "npm run dev".into(), port: 5173 });
        assert_eq!((r.views.len(), r.actions.len(), r.full_page), (2, 2, false));
        assert_eq!(r.views[0].theme, Theme::Dark);
        assert_eq!(r.cookies, [("session".to_owned(), "a=b".to_owned())]);
    }

    #[test]
    fn what_cannot_be_shown_is_refused_with_what_to_do() {
        for (input, why) in [
            (json!({"pages": ["/"]}), "say where the pages come from"),
            (json!({"root": "dist", "start": "x", "pages": ["/"]}), "needs the port"),
            (json!({"start": "x", "pages": ["/"]}), "needs the port"),
            (json!({"root": "dist", "pages": []}), "1 to 50 pages"),
            (json!({"root": "dist", "pages": ["http://localhost:3000/"]}), "such as /pricing"),
            (json!({"root": "dist", "pages": ["//elsewhere.example/"]}), "such as /pricing"),
            (json!({"root": "dist", "pages": ["/"], "widths": [100]}), "320 to 2560"),
            (json!({"root": "dist", "pages": ["/"], "cookies": {"a=b": "c"}}), "`a=b` is not a cookie"),
            (json!({"root": "dist", "pages": ["/"], "cookies": {"a": "b; Path=/"}}), "`a` is not a cookie"),
            (json!({"root": "dist", "pages": ["/"], "themes": ["sepia"]}), "unknown variant"),
            (json!({"root": "dist", "pages": ["/"], "themes": []}), "one theme"),
            (json!({"root": "dist", "pages": ["/a", "/b"], "actions": [{"click": "a"}]}), "one page"),
            (json!({"root": "dist", "pages": ["/"], "actions": [{"captcha": "auto"}]}), "no captcha"),
            (json!({"root": "dist", "pages": ["/"], "actions": [{"click": "a", "hover": "b"}]}), "action 1"),
            (json!({"root": "dist", "pages": ["/"], "page": "/"}), "unknown field"),
        ] {
            let e = check(input.clone()).unwrap_err();
            assert!(e.contains(why), "{input}: {e}");
        }
    }

    /// Each used to be an error, a hundred times a night: the agent then asked for the same in
    /// another form.
    #[test]
    fn a_call_that_asks_for_too_much_shows_what_fits_and_names_the_rest() {
        let r = check(json!({"root": "dist", "pages": ["/a", "/b", "/c"], "themes": ["light", "dark"]})).unwrap();
        assert_eq!((r.views.len(), r.left.len()), (MAX_PICTURES, 4));
        assert!(r.left.iter().all(|v| v.path == "/c"), "whole pages first: {:?}", r.left);

        let r = check(json!({"root": "dist", "pages": [
            {"path": "/a", "viewport": "desktop"}, {"url": "/a", "viewport": "phone"}, "{\n \"path\": \"/b\"\n}",
        ]}))
        .unwrap();
        let paths = distinct(r.views.iter().map(|v| v.path.as_str()));
        assert_eq!((paths, r.views.len()), (vec!["/a", "/b"], 4), "each on a phone and a desktop");

        let both = json!({"root": "out", "start": "node server.js", "port": 3000, "pages": ["/"]});
        assert_eq!(check(both).unwrap().source, Source::Command { start: "node server.js".into(), port: 3000 });
        let r = check(json!({"root": "out", "port": 3000, "pages": ["/"]})).unwrap();
        assert_eq!((r.source, r.left.len()), (Source::Folder("out".into()), 0));
    }

    /// The schema names only the options most calls need, so this has to hold all of them.
    #[tokio::test]
    async fn every_option_is_explained_on_request() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let help = crate::testutil::run_ok("look", json!({"help": true}), &ctx).await.content;
        let spec = LookTool::new(Arc::new(Web::new(super::super::WebSettings::default()))).spec();
        for option in spec.parameters["properties"].as_object().unwrap().keys().filter(|name| *name != "help") {
            assert!(help.contains(&format!("{option}:")) || help.contains(&format!("{option} and")), "{option}");
        }
        for action in ["click", "click_ax", "type", "hover", "check", "select", "key", "scroll", "wait_ms", "wait_for"]
        {
            assert!(help.contains(&format!("{{\"{action}\": ")), "{action}");
        }
        let limits = [WIDTHS.start().to_string(), WIDTHS.end().to_string(), format!("at most {MAX_PAGES}")];
        assert!(limits.iter().all(|l| help.contains(l)) && help.contains(&format!("{MAX_PICTURES} pictures")));
        assert!(help.len() < 4000 && !help.contains("{ACTIONS}") && !help.contains("captcha"), "{}", help.len());
        let msg = run_err("look", json!({"root": "dist", "pages": ["/"], "actions": [{"press": "a"}]}), &ctx).await;
        assert!(msg.contains("`press`, expected one of `click`") && msg.contains("look with only"), "{msg}");
    }

    #[tokio::test]
    async fn without_a_sandbox_there_is_no_browser() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let msg = run_err("look", json!({"root": ".", "pages": ["/"]}), &ctx).await;
        assert!(msg.contains("only in an agent's sandbox"), "{msg}");
    }

    #[test]
    fn a_server_that_is_not_there_is_told_with_its_last_words() {
        let source = Source::Command { start: "npm start".into(), port: 3000 };
        let down = Down::Exited { code: 1, said: "Missing script: \"start\"".into() };
        let out = no_server(&source, down, Some("Run `npm ci` first.".into()));
        assert!(out.is_error && out.metadata.get("looked").is_none());
        assert!(out.content.ends_with("\n\nRun `npm ci` first."), "{}", out.content);
        assert!(out.content.contains("exit code 1") && out.content.contains("Missing script"), "{}", out.content);
        let out = no_server(&source, Down::Silent { within: server::QUIET, said: String::new() }, None);
        assert!(out.content.contains("within 90 s") && out.content.contains("printed nothing"), "{}", out.content);
    }

    #[test]
    fn the_calls_own_limits_end_it_before_the_controller_does() {
        assert!(BUILD + server::QUIET + CLOSING * 2 < CALL && CALL < Duration::from_secs(420));
    }
}
