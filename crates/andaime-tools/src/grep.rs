//! `grep`: search file contents with a regular expression, using ripgrep's libraries over the
//! shared `.gitignore`-aware walk.

use crate::beneath::{Opened, Target};
use crate::error::{ToolError, blocking};
use crate::fsutil::display_path;
use crate::input::parse;
use crate::text::{Lines, cut_line, plural};
use crate::walk::{self, Walk};
use crate::{OutputLimits, Tool, ToolCtx};
use andaime_core::glob::escape_names;
use andaime_core::{ToolOutput, ToolSpec};
use async_trait::async_trait;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkMatch};
use ignore::overrides::OverrideBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Matching lines are cut to this many characters (or the context's limit, if lower).
const MATCH_LINE_CHARS: usize = 500;
/// Most lines of context around each match.
const MAX_CONTEXT: usize = 10;
/// Bytes of the output kept free for the closing note.
const NOTE_RESERVE: usize = 200;

pub(crate) struct GrepTool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default, alias = "include")]
    glob: Option<String>,
    #[serde(default)]
    case_insensitive: Option<bool>,
    #[serde(default)]
    mode: Option<Mode>,
    #[serde(default)]
    context: Option<usize>,
    /// At most this many results. Models know it from other tools and pass it unasked.
    #[serde(default, alias = "head_limit", alias = "max_results")]
    limit: Option<usize>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Content,
    #[default]
    Files,
    Count,
}

#[async_trait]
impl Tool for GrepTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".to_owned(),
            description: "Search file contents with a regular expression (ripgrep's: escape `(` and `{` to find them \
                          as they are). You get the files that match; with `mode` content, the lines. Hidden, \
                          binary and git-ignored files are left out."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "path": {"type": "string"},
                    "glob": {"type": "string", "description": "Such as *.rs or src/**/*.{ts,tsx}"},
                    "case_insensitive": {"type": "boolean"},
                    "mode": {"type": "string", "enum": ["files", "content", "count"]},
                    "context": {"type": "integer", "description": "Lines around each, at most 10"}
                },
                "required": ["pattern"]
            }),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        grep(input, ctx).await.unwrap_or_else(ToolOutput::from)
    }

    fn read_only(&self) -> bool {
        true
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["fs"]
    }
}

async fn grep(input: Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
    let input: Input = parse(input)?;
    if input.pattern.is_empty() {
        return Err(ToolError::Input("pattern is empty".to_owned()));
    }
    let shown = input.path.clone().unwrap_or_else(|| ".".to_owned());
    let root = ctx.guard.resolve(&ctx.cwd, &shown)?;
    let base = ctx.guard.resolve(&ctx.cwd, ".").unwrap_or_else(|_| ctx.cwd.clone());
    tracing::debug!(root = %root.display(), "grep");
    let mut limits = ctx.limits;
    limits.max_matches = limits.max_matches.min(input.limit.filter(|n| *n > 0).unwrap_or(usize::MAX));
    let (matcher, literal) = matcher(&input.pattern, input.case_insensitive.unwrap_or(false))?;
    let search = Search {
        matcher,
        mode: input.mode.unwrap_or_default(),
        context: input.context.unwrap_or(0).min(MAX_CONTEXT),
        glob: input.glob.filter(|g| !g.trim().is_empty()),
        pattern: input.pattern,
        shown,
        root,
        base,
        limits,
    };
    let guard = Arc::clone(&ctx.guard);
    let cancel = ctx.cancel.clone();
    let mut out = blocking(move || search.run(&guard, &cancel)).await?;
    if literal {
        out.content.push_str("\n[the pattern is no valid regular expression, so it was searched for as plain text]");
    }
    Ok(out)
}

/// The matcher for `pattern`, and whether it takes it as plain text: something like `foo(` is no
/// regular expression, and says clearly what it looks for.
fn matcher(pattern: &str, case_insensitive: bool) -> Result<(RegexMatcher, bool), ToolError> {
    match build(pattern, case_insensitive, false) {
        Ok(matcher) => Ok((matcher, false)),
        // Look-around is meant as an expression, and nothing in a file reads like it.
        Err(e) if ["(?=", "(?!", "(?<"].iter().any(|s| pattern.contains(s)) => Err(ToolError::Regex(e.to_string())),
        Err(e) => match build(pattern, case_insensitive, true) {
            Ok(matcher) => Ok((matcher, true)),
            Err(_) => Err(ToolError::Regex(e.to_string())),
        },
    }
}

