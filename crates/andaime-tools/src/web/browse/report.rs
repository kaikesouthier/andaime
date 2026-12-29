//! The answer of a call: the page as text, with what the browser had to say about it.

use crate::ToolCtx;
use crate::beneath::Target;
use crate::error::{ToolError, blocking};
use crate::web::part::Part;
use andaime_core::{Picture, ToolOutput};
use andaime_web::block::{self, Block};
use andaime_web::browse::{self as driver, Outcome, Plan};
use andaime_web::{content, render};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::time::Instant;
use url::Url;

/// Where screenshots go, in the agent's folder (never in a task's checkout).
const SCREENSHOTS: &str = "screenshots";
/// The most bytes the accessibility tree section adds to a result.
pub(super) const MAX_AX_TEXT: usize = 6 * 1024;
/// The most bytes the console errors and failed requests section adds to a result.
pub(super) const MAX_REPORT_TEXT: usize = 3 * 1024;
/// The least of a page's text shown beside those two, in bytes: with it all three fit in what a
/// call usually returns.
const LEAST_PAGE_TEXT: usize = 2_700;

/// Unique screenshot names within the process.
static SHOT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The output for what the browser ended on.
pub(super) async fn respond(
    plan: &Plan,
    part: &Part,
    mut outcome: Outcome,
    ctx: &ToolCtx,
    started: Instant,
) -> ToolOutput {
    let mut answer = Answer::of(plan, &outcome, started);
    if let Some(why) = &outcome.refused
        && (outcome.url.is_empty() || outcome.url == "about:blank" || outcome.url.starts_with("chrome-error:"))
    {
        return answer.not_opened(why);
    }
    if let Some(c) = &outcome.captcha {
        answer.set("captcha", c.clone());
    }
    let solved = outcome.captcha.as_ref().is_some_and(|c| c.get("state").and_then(Value::as_str) == Some("passed"));
    if let Some(b) = block::detect(answer.status, &outcome.headers, &outcome.html, &outcome.title)
        && !solved
    {
        return answer.blocked(&b, &outcome);
    }
    let mut page = page_of(&outcome, &answer.base());
    let mut notes: Vec<String> = page.note.take().into_iter().collect();
    if let Some(why) = &outcome.refused {
        notes.push(format!("a later page was not opened: {why}"));
    }
    let mut header = answer.header();
    if let Some(shot) = outcome.screenshot.take() {
        match answer.keep_screenshot(shot, ctx).await {
            Ok(shown) => header.push(("Screenshot", shown)),
            Err(e) => notes.push(format!("the screenshot could not be saved: {e}")),
        }
    }
    let picture = outcome.picture.take().map(|jpeg| Picture::new(answer.url.clone(), "image/jpeg", jpeg));
    if !outcome.notes.is_empty() {
        header.push(("Done", outcome.notes.join("; ")));
    }
    page.note = (!notes.is_empty()).then(|| notes.join("; "));
    let from = start_of(part, &page.text, &mut header);
    let composed = content::compose(&header, &page, from, answer.room(part.most(&ctx.limits)));
    answer.page(composed, solved, picture)
}

/// The rendered page, as a reader sees it.
fn page_of(outcome: &Outcome, base: &Url) -> content::Page {
    let mut rendered = render::render_html(&outcome.html, base);
    if rendered.title.is_empty() {
        rendered.title.clone_from(&outcome.title);
    }
    content::from_rendered(rendered, false)
}

/// The character of `text` the asked `part` starts at. A wrong `find` or `offset` does not cost what was
/// done on the page: it is said beside its start.
fn start_of(part: &Part, text: &str, header: &mut Vec<content::HeaderLine>) -> usize {
    match part.start(text) {
        Ok((from, found)) => {
            header.extend(found.map(|found| ("Found", found)));
            from
        }
        Err(why) => {
            header.push(("Found", format!("nothing: {why}")));
            0
        }
    }
}

/// What every answer of a call has, whatever became of the page.
struct Answer<'a> {
    plan: &'a Plan,
    /// Where the browser ended.
    url: String,
    status: u16,
    metadata: Value,
    /// The accessibility tree, and what the page complained about; empty without any.
    ax: String,
    report: String,
}

impl<'a> Answer<'a> {
    fn of(plan: &'a Plan, outcome: &Outcome, started: Instant) -> Self {
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let url = if outcome.url.is_empty() { plan.url.to_string() } else { outcome.url.clone() };
        let metadata = json!({
            "url": url,
            "status": outcome.status,
            "browser": outcome.browser,
            "duration_ms": duration_ms,
            "ax_nodes": outcome.ax.len(),
            "ax_truncated": outcome.ax_truncated,
            "console_errors": outcome.console_error_count,
            "failed_requests": outcome.failed_request_count,
        });
        Self {
            plan,
            url,
            status: outcome.status.unwrap_or(200),
            metadata,
            ax: ax_report(outcome),
            report: page_report(outcome),
        }
    }

