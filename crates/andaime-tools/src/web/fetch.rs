//! `web_fetch`: one URL, as readable text.

use super::curl::Failure;
use super::part::{self, Part};
use super::{Stop, Web, curl};
use crate::error::ToolError;
use crate::input::parse;
use crate::{OutputLimits, Tool, ToolCtx};
use andaime_core::{ToolOutput, ToolSpec};
use andaime_web::content::{self, Composed, HeaderLine, Kind};
use andaime_web::{block, urls};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::time::Instant;
use url::Url;

/// Redirects followed at most.
const MAX_REDIRECTS: usize = 5;
/// Data of more than this many answers is not read answer by answer.
const MANY_PARTS: usize = 3;
/// What is said below a part of such data. Seen: an agent that read 30 KB of a list of 460 KB and
/// called the rest unknown.
const IN_A_FILE: &str = "\n[This is long data, and most of it is not here. To have all of it, save it from the shell with \
                         `curl -sSL -o /tmp/<name>` and its URL, then take what you need with `grep` or a script.]\n";
/// The most of an error page's text shown.
const ERROR_PAGE_TEXT: usize = 2048;
/// The most of a body looked through for a bot check's marks.
const BLOCK_SCAN: usize = 256 * 1024;

pub(crate) struct WebFetchTool {
    web: Arc<Web>,
}