fn build(pattern: &str, case_insensitive: bool, literal: bool) -> Result<RegexMatcher, grep_regex::Error> {
    RegexMatcherBuilder::new()
        .fixed_strings(literal)
        .case_insensitive(case_insensitive)
        // `^` and `$` match at line boundaries, and `$` also before a `\r\n`.
        .multi_line(true)
        .crlf(true)
        // `crlf` changes the line terminator; the searcher splits lines on `\n`.
        .line_terminator(Some(b'\n'))
        .build(pattern)
}

/// One search, ready to run on a blocking thread.
struct Search {
    matcher: RegexMatcher,
    mode: Mode,
    context: usize,
    glob: Option<String>,
    pattern: String,
    /// The searched path as the model gave it.
    shown: String,
    root: PathBuf,
    /// Output paths are relative to this (the working directory) when inside it.
    base: PathBuf,
    limits: OutputLimits,
}

/// What a search found, as it goes.
struct Found {
    out: Lines,
    /// Files with at least one match.
    files: usize,
    /// Matching lines (content and count modes).
    matches: u64,
    /// Entries (files or matching lines) still allowed.
    left: usize,
    /// More results exist than were returned.
    capped: bool,
    /// Files that could not be searched.
    unreadable: usize,
}

impl Search {
    fn run(&self, guard: &Arc<crate::PathGuard>, cancel: &CancellationToken) -> Result<ToolOutput, ToolError> {
        let meta = std::fs::metadata(&self.root).map_err(|e| ToolError::io("search", &self.shown, e))?;
        let mut builder = walk::builder(&self.root, guard, false);
        if let Some(glob) = &self.glob {
            let mut overrides = OverrideBuilder::new(&self.root);
            overrides.add(&escape_names(glob)).map_err(|e| glob_error(glob, &e))?;
            builder.overrides(overrides.build().map_err(|e| glob_error(glob, &e))?);
        }
        let mut searcher = SearcherBuilder::new()
            .binary_detection(BinaryDetection::quit(0))
            .line_number(true)
            .before_context(self.context)
            .after_context(self.context)
            .build();
        let mut found = Found {
            out: Lines::new(self.limits.usual().saturating_sub(NOTE_RESERVE)),
            files: 0,
            matches: 0,
            left: self.limits.max_matches.max(1),
            capped: false,
            unreadable: 0,
        };
        let mut walk = Walk::new(&builder, self.limits.max_walk, cancel);
        while let Some(entry) = walk.next_entry()? {
            // Regular files only: links are not followed, so a link cannot lead the search out.
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            self.search_file(&mut searcher, guard, entry.path(), &mut found);
            if found.capped || found.out.is_full() {
                break;
            }
        }
        Ok(self.finish(found, &walk, meta.is_dir()))
    }

    fn search_file(&self, searcher: &mut Searcher, guard: &crate::PathGuard, path: &Path, found: &mut Found) {
        let display = display_path(path, &self.base);
        // Opened inside the agent's folder, through no link: the walk found it a regular file,
        // and nothing else is read.
        let file = match Target::new(guard, path, false).and_then(|t| t.open()) {
            Ok(Opened::File(file, _)) => file,
            Ok(Opened::Dir | Opened::Other) => return,
            Err(e) => {
                tracing::debug!(path = %path.display(), error = %e, "file not searched");
                found.unreadable += 1;
                return;
            }
        };
        let result = match self.mode {
            Mode::Files | Mode::Count => {
                let mut sink = CountSink { count: 0, first_only: self.mode == Mode::Files };
                searcher.search_file(&self.matcher, &file, &mut sink).map(|()| sink.count)
            }
            Mode::Content => {
                let mut sink = ContentSink {
                    display: &display,
                    found: &mut *found,
                    separate: self.context > 0,
                    max_chars: MATCH_LINE_CHARS.min(self.limits.max_line_chars.max(1)),
                    before: Vec::new(),
                    emitted: 0,
                    new_group: true,
                };
                let result = searcher.search_file(&self.matcher, &file, &mut sink);
                let emitted = sink.emitted;
                result.map(|()| emitted)
            }
        };
        let count = match result {
            Ok(count) => count,
            Err(e) => {
                tracing::debug!(path = %path.display(), error = %e, "file not searched");
                found.unreadable += 1;
                return;
            }
        };
        if count == 0 {
            return;
        }
        match self.mode {
            Mode::Files | Mode::Count => {
                if found.left == 0 {
                    found.capped = true;
                    return;
                }
                let line = if self.mode == Mode::Files { display } else { format!("{display}:{count}") };
                if found.out.push(&line) {
                    found.left -= 1;
                    found.files += 1;
                    found.matches += count;
                }
            }
            Mode::Content => {
                found.files += 1;
                found.matches += count;
            }
        }
    }

