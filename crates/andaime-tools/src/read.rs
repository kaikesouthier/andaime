//! `read`: a text file as numbered lines, streamed from disk so a large file costs only the lines
//! shown.

use crate::beneath::{Opened, Target};
use crate::error::{ToolError, blocking};
use crate::fsutil::{SNIFF_BYTES, looks_binary};
use crate::input::parse;
use crate::text::cut_line;
use crate::{PathGuard, Tool, ToolCtx};
use andaime_core::{ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read as _};
use std::path::Path;
use tokio_util::sync::CancellationToken;

/// After the last line shown, at most this much more of the file is scanned to count its lines.
const COUNT_SCAN_BYTES: u64 = 256 * 1024 * 1024;
/// Bytes of the output kept free for the closing note.
const NOTE_RESERVE: usize = 200;
/// Lines between two looks at the cancellation token.
const CANCEL_CHECK_LINES: usize = 4096;

pub(crate) struct ReadTool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(alias = "file_path", alias = "filePath")]
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for ReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".to_owned(),
            description: "Read a text file, or list a folder. Each line comes after its number and a tab, which are \
                          not in the file. You get up to 12,000 characters and the offset to go on from; with a \
                          `limit` of lines, up to 30,000."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "offset": {"type": "integer", "description": "First line, from 1"},
                    "limit": {"type": "integer"}
                },
                "required": ["path"]
            }),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        read(input, ctx).await.unwrap_or_else(ToolOutput::from)
    }

    fn read_only(&self) -> bool {
        true
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["fs"]
    }
}

async fn read(input: Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
    let input: Input = parse(input)?;
    if input.limit == Some(0) {
        return Err(ToolError::Input("limit must be at least 1".to_owned()));
    }
    let path = ctx.guard.resolve(&ctx.cwd, &input.path)?;
    tracing::debug!(path = %path.display(), "read");
    let request = Request {
        offset: input.offset.unwrap_or(1).max(1),
        limit: input.limit.unwrap_or(ctx.limits.read_lines).max(1),
        max_line_chars: ctx.limits.max_line_chars.max(1),
        budget: if input.limit.is_some() { ctx.limits.asked() } else { ctx.limits.usual() }
            .saturating_sub(NOTE_RESERVE),
    };
    let cancel = ctx.cancel.clone();
    let shown = input.path.clone();
    let guard = std::sync::Arc::clone(&ctx.guard);
    match blocking(move || read_file(&guard, &path, &shown, &request, &cancel)).await {
        // What a folder holds is what the next call would ask for.
        Err(ToolError::IsDir { path, .. }) => {
            let mut out = crate::list::list(json!({"path": path, "depth": 1}), ctx).await?;
            out.content = format!("{path} is a folder. It holds:\n{}", out.content);
            Ok(out)
        }
        read => read,
    }
}

/// What part of the file to show, and within what size.
struct Request {
    offset: usize,
    limit: usize,
    max_line_chars: usize,
    /// Bytes of numbered lines to return at most (one line is always shown).
    budget: usize,
}

fn read_file(
    guard: &PathGuard,
    path: &Path,
    shown: &str,
    request: &Request,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let failed = |e| ToolError::io("read", shown, e);
    let mut file = match Target::new(guard, path, false).and_then(|t| t.open()).map_err(failed)? {
        Opened::File(file, _) => file,
        Opened::Dir => {
            return Err(ToolError::IsDir { path: shown.to_owned(), hint: "use the list tool to see what it holds" });
        }
        Opened::Other => return Err(ToolError::NotFile(shown.to_owned())),
    };
    let mut head = Vec::with_capacity(SNIFF_BYTES);
    (&mut file).take(SNIFF_BYTES as u64).read_to_end(&mut head).map_err(|e| ToolError::io("read", shown, e))?;
    if looks_binary(&head) {
        return Err(ToolError::Binary(shown.to_owned()));
    }
    let reader = BufReader::with_capacity(64 * 1024, std::io::Cursor::new(head).chain(file));
    let page = select_lines(reader, request, cancel).map_err(|e| match e {
        PageError::Io(e) => ToolError::io("read", shown, e),
        PageError::Cancelled => ToolError::Cancelled,
    })?;
    if page.shown == 0 {
        return match page.total {
            Some(0) => Ok(ToolOutput::ok(format!("{shown} is empty.")).with_metadata(metadata(path, &page))),
            total => Err(ToolError::OffsetPastEnd { offset: request.offset, total: total.unwrap_or(0) }),
        };
    }
    let meta = metadata(path, &page);
    let mut content = page.text;
    if page.total.is_none_or(|total| total > page.last) {
        let of = page.total.map_or_else(|| "more".to_owned(), |t| t.to_string());
        let why = if page.budget_hit { "output limit reached; " } else { "" };
        let _ = write!(
            content,
            "\n[{why}showing lines {}-{} of {of}; continue with offset={}]\n",
            page.first,
            page.last,
            page.last + 1
        );
    }
    Ok(ToolOutput::ok(content).with_metadata(meta).truncated(page.budget_hit || page.cut_lines > 0))
}

