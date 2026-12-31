//! `glob`: find files by path pattern, newest first.

use crate::error::{ToolError, blocking};
use crate::fsutil::display_path;
use crate::input::parse;
use crate::walk::{self, Walk};
use crate::{OutputLimits, PathGuard, Tool, ToolCtx};
use andaime_core::glob::escape_names;
use andaime_core::{ToolOutput, ToolSpec};
use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use serde::Deserialize;
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;
use tokio_util::sync::CancellationToken;

/// Bytes of the output kept free for the notes.
const NOTE_RESERVE: usize = 300;

pub(crate) struct GlobTool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
}

#[async_trait]
impl Tool for GlobTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".to_owned(),
            description: "Find files by their path, the newest first: `*` stays in one folder, `**` goes through all, \
                          such as `src/**/*.{ts,tsx}`. Git-ignored files are left out."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {"pattern": {"type": "string"}, "path": {"type": "string"}},
                "required": ["pattern"]
            }),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        glob(input, ctx).await.unwrap_or_else(ToolOutput::from)
    }

    fn read_only(&self) -> bool {
        true
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["fs"]
    }
}

async fn glob(input: Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
    let input: Input = parse(input)?;
    let pattern = input.pattern.trim();
    let pattern = pattern.strip_prefix("./").unwrap_or(pattern).to_owned();
    if pattern.is_empty() {
        return Err(ToolError::Input("pattern is empty".to_owned()));
    }
    if pattern.starts_with('/') || PathBuf::from(&pattern).is_absolute() {
        return Err(ToolError::Input(
            "pattern must be relative; pass the directory to search as `path` instead".to_owned(),
        ));
    }
    if pattern.split(['/', '\\']).any(|part| part == "..") {
        return Err(ToolError::Input(
            "pattern cannot go up with `..`; pass the directory to search as `path` instead".to_owned(),
        ));
    }
    let shown = input.path.unwrap_or_else(|| ".".to_owned());
    let root = ctx.guard.resolve(&ctx.cwd, &shown)?;
    let base = ctx.guard.resolve(&ctx.cwd, ".").unwrap_or_else(|_| ctx.cwd.clone());
    tracing::debug!(root = %root.display(), pattern = %pattern, "glob");
    let primary = compile(&pattern)?;
    // `*.rs` means "anywhere" to most callers; it is only tried that way if it finds nothing as is.
    let anywhere = if pattern.contains('/') || pattern.starts_with("**") {
        None
    } else {
        Some(compile(&format!("**/{pattern}"))?)
    };
    let find = Find { pattern, primary, anywhere, shown, root, base, limits: ctx.limits };
    let guard = Arc::clone(&ctx.guard);
    let cancel = ctx.cancel.clone();
    blocking(move || find.run(&guard, &cancel)).await
}

fn compile(pattern: &str) -> Result<GlobMatcher, ToolError> {
    GlobBuilder::new(&escape_names(pattern))
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|e| ToolError::Glob { glob: pattern.to_owned(), message: e.kind().to_string() })
}

/// One search, ready to run on a blocking thread.
struct Find {
    pattern: String,
    primary: GlobMatcher,
    anywhere: Option<GlobMatcher>,
    shown: String,
    root: PathBuf,
    base: PathBuf,
    limits: OutputLimits,
}

/// The newest matches, in bounded memory.
struct Newest {
    /// A min-heap on modification time: the oldest kept match is dropped first.
    heap: BinaryHeap<Reverse<(SystemTime, PathBuf)>>,
    cap: usize,
    total: usize,
}

impl Newest {
    fn new(cap: usize) -> Self {
        Self { heap: BinaryHeap::with_capacity(cap.saturating_add(1).min(4096)), cap, total: 0 }
    }

    fn add(&mut self, modified: SystemTime, path: PathBuf) {
        self.total += 1;
        self.heap.push(Reverse((modified, path)));
        if self.heap.len() > self.cap {
            self.heap.pop();
        }
    }

    /// Newest first; ties by path.
    fn into_sorted(self) -> Vec<PathBuf> {
        let mut items: Vec<(SystemTime, PathBuf)> = self.heap.into_iter().map(|Reverse(item)| item).collect();
        items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        items.into_iter().map(|(_, path)| path).collect()
    }
}