    fn finish(&self, found: Found, walk: &Walk<'_>, root_is_dir: bool) -> ToolOutput {
        let mut notes = Vec::new();
        if found.capped {
            let unit = if self.mode == Mode::Content { "matching lines" } else { "files" };
            notes.push(format!(
                "results capped at {} {unit}; narrow the pattern, path or glob",
                self.limits.max_matches.max(1)
            ));
        }
        if found.out.is_full() {
            notes.push("output limit reached; narrow the pattern, path or glob".to_owned());
        }
        if walk.capped {
            notes.push(format!("search stopped after {} entries; search a smaller directory", self.limits.max_walk));
        }
        let unreadable = found.unreadable + walk.errors;
        if unreadable > 0 {
            notes.push(format!("{} could not be read", plural(unreadable, "path")));
        }
        let truncated = found.capped || found.out.is_full() || walk.capped;
        let metadata = json!({
            "files": found.files,
            "matches": if self.mode == Mode::Files { Value::Null } else { json!(found.matches) },
        });
        let mut content = if found.files == 0 && found.out.is_empty() {
            let place = if root_is_dir { "under" } else { "in" };
            let shown = if self.shown == "." { "the working directory" } else { self.shown.as_str() };
            format!("No matches for `{}` {place} {shown}.", self.pattern)
        } else {
            found.out.into_string()
        };
        for note in notes {
            if !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&format!("[{note}]\n"));
        }
        ToolOutput::ok(content.trim_end().to_owned()).with_metadata(metadata).truncated(truncated)
    }
}

fn glob_error(glob: &str, error: &ignore::Error) -> ToolError {
    ToolError::Glob { glob: glob.to_owned(), message: error.to_string() }
}

/// Counts matching lines; in files mode, stops at the first.
struct CountSink {
    count: u64,
    first_only: bool,
}

impl Sink for CountSink {
    type Error = std::io::Error;

    fn matched(&mut self, _: &Searcher, _: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        self.count += 1;
        Ok(!self.first_only)
    }
}

/// Writes matching lines and their context.
struct ContentSink<'a> {
    display: &'a str,
    found: &'a mut Found,
    /// Separate groups of lines with `--` (only with context).
    separate: bool,
    max_chars: usize,
    /// Context lines before a match, held until the match is known to be shown.
    before: Vec<(u64, String)>,
    /// Matching lines written from this file.
    emitted: u64,
    /// The next match starts a group of lines (the file's first, or one after a gap).
    new_group: bool,
}

impl ContentSink<'_> {
    fn emit(&mut self, line_no: u64, bytes: &[u8], is_match: bool) -> bool {
        let text = String::from_utf8_lossy(bytes);
        let text = text.trim_end_matches(['\n', '\r']);
        let separator = if is_match { ':' } else { '-' };
        let line = format!("{}{separator}{line_no}{separator}{}", self.display, cut_line(text, self.max_chars));
        self.found.out.push(&line)
    }
}