fn metadata(path: &Path, page: &Page) -> Value {
    json!({
        "path": path.display().to_string(),
        "start_line": page.first,
        "end_line": page.last,
        "total_lines": page.total,
    })
}

/// The lines a read selected.
#[derive(Debug, Default)]
struct Page {
    /// Numbered lines.
    text: String,
    shown: usize,
    first: usize,
    last: usize,
    /// Lines in the file, `None` when it is too large to count.
    total: Option<usize>,
    /// Lines cut at the per-line limit.
    cut_lines: usize,
    /// Lines remain that would have been shown but for the size budget.
    budget_hit: bool,
}

#[derive(Debug)]
enum PageError {
    Io(std::io::Error),
    Cancelled,
}

impl From<std::io::Error> for PageError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Skips to `offset`, takes up to `limit` lines within the budget, then counts the rest.
fn select_lines(mut reader: impl BufRead, request: &Request, cancel: &CancellationToken) -> Result<Page, PageError> {
    let mut page = Page::default();
    let mut line_no = 0usize;
    while line_no + 1 < request.offset {
        if line_no.is_multiple_of(CANCEL_CHECK_LINES) && cancel.is_cancelled() {
            return Err(PageError::Cancelled);
        }
        if !skip_line(&mut reader)? {
            page.total = Some(line_no);
            return Ok(page);
        }
        line_no += 1;
    }
    // A character is at most 4 bytes, so this many bytes always hold `max_line_chars` of them.
    let line_cap = request.max_line_chars.saturating_mul(4);
    let mut raw = Vec::new();
    let mut at_end = false;
    while page.shown < request.limit {
        if line_no.is_multiple_of(CANCEL_CHECK_LINES) && cancel.is_cancelled() {
            return Err(PageError::Cancelled);
        }
        let Some(dropped) = read_line_capped(&mut reader, line_cap, &mut raw)? else {
            at_end = true;
            break;
        };
        line_no += 1;
        let decoded = String::from_utf8_lossy(&raw);
        let line = cut_line(&decoded, request.max_line_chars);
        let was_cut = dropped > 0 || line.len() != decoded.len();
        let entry = if dropped > 0 && line.len() == decoded.len() {
            format!("{line_no:>6}\t{line}... [line cut at {} characters]\n", request.max_line_chars)
        } else {
            format!("{line_no:>6}\t{line}\n")
        };
        if page.shown > 0 && page.text.len() + entry.len() > request.budget {
            page.budget_hit = true;
            break;
        }
        page.text.push_str(&entry);
        page.shown += 1;
        page.cut_lines += usize::from(was_cut);
        if page.first == 0 {
            page.first = line_no;
        }
        page.last = line_no;
    }
    page.total = if at_end { Some(line_no) } else { count_rest(&mut reader, cancel)?.map(|rest| line_no + rest) };
    Ok(page)
}

/// Reads one line, without its line break, into `buf`, keeping at most `cap` bytes. Returns
/// `None` at the end of the input, else how many bytes beyond `cap` were dropped.
fn read_line_capped(reader: &mut impl BufRead, cap: usize, buf: &mut Vec<u8>) -> std::io::Result<Option<usize>> {
    buf.clear();
    let mut dropped = 0usize;
    let mut any = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        any = true;
        let newline = available.iter().position(|&b| b == b'\n');
        let segment_len = newline.unwrap_or(available.len());
        let segment = available.get(..segment_len).unwrap_or_default();
        let room = cap.saturating_sub(buf.len());
        let (kept, rest) = segment.split_at_checked(room.min(segment.len())).unwrap_or((segment, &[]));
        buf.extend_from_slice(kept);
        dropped += rest.len();
        let consumed = newline.map_or(segment_len, |i| i + 1);
        reader.consume(consumed);
        if newline.is_some() {
            break;
        }
    }
    if !any {
        return Ok(None);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Ok(Some(dropped))
}