    fn set(&mut self, key: &str, value: Value) {
        if let Some(m) = self.metadata.as_object_mut() {
            m.insert(key.to_owned(), value);
        }
    }

    /// The first page was refused, for the reason `why`.
    fn not_opened(mut self, why: &str) -> ToolOutput {
        self.set("stopped", json!("refused"));
        let mut message = format!("Could not open {}: {why}.", self.plan.url);
        self.append_sections(&mut message);
        ToolOutput::error(message).with_metadata(self.metadata)
    }

    /// The site let nobody in.
    fn blocked(mut self, block: &Block, outcome: &Outcome) -> ToolOutput {
        self.set("blocked", json!(block.kind()));
        let mut message = match outcome.captcha.as_ref().and_then(captcha_advice) {
            Some(what) => block.message_captcha(&self.url, self.status, what),
            None => block.message(&self.url, self.status),
        };
        if !outcome.notes.is_empty() {
            message.push_str(&format!("\n\nThe browser reported: {}.", outcome.notes.join("; ")));
        }
        self.append_sections(&mut message);
        ToolOutput::error(message).with_metadata(self.metadata)
    }

    /// What the page's own links start from.
    fn base(&self) -> Url {
        Url::parse(&self.url).unwrap_or_else(|_| self.plan.url.clone())
    }

    /// The first lines of a page's answer: where it is, and what is unusual about that.
    fn header(&self) -> Vec<content::HeaderLine> {
        let mut header: Vec<content::HeaderLine> = vec![("URL", self.url.clone())];
        if self.url != self.plan.url.as_str() {
            header.push(("Opened", self.plan.url.to_string()));
        }
        if !(200..300).contains(&self.status) {
            header.push(("Status", format!("HTTP {}", self.status)));
        }
        header
    }

    /// Saves the screenshot `shot`. Returns its path as the agent sees it.
    async fn keep_screenshot(&mut self, shot: Vec<u8>, ctx: &ToolCtx) -> Result<String, String> {
        let bytes = shot.len();
        let (shown, path) = save_screenshot(shot, ctx).await?;
        self.set("screenshot", json!(path));
        self.set("screenshot_path", json!(shown));
        self.set("screenshot_bytes", json!(bytes));
        self.set("screenshot_mime", json!("image/png"));
        Ok(shown)
    }

    /// How many of the `most` bytes of an answer are the page's.
    fn room(&self, most: usize) -> usize {
        most.saturating_sub(self.ax.len() + self.report.len()).max(LEAST_PAGE_TEXT)
    }

    /// The answer with the page in it. One whose status is an error is one, unless its captcha was `solved`.
    fn page(mut self, composed: content::Composed, solved: bool, picture: Option<Picture>) -> ToolOutput {
        let content::Composed { mut text, part, cut } = composed;
        self.set("cut", json!(cut));
        self.append_sections(&mut text);
        if let Some(part) = part {
            text.push('\n');
            text.push_str(&part);
        }
        let images = picture.into_iter().collect();
        if self.status >= 400 && !solved {
            let text = format!("{} answered HTTP {}.\n\n{text}", self.url, self.status);
            return ToolOutput::error(text).with_metadata(self.metadata).with_images(images);
        }
        ToolOutput::ok(text).with_metadata(self.metadata).truncated(cut).with_images(images)
    }

    /// Appends the accessibility snapshot and page-error sections, when there are any.
    fn append_sections(&self, text: &mut String) {
        for section in [&self.ax, &self.report] {
            if !section.is_empty() {
                text.push_str("\n\n");
                text.push_str(section);
            }
        }
    }
}

/// What to do about the captcha `c` that did not let the browser in; `None` when its kind is not known.
fn captcha_advice(c: &Value) -> Option<&'static str> {
    let kind = c.get("kind").and_then(Value::as_str)?;
    let state = c.get("state").and_then(Value::as_str).unwrap_or("waiting");
    Some(if matches!(kind, "cloudflare_challenge" | "hcaptcha") {
        "The captcha's free attempt is all there is for it; use another source."
    } else if state == "challenge" {
        "The captcha showed a challenge (images or a puzzle). Try {\"captcha\": \"solve\"} when a solving service is set up on the worker."
    } else {
        "The captcha did not pass. Try {\"captcha\": \"solve\"} when a solving service is set up on the worker, or use another source."
    })
}

/// The accessibility tree as compact lines: `e3 button "Sign in"`, with value and state.
pub(super) fn ax_report(outcome: &driver::Outcome) -> String {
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
pub(super) fn page_report(outcome: &driver::Outcome) -> String {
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