impl Find {
    fn run(&self, guard: &Arc<PathGuard>, cancel: &CancellationToken) -> Result<ToolOutput, ToolError> {
        let meta = std::fs::metadata(&self.root).map_err(|e| ToolError::io("search", &self.shown, e))?;
        if !meta.is_dir() {
            return Err(ToolError::NotDir { path: self.shown.clone(), hint: "pass the directory to search" });
        }
        let cap = self.limits.max_entries.max(1);
        let mut primary = Newest::new(cap);
        let mut anywhere = Newest::new(cap);
        let builder = walk::builder(&self.root, guard, true);
        let mut walk = Walk::new(&builder, self.limits.max_walk, cancel);
        while let Some(entry) = walk.next_entry()? {
            if entry.depth() == 0 || walk::is_dir(&entry) {
                continue;
            }
            let Ok(rel) = entry.path().strip_prefix(&self.root) else { continue };
            let in_primary = self.primary.is_match(rel);
            let in_anywhere = primary.total == 0 && self.anywhere.as_ref().is_some_and(|m| m.is_match(rel));
            if !in_primary && !in_anywhere {
                continue;
            }
            let modified = entry.metadata().ok().and_then(|m| m.modified().ok()).unwrap_or(SystemTime::UNIX_EPOCH);
            if in_primary {
                primary.add(modified, entry.path().to_path_buf());
            } else {
                anywhere.add(modified, entry.path().to_path_buf());
            }
        }
        let (found, note) = if primary.total == 0 && anywhere.total > 0 {
            let note = format!("nothing matches `{0}` at the top level; these match `**/{0}`", self.pattern);
            (anywhere, Some(note))
        } else {
            (primary, None)
        };
        Ok(self.render(found, note, &walk))
    }

    fn render(&self, found: Newest, note: Option<String>, walk: &Walk<'_>) -> ToolOutput {
        let total = found.total;
        if total == 0 {
            let place = if self.shown == "." { "the working directory" } else { self.shown.as_str() };
            let mut content = format!("No files match `{}` under {place}.", self.pattern);
            if walk.capped {
                content.push_str(&format!(" (The search stopped after {} entries.)", self.limits.max_walk));
            }
            return ToolOutput::ok(content).with_metadata(json!({"matches": 0, "shown": 0})).truncated(walk.capped);
        }
        let mut out = crate::text::Lines::new(self.limits.usual().saturating_sub(NOTE_RESERVE));
        let mut shown = 0usize;
        for path in found.into_sorted() {
            if !out.push(&display_path(&path, &self.base)) {
                break;
            }
            shown += 1;
        }
        let mut notes: Vec<String> = note.into_iter().collect();
        if shown < total {
            notes.push(format!("showing the {shown} most recently modified of {total} matches; narrow the pattern"));
        }
        if walk.capped {
            notes.push(format!("search stopped after {} entries; search a smaller directory", self.limits.max_walk));
        }
        let mut content = out.into_string();
        for note in &notes {
            content.push_str(&format!("[{note}]\n"));
        }
        let truncated = shown < total || walk.capped;
        ToolOutput::ok(content.trim_end().to_owned())
            .with_metadata(json!({"matches": total, "shown": shown}))
            .truncated(truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{ctx_in, ctx_with, run_err, run_ok};
    use std::time::Duration;

    /// Creates `rel` under `root`, last modified `age` seconds before a fixed instant.
    fn touch(root: &std::path::Path, rel: &str, age: u64) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = std::fs::File::create(&path).unwrap();
        let instant = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 - age);
        file.set_modified(instant).unwrap();
    }