/// Skips one line; `false` at the end of the input.
fn skip_line(reader: &mut impl BufRead) -> std::io::Result<bool> {
    let mut any = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(any);
        }
        any = true;
        if let Some(i) = available.iter().position(|&b| b == b'\n') {
            reader.consume(i + 1);
            return Ok(true);
        }
        let n = available.len();
        reader.consume(n);
    }
}

/// Counts the lines left, or `None` when more than [`COUNT_SCAN_BYTES`] remain.
fn count_rest(reader: &mut impl BufRead, cancel: &CancellationToken) -> Result<Option<usize>, PageError> {
    let mut lines = 0usize;
    let mut scanned = 0u64;
    let mut last = None;
    loop {
        if cancel.is_cancelled() {
            return Err(PageError::Cancelled);
        }
        if scanned > COUNT_SCAN_BYTES {
            return Ok(None);
        }
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        lines += available.iter().filter(|&&b| b == b'\n').count();
        last = available.last().copied();
        let n = available.len();
        scanned += n as u64;
        reader.consume(n);
    }
    Ok(Some(lines + usize::from(last.is_some_and(|b| b != b'\n'))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OutputLimits;
    use crate::testutil::{ctx_in, ctx_with, run_err, run_ok};

    fn numbered(lines: std::ops::RangeInclusive<usize>) -> String {
        lines.map(|i| format!("line {i}\n")).collect()
    }

    #[tokio::test]
    async fn lines_come_back_numbered_with_the_range_in_metadata() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "first\n\tsecond\r\nthird").unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok("read", json!({"path": "a.txt"}), &ctx).await;
        assert_eq!(out.content, "     1\tfirst\n     2\t\tsecond\n     3\tthird\n");
        assert!(!out.truncated);
        assert_eq!(out.metadata["start_line"], 1);
        assert_eq!(out.metadata["end_line"], 3);
        assert_eq!(out.metadata["total_lines"], 3);
    }

    #[tokio::test]
    async fn offset_and_limit_page_through_a_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), numbered(1..=10)).unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok("read", json!({"path": "f.txt", "offset": 4, "limit": 3}), &ctx).await;
        assert_eq!(
            out.content,
            "     4\tline 4\n     5\tline 5\n     6\tline 6\n\n[showing lines 4-6 of 10; continue with offset=7]\n"
        );
        assert!(!out.truncated, "paging is not truncation");
        let out = run_ok("read", json!({"path": "f.txt", "offset": 9}), &ctx).await;
        assert_eq!(out.content, "     9\tline 9\n    10\tline 10\n", "no note once the end is shown");
        let out = run_ok("read", json!({"path": "f.txt", "offset": 0, "limit": 1}), &ctx).await;
        assert!(out.content.starts_with("     1\tline 1\n"), "offset 0 reads from the start");
        let msg = run_err("read", json!({"path": "f.txt", "offset": 11}), &ctx).await;
        assert_eq!(msg, "offset 11 is past the end of the file, which has 10 lines");
        let msg = run_err("read", json!({"path": "f.txt", "limit": 0}), &ctx).await;
        assert!(msg.contains("limit must be at least 1"), "{msg}");
    }

    #[tokio::test]
    async fn the_default_limit_comes_from_the_context() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), numbered(1..=10)).unwrap();
        let ctx = ctx_with(dir.path(), OutputLimits { read_lines: 2, ..OutputLimits::default() });
        let out = run_ok("read", json!({"path": "f.txt"}), &ctx).await;
        assert!(out.content.ends_with("[showing lines 1-2 of 10; continue with offset=3]\n"), "{}", out.content);
    }

    #[tokio::test]
    async fn long_lines_are_cut_on_a_character_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let long = "日".repeat(50);
        std::fs::write(dir.path().join("f.txt"), format!("{long}\nshort\n")).unwrap();
        let ctx = ctx_with(dir.path(), OutputLimits { max_line_chars: 10, ..OutputLimits::default() });
        let out = run_ok("read", json!({"path": "f.txt"}), &ctx).await;
        let first = out.content.lines().next().unwrap();
        assert_eq!(first, format!("     1\t{}... [line cut at 10 characters]", "日".repeat(10)));
        assert!(out.content.contains("     2\tshort\n"));
        assert!(out.truncated);
        // A line far beyond the byte cap is cut while it is read.
        std::fs::write(dir.path().join("huge.txt"), "x".repeat(100_000)).unwrap();
        let out = run_ok("read", json!({"path": "huge.txt"}), &ctx).await;
        assert_eq!(out.content, format!("     1\t{}... [line cut at 10 characters]\n", "x".repeat(10)));
    }

    #[tokio::test]
    async fn output_is_capped_by_max_bytes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), numbered(1..=5000)).unwrap();
        let ctx = ctx_with(dir.path(), OutputLimits { max_bytes: 1000, ..OutputLimits::default() });
        let out = run_ok("read", json!({"path": "f.txt"}), &ctx).await;
        assert!(out.content.len() <= 1000, "{}", out.content.len());
        assert!(out.truncated);
        let last = out.metadata["end_line"].as_u64().unwrap();
        assert!(last > 10 && last < 5000);
        let note = format!("[output limit reached; showing lines 1-{last} of 5000; continue with offset={}]", last + 1);
        assert!(out.content.trim_end().ends_with(&note), "{}", out.content);
    }

    #[tokio::test]
    async fn binary_and_missing_files_are_refused_and_a_folder_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bin"), b"\x7fELF\0\0\x01").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let msg = run_err("read", json!({"path": "bin"}), &ctx).await;
        assert!(msg.contains("binary"), "{msg}");
        std::fs::write(dir.path().join("sub/a.txt"), "x").unwrap();
        let out = run_ok("read", json!({"path": "sub"}), &ctx).await;
        assert_eq!(out.content, "sub is a folder. It holds:\na.txt");
        assert_eq!(run_ok("read", json!({"filePath": "sub/a.txt"}), &ctx).await.metadata["end_line"], 1);
        let msg = run_err("read", json!({"path": "nope.txt"}), &ctx).await;
        assert_eq!(msg, "nope.txt does not exist");
    }

    #[tokio::test]
    async fn empty_files_and_forbidden_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("empty"), "").unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        std::fs::write(dir.path().join("data").join("key"), "secret").unwrap();
        let ctx = ctx_in(dir.path(), &["data"]);
        let out = run_ok("read", json!({"path": "empty"}), &ctx).await;
        assert_eq!(out.content, "empty is empty.");
        assert_eq!(out.metadata["total_lines"], 0);
        let msg = run_err("read", json!({"path": "data/key"}), &ctx).await;
        assert!(msg.contains("may not access"), "{msg}");
    }

    #[test]
    fn counting_stops_on_cancel() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let request = Request { offset: 1, limit: 1, max_line_chars: 100, budget: 1000 };
        let result = select_lines(std::io::Cursor::new(b"a\nb\n"), &request, &cancel);
        assert!(matches!(result, Err(PageError::Cancelled)));
    }

    #[test]
    fn line_reading_handles_line_ends_and_caps() {
        let mut reader = BufReader::with_capacity(4, std::io::Cursor::new(b"abcdefgh\r\nij\n\nk".to_vec()));
        let mut buf = Vec::new();
        assert_eq!(read_line_capped(&mut reader, 5, &mut buf).unwrap(), Some(4));
        assert_eq!(buf, b"abcde");
        assert_eq!(read_line_capped(&mut reader, 5, &mut buf).unwrap(), Some(0));
        assert_eq!(buf, b"ij");
        assert_eq!(read_line_capped(&mut reader, 5, &mut buf).unwrap(), Some(0));
        assert_eq!(buf, b"");
        assert_eq!(read_line_capped(&mut reader, 5, &mut buf).unwrap(), Some(0));
        assert_eq!(buf, b"k");
        assert_eq!(read_line_capped(&mut reader, 5, &mut buf).unwrap(), None);
    }
}