impl Sink for ContentSink<'_> {
    type Error = std::io::Error;

    fn matched(&mut self, _: &Searcher, m: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        if self.found.left == 0 {
            self.found.capped = true;
            return Ok(false);
        }
        if self.new_group {
            self.new_group = false;
            if self.separate && !self.found.out.is_empty() && !self.found.out.push("--") {
                return Ok(false);
            }
        }
        for (line_no, text) in std::mem::take(&mut self.before) {
            if !self.emit(line_no, text.as_bytes(), false) {
                return Ok(false);
            }
        }
        let first = m.line_number().unwrap_or(0);
        for (i, line) in (0u64..).zip(m.lines()) {
            if !self.emit(first + i, line, true) {
                return Ok(false);
            }
        }
        self.found.left -= 1;
        self.emitted += 1;
        Ok(true)
    }

    fn context(&mut self, _: &Searcher, context: &SinkContext<'_>) -> Result<bool, Self::Error> {
        let line_no = context.line_number().unwrap_or(0);
        match context.kind() {
            SinkContextKind::Before => {
                self.before.push((line_no, String::from_utf8_lossy(context.bytes()).into_owned()));
                Ok(true)
            }
            SinkContextKind::After if self.emitted > 0 => Ok(self.emit(line_no, context.bytes(), false)),
            SinkContextKind::After | SinkContextKind::Other => Ok(true),
        }
    }

    /// Called before the context of a match that is not adjacent to the last line written.
    fn context_break(&mut self, _: &Searcher) -> Result<bool, Self::Error> {
        self.new_group = true;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{ctx_in, ctx_with, run_err, run_ok};

    /// A small project: two sources, an ignored build directory, a hidden file, a binary file.
    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for d in ["src", "target", "data"] {
            std::fs::create_dir(root.join(d)).unwrap();
        }
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {\n    helper();\n}\n\nfn helper() {}\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), "// Helper functions\npub fn util() {}\n").unwrap();
        std::fs::write(root.join("target/gen.rs"), "fn helper() {}\n").unwrap();
        std::fs::write(root.join(".hidden.rs"), "fn helper() {}\n").unwrap();
        std::fs::write(root.join("data/secret.rs"), "fn helper() {}\n").unwrap();
        std::fs::write(root.join("blob.bin"), b"helper\0\x01\x02").unwrap();
        dir
    }

    #[tokio::test]
    async fn files_mode_lists_matching_files_and_skips_ignored_hidden_binary_and_forbidden_ones() {
        let dir = project();
        let ctx = ctx_in(dir.path(), &["data"]);
        let out = run_ok("grep", json!({"pattern": "helper"}), &ctx).await;
        assert_eq!(out.content, "src/main.rs");
        assert_eq!(out.metadata["files"], 1);
        assert!(!out.truncated);
        let out = run_ok("grep", json!({"pattern": "helper", "case_insensitive": true}), &ctx).await;
        assert_eq!(out.content, "src/lib.rs\nsrc/main.rs");
    }

    #[tokio::test]
    async fn content_mode_shows_numbered_lines_with_context() {
        let dir = project();
        let ctx = ctx_in(dir.path(), &["data"]);
        let out = run_ok("grep", json!({"pattern": "helper", "mode": "content"}), &ctx).await;
        assert_eq!(out.content, "src/main.rs:2:    helper();\nsrc/main.rs:5:fn helper() {}");
        assert_eq!(out.metadata["matches"], 2);
        // Adjacent groups run together, as in ripgrep.
        let out = run_ok("grep", json!({"pattern": "helper", "mode": "content", "context": 1}), &ctx).await;
        assert_eq!(
            out.content,
            "src/main.rs-1-fn main() {\nsrc/main.rs:2:    helper();\nsrc/main.rs-3-}\nsrc/main.rs-4-\nsrc/main.rs:5:fn helper() {}"
        );
    }

    #[tokio::test]
    async fn groups_apart_and_files_are_separated_when_context_is_shown() {
        let dir = tempfile::tempdir().unwrap();
        let lines: String =
            (1..=10).map(|i| if i == 1 || i == 10 { "hit\n".to_owned() } else { format!("{i}\n") }).collect();
        std::fs::write(dir.path().join("a.txt"), &lines).unwrap();
        std::fs::write(dir.path().join("b.txt"), "hit\n").unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok("grep", json!({"pattern": "hit", "mode": "content", "context": 1}), &ctx).await;
        assert_eq!(out.content, "a.txt:1:hit\na.txt-2-2\n--\na.txt-9-9\na.txt:10:hit\n--\nb.txt:1:hit");
        let out = run_ok("grep", json!({"pattern": "hit", "mode": "content"}), &ctx).await;
        assert_eq!(out.content, "a.txt:1:hit\na.txt:10:hit\nb.txt:1:hit", "no separators without context");
    }

    #[tokio::test]
    async fn count_mode_counts_per_file() {
        let dir = project();
        let ctx = ctx_in(dir.path(), &["data"]);
        let out = run_ok("grep", json!({"pattern": "fn", "mode": "count"}), &ctx).await;
        assert_eq!(out.content, "src/lib.rs:1\nsrc/main.rs:2");
        assert_eq!(out.metadata["matches"], 3);
    }

    #[tokio::test]
    async fn a_folder_named_in_brackets_can_be_searched() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("app/[vmid]");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("route.ts"), "export\n").unwrap();
        std::fs::write(dir.path().join("app/other.ts"), "export\n").unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok("grep", json!({"pattern": "export", "glob": "app/[vmid]/*.ts"}), &ctx).await;
        assert!(out.content.contains("app/[vmid]/route.ts") && !out.content.contains("other.ts"), "{}", out.content);
    }

    #[tokio::test]
    async fn path_and_glob_narrow_the_search() {
        let dir = project();
        std::fs::write(dir.path().join("src/notes.md"), "fn in prose\n").unwrap();
        let ctx = ctx_in(dir.path(), &["data"]);
        let out = run_ok("grep", json!({"pattern": "fn", "glob": "*.md"}), &ctx).await;
        assert_eq!(out.content, "src/notes.md");
        let out = run_ok("grep", json!({"pattern": "fn", "path": "src/lib.rs", "mode": "content"}), &ctx).await;
        assert_eq!(out.content, "src/lib.rs:2:pub fn util() {}");
        let out = run_ok("grep", json!({"pattern": "fn", "path": "target"}), &ctx).await;
        assert_eq!(out.content, "target/gen.rs", "an ignored directory can still be searched by name");
        let msg = run_err("grep", json!({"pattern": "fn", "path": "data"}), &ctx).await;
        assert!(msg.contains("may not access"), "{msg}");
    }

    #[tokio::test]
    async fn results_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("f{i}.txt")), "x\nx\n").unwrap();
        }
        let ctx = ctx_with(dir.path(), OutputLimits { max_matches: 3, ..OutputLimits::default() });
        let out = run_ok("grep", json!({"pattern": "x"}), &ctx).await;
        assert!(out.truncated);
        assert_eq!(
            out.content,
            "f0.txt\nf1.txt\nf2.txt\n[results capped at 3 files; narrow the pattern, path or glob]"
        );
        let out = run_ok("grep", json!({"pattern": "x", "limit": 1}), &ctx).await;
        assert_eq!(out.content, "f0.txt\n[results capped at 1 files; narrow the pattern, path or glob]");
        let out = run_ok("grep", json!({"pattern": "x", "mode": "content"}), &ctx).await;
        assert!(out.truncated);
        assert_eq!(
            out.content,
            "f0.txt:1:x\nf0.txt:2:x\nf1.txt:1:x\n[results capped at 3 matching lines; narrow the pattern, path or glob]"
        );
        let ctx = ctx_with(dir.path(), OutputLimits { max_bytes: 230, ..OutputLimits::default() });
        let out = run_ok("grep", json!({"pattern": "x", "mode": "content"}), &ctx).await;
        assert!(out.truncated && out.content.len() <= 230, "{}", out.content);
        assert!(out.content.ends_with("[output limit reached; narrow the pattern, path or glob]"), "{}", out.content);
    }

    #[tokio::test]
    async fn no_matches_and_bad_input() {
        let dir = project();
        let ctx = ctx_in(dir.path(), &["data"]);
        let out = run_ok("grep", json!({"pattern": "nothing-like-this"}), &ctx).await;
        assert_eq!(out.content, "No matches for `nothing-like-this` under the working directory.");
        assert_eq!(out.metadata["files"], 0);
        let msg = run_err("grep", json!({"pattern": "fn (?!main)"}), &ctx).await;
        assert!(msg.starts_with("invalid regular expression"), "{msg}");
        std::fs::write(dir.path().join("call.txt"), "do_it(now\n").unwrap();
        let out = run_ok("grep", json!({"pattern": "do_it(", "include": "*.txt"}), &ctx).await;
        assert!(out.content.starts_with("call.txt") && out.content.contains("as plain text"), "{}", out.content);
        let msg = run_err("grep", json!({"pattern": "fn", "glob": "{a"}), &ctx).await;
        assert!(msg.starts_with("invalid glob `{a`"), "{msg}");
        let msg = run_err("grep", json!({"pattern": "fn", "mode": "lines"}), &ctx).await;
        assert!(msg.contains("unknown variant `lines`"), "{msg}");
        let msg = run_err("grep", json!({"pattern": "fn", "path": "missing"}), &ctx).await;
        assert_eq!(msg, "missing does not exist");
    }
}