    #[tokio::test]
    async fn matches_come_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "old.rs", 300);
        touch(dir.path(), "src/new.rs", 10);
        touch(dir.path(), "src/mid.rs", 100);
        touch(dir.path(), "notes.md", 0);
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok("glob", json!({"pattern": "**/*.rs"}), &ctx).await;
        assert_eq!(out.content, "src/new.rs\nsrc/mid.rs\nold.rs");
        assert_eq!(out.metadata["matches"], 3);
        assert!(!out.truncated);
    }

    #[tokio::test]
    async fn a_folder_named_in_brackets_is_found() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "app/[vmid]/start/route.ts", 0);
        touch(dir.path(), "app/v/route.ts", 0);
        touch(dir.path(), "app/[id-1]/route.ts", 0);
        touch(dir.path(), "app/id-1/route.ts", 0);
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok("glob", json!({"pattern": "app/[vmid]/**"}), &ctx).await;
        assert_eq!(out.content, "app/[vmid]/start/route.ts");
        let out = run_ok("glob", json!({"pattern": "app/[id-1]/route.ts"}), &ctx).await;
        assert_eq!(out.content, "app/[id-1]/route.ts");
        let out = run_ok("glob", json!({"pattern": "app/[x-id]/**"}), &ctx).await;
        assert_eq!(out.content, "No files match `app/[x-id]/**` under the working directory.");
        let out = run_ok("glob", json!({"pattern": "app/[u-w]/*"}), &ctx).await;
        assert_eq!(out.content, "app/v/route.ts", "a range is still one");
    }

    #[tokio::test]
    async fn star_stays_in_one_directory_and_a_bare_pattern_falls_back_to_any_depth() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "top.rs", 0);
        touch(dir.path(), "src/a.rs", 0);
        touch(dir.path(), "src/deep/b.toml", 0);
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok("glob", json!({"pattern": "*.rs"}), &ctx).await;
        assert_eq!(out.content, "top.rs");
        let out = run_ok("glob", json!({"pattern": "src/*"}), &ctx).await;
        assert_eq!(out.content, "src/a.rs");
        let out = run_ok("glob", json!({"pattern": "*.toml"}), &ctx).await;
        assert_eq!(
            out.content,
            "src/deep/b.toml\n[nothing matches `*.toml` at the top level; these match `**/*.toml`]"
        );
        let out = run_ok("glob", json!({"pattern": "*.rs", "path": "src"}), &ctx).await;
        assert_eq!(out.content, "src/a.rs", "relative to path, shown relative to the working directory");
        let out = run_ok("glob", json!({"pattern": "*.{rs,toml}", "path": "./src/deep"}), &ctx).await;
        assert_eq!(out.content, "src/deep/b.toml");
    }

    #[tokio::test]
    async fn ignored_git_and_forbidden_files_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "keep.txt", 0);
        touch(dir.path(), ".hidden.txt", 0);
        touch(dir.path(), "build/out.txt", 0);
        touch(dir.path(), ".git/x.txt", 0);
        touch(dir.path(), "data/key.txt", 0);
        std::fs::write(dir.path().join(".gitignore"), "build/\n").unwrap();
        let ctx = ctx_in(dir.path(), &["data"]);
        let out = run_ok("glob", json!({"pattern": "**/*.txt"}), &ctx).await;
        let mut found: Vec<&str> = out.content.lines().collect();
        found.sort_unstable();
        assert_eq!(found, [".hidden.txt", "keep.txt"]);
    }

    #[tokio::test]
    async fn results_are_capped_to_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..10 {
            touch(dir.path(), &format!("f{i}.txt"), 100 - i);
        }
        let ctx = ctx_with(dir.path(), OutputLimits { max_entries: 3, ..OutputLimits::default() });
        let out = run_ok("glob", json!({"pattern": "*.txt"}), &ctx).await;
        assert!(out.truncated);
        assert_eq!(
            out.content,
            "f9.txt\nf8.txt\nf7.txt\n[showing the 3 most recently modified of 10 matches; narrow the pattern]"
        );
    }

    #[tokio::test]
    async fn no_matches_and_bad_input() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "a.txt", 0);
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok("glob", json!({"pattern": "*.rs"}), &ctx).await;
        assert_eq!(out.content, "No files match `*.rs` under the working directory.");
        let msg = run_err("glob", json!({"pattern": "*.txt", "path": "a.txt"}), &ctx).await;
        assert!(msg.contains("is not a directory"), "{msg}");
        let msg = run_err("glob", json!({"pattern": "/etc/*"}), &ctx).await;
        assert!(msg.contains("must be relative"), "{msg}");
        let msg = run_err("glob", json!({"pattern": "../*.txt"}), &ctx).await;
        assert!(msg.contains("cannot go up"), "{msg}");
        let msg = run_err("glob", json!({"pattern": "src/../../*.txt"}), &ctx).await;
        assert!(msg.contains("cannot go up"), "{msg}");
        let msg = run_err("glob", json!({"pattern": "a[.txt"}), &ctx).await;
        assert!(msg.starts_with("invalid glob `a[.txt`"), "{msg}");
        let msg = run_err("glob", json!({"pattern": " "}), &ctx).await;
        assert!(msg.contains("pattern is empty"), "{msg}");
    }
}