impl WebFetchTool {
    pub(crate) fn new(web: Arc<Web>) -> Self {
        Self { web }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    url: String,
    #[serde(default)]
    find: Option<String>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for WebFetchTool {
    fn spec(&self) -> ToolSpec {
        let mut properties = json!({"url": {"type": "string"}});
        part::describe(&mut properties);
        ToolSpec {
            name: "web_fetch".to_owned(),
            description: "Read a web page as text, followed by its links. It comes in parts of 12,000 characters: \
                          `find` goes to where words stand, `offset` goes on after the last part. It runs no \
                          JavaScript and reads no PDFs. When a site blocks access, use another source instead of \
                          trying again."
                .to_owned(),
            parameters: json!({"type": "object", "properties": properties, "required": ["url"]}),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        match parse::<Input>(input) {
            Ok(Input { url, find, offset, limit }) => fetch(&self.web, &url, &Part { find, offset, limit }, ctx).await,
            Err(e) => ToolOutput::from(e),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["network"]
    }
}

/// The error output for `stop`, with its kind in the metadata.
pub(super) fn stopped(stop: &Stop, url: &str) -> ToolOutput {
    ToolOutput::error(format!("Could not read {url}: {}.", stop.message().trim_end_matches('.')))
        .with_metadata(json!({"url": url, "stopped": stop.kind()}))
}

async fn fetch(web: &Web, raw: &str, part: &Part, ctx: &ToolCtx) -> ToolOutput {
    let started = Instant::now();
    let first = match web.url(raw) {
        Ok(url) => url,
        Err(stop) => return ToolOutput::from(ToolError::Input(stop.message())),
    };
    let mut url = first.clone();
    let mut hops: Vec<String> = Vec::new();
    let got = loop {
        let got = {
            let _turn = match web.admit(&url).await {
                Ok(turn) => turn,
                Err(stop) => return stopped(&stop, url.as_str()),
            };
            let _flight = web.in_flight().await;
            // A sticky proxy exit can die mid-session (CONNECT 502 / connection cut): try a
            // few fresh session tokens for the same call before giving up the page.
            let mut attempt = 0_u8;
            loop {
                let attempt_ctx;
                let ctx = if attempt > 0 {
                    attempt_ctx = match &ctx.web_proxy {
                        Some(proxy) => ToolCtx { web_proxy: Some(fresh_proxy(proxy, attempt)), ..ctx.clone() },
                        None => ctx.clone(),
                    };
                    &attempt_ctx
                } else {
                    ctx
                };
                match web.curl(&url, curl::MAX_BODY, ctx).await {
                    Ok(got) => break got,
                    Err(Stop::Net(Failure::Unreachable(_) | Failure::Other(_)))
                        if ctx.web_proxy.is_some() && attempt < 3 =>
                    {
                        attempt += 1;
                    }
                    Err(stop) => return stopped(&stop, url.as_str()),
                }
            }
        };
        let status = got.report.status;
        let location = got.report.header("location").filter(|_| (300..400).contains(&status));
        let Some(location) = location else { break got };
        let Ok(next) = url.join(location.trim()) else {
            return ToolOutput::error(format!("{url} redirects to `{location}`, which is not a valid URL."));
        };
        if hops.len() >= MAX_REDIRECTS {
            return ToolOutput::error(format!("{first} redirected more than {MAX_REDIRECTS} times; stopped at {url}."));
        }
        hops.push(url.to_string());
        url = next;
    };
    page((&url, &first), &hops, &got, (part, part.most(&ctx.limits)), started)
}

/// A page somebody else fetched.
#[derive(Clone, Debug)]
pub struct Fetched {
    pub status: u16,
    /// Names lowercase.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// `web_fetch` where `get` fetches the pages instead of a worker: the same input, redirects followed as there,
/// and the same answer. `get` says itself what is answered in place of a page it does not have.
pub async fn read_page<F>(input: Value, limits: &OutputLimits, get: impl Fn(Url) -> F) -> ToolOutput
where
    F: Future<Output = Result<Fetched, ToolOutput>>,
{
    let started = Instant::now();
    let Input { url, find, offset, limit } = match parse::<Input>(input) {
        Ok(input) => input,
        Err(e) => return ToolOutput::from(e),
    };
    let part = Part { find, offset, limit };
    // Whether an address may be read is for `get` to say.
    let first = match urls::check(&url, true) {
        Ok(url) => url,
        Err(e) => return ToolOutput::from(ToolError::Input(e.to_string())),
    };
    let (mut url, mut hops) = (first.clone(), Vec::new());
    loop {
        let Fetched { status, headers, body } = match get(url.clone()).await {
            Ok(fetched) => fetched,
            Err(answer) => return answer,
        };
        let report = curl::Report { status, headers, ..curl::Report::default() };
        let location = report.header("location").filter(|_| (300..400).contains(&status));
        let Some(location) = location else {
            let got = super::Got { report, body };
            return page((&url, &first), &hops, &got, (&part, part.most(limits)), started);
        };
        let Ok(next) = url.join(location.trim()) else {
            return ToolOutput::error(format!("{url} redirects to `{location}`, which is not a valid URL."));
        };
        if hops.len() >= MAX_REDIRECTS {
            return ToolOutput::error(format!("{first} redirected more than {MAX_REDIRECTS} times; stopped at {url}."));
        }
        hops.push(url.to_string());
        url = next;
    }
}

/// A new sticky-session token for the same proxy URL, for retrying a dead exit. The provider's
/// session token in the URL (`...-sid-<token>-ttl-...`) is replaced by a fresh `an` + 16 hex;
/// a URL without that shape is used as it is.
fn fresh_proxy(url: &str, salt: u8) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let Some(i) = url.find("-sid-") else { return url.to_owned() };
    let Some(rest) = url.get(i + 5..) else { return url.to_owned() };
    let Some(j) = rest.find("-ttl-") else { return url.to_owned() };
    let (Some(head), Some(tail)) = (url.get(..i), rest.get(j..)) else { return url.to_owned() };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let x = nanos ^ (u64::from(std::process::id()) << 32) ^ (u64::from(salt) << 8) ^ seq;
    let token = format!("an{x:016x}");
    format!("{head}-sid-{token}{tail}")
}

/// The output for the response `got` to `url`, which was `first` asked for: `part` of the page, in
/// at most `most` bytes.
fn page(
    (url, first): (&Url, &Url),
    hops: &[String],
    got: &super::Got,
    (part, most): (&Part, usize),
    started: Instant,
) -> ToolOutput {
    let report = &got.report;
    let status = report.status;
    let host = url.host_str().unwrap_or_default();
    match report.header("x-andaime-egress") {
        Some("blocked") => return stopped(&Stop::Net(curl::Failure::Egress(host.to_owned())), url.as_str()),
        Some(_) if status >= 500 => {
            let why = format!("the egress proxy could not reach {host} (HTTP {status})");
            return stopped(&Stop::Net(curl::Failure::Unreachable(why)), url.as_str());
        }
        _ => {}
    }
    let content_type = report.header("content-type");
    let page = content::read(&got.body, content_type, url);
    let scan = String::from_utf8_lossy(got.body.get(..got.body.len().min(BLOCK_SCAN)).unwrap_or_default());
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut metadata = json!({
        "url": url.as_str(),
        "status": status,
        "content_type": content::media_type(content_type),
        "bytes": got.body.len(),
        "redirects": hops,
        "duration_ms": duration_ms,
    });
    if let Some(b) = block::detect(status, &report.headers, &scan, &page.title) {
        if let Some(m) = metadata.as_object_mut() {
            m.insert("blocked".to_owned(), json!(b.kind()));
        }
        return ToolOutput::error(b.message(url.as_str(), status)).with_metadata(metadata);
    }
    let mut header: Vec<HeaderLine> = vec![("URL", url.to_string())];
    if url != first {
        header.push(("Redirected from", first.to_string()));
    }
    if !(200..300).contains(&status) {
        header.push(("Status", format!("HTTP {status}")));
    }
    if let Some(t) = content::media_type(content_type).filter(|_| page.kind != Kind::Html) {
        header.push(("Type", t));
    }
    let failed = status >= 400 || status == 0 || matches!(page.kind, Kind::Pdf | Kind::Binary(_));
    let (from, cap) = if failed {
        (0, ERROR_PAGE_TEXT + 1024)
    } else {
        let (from, found) = match part.start(&page.text) {
            Ok(start) => start,
            // The page is there and does not say it: an answer, and no fault of the call.
            Err(why) => return ToolOutput::ok(format!("{url} was read, but {why}.")).with_metadata(metadata),
        };
        header.extend(found.map(|found| ("Found", found)));
        (from, most)
    };
    let long = !failed && page.kind != Kind::Html && page.text.len() > MANY_PARTS * cap;
    let room = if long { cap.saturating_sub(IN_A_FILE.len()) } else { cap };
    let Composed { mut text, part, cut } = content::compose(&header, &page, from, room);
    if let Some(m) = metadata.as_object_mut() {
        m.insert("cut".to_owned(), json!(cut));
    }
    if failed {
        let lead = if status >= 400 || status == 0 {
            format!("{url} answered HTTP {status}; nothing useful was read.\n\n")
        } else {
            String::new()
        };
        let more = if cut { "\n[The rest of this page is left out.]" } else { "" };
        return ToolOutput::error(format!("{lead}{text}{more}")).with_metadata(metadata);
    }
    if page.kind == Kind::Html && page.text.trim().is_empty() {
        text.push_str(
            "\nIt may show its content only with JavaScript, which web_fetch does not run: use browse if you have \
             it, else another source.\n",
        );
    }
    if long && cut {
        text.push_str(IN_A_FILE);
    }
    if let Some(part) = part {
        text.push('\n');
        text.push_str(&part);
    }
    ToolOutput::ok(text).with_metadata(metadata).truncated(cut)
}
