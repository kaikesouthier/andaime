//! `list`: a directory as a compact tree.

use crate::error::{ToolError, blocking};
use crate::input::parse;
use crate::text::Lines;
use crate::walk::{self, Walk};
use crate::{OutputLimits, PathGuard, Tool, ToolCtx};
use andaime_core::{ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Levels shown when the call sets no depth.
const DEFAULT_DEPTH: usize = 2;
/// The deepest listing a call may ask for.
const MAX_DEPTH: usize = 6;
/// Bytes of the output kept free for the notes.
const NOTE_RESERVE: usize = 300;

pub(crate) struct ListTool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    depth: Option<usize>,
}

#[async_trait]
impl Tool for ListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list".to_owned(),
            description: "Show a folder as a tree, without git-ignored files.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "depth": {"type": "integer", "description": "Default 2, at most 6"}
                }
            }),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        list(input, ctx).await.unwrap_or_else(ToolOutput::from)
    }

    fn read_only(&self) -> bool {
        true
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["fs"]
    }
}

pub(crate) async fn list(input: Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
    let input: Input = parse(input)?;
    let depth = input.depth.unwrap_or(DEFAULT_DEPTH);
    if depth == 0 {
        return Err(ToolError::Input("depth must be at least 1".to_owned()));
    }
    let shown = input.path.unwrap_or_else(|| ".".to_owned());
    let root = ctx.guard.resolve(&ctx.cwd, &shown)?;
    tracing::debug!(root = %root.display(), depth, "list");
    let tree = Tree { root, shown, depth: depth.min(MAX_DEPTH), limits: ctx.limits };
    let guard = Arc::clone(&ctx.guard);
    let cancel = ctx.cancel.clone();
    blocking(move || tree.run(&guard, &cancel)).await
}

/// One listing, ready to run on a blocking thread.
struct Tree {
    root: PathBuf,
    shown: String,
    depth: usize,
    limits: OutputLimits,
}

impl Tree {
    fn run(&self, guard: &Arc<PathGuard>, cancel: &CancellationToken) -> Result<ToolOutput, ToolError> {
        let meta = std::fs::metadata(&self.root).map_err(|e| ToolError::io("list", &self.shown, e))?;
        if !meta.is_dir() {
            return Err(ToolError::NotDir { path: self.shown.clone(), hint: "use the read tool to see a file" });
        }
        let cap = self.limits.max_entries.max(1);
        // The deepest listing that fits the cap. Each count stops one entry past the cap, so this
        // visits at most `depth * (cap + 1)` entries.
        let mut depth = self.depth;
        while depth > 1 && self.count(guard, depth, cap, cancel)? > cap {
            depth -= 1;
        }
        let mut builder = walk::builder(&self.root, guard, true);
        builder.max_depth(Some(depth));
        let mut walk = Walk::new(&builder, self.limits.max_walk, cancel);
        let mut out = Lines::new(self.limits.usual().saturating_sub(NOTE_RESERVE));
        let mut entries = 0usize;
        let mut cut = false;
        while let Some(entry) = walk.next_entry()? {
            if entry.depth() == 0 {
                continue;
            }
            if entries == cap {
                cut = true;
                break;
            }
            let indent = "  ".repeat(entry.depth() - 1);
            let name = entry.file_name().to_string_lossy();
            let slash = if walk::is_dir(&entry) { "/" } else { "" };
            if !out.push(&format!("{indent}{name}{slash}")) {
                cut = true;
                break;
            }
            entries += 1;
        }
        let mut notes = Vec::new();
        if depth < self.depth {
            notes.push(format!(
                "showing {depth} of {} levels, to stay within {cap} entries; list a subdirectory to see more",
                self.depth
            ));
        }
        if cut || walk.capped {
            notes.push(format!("listing cut after {entries} entries; list a subdirectory to see more"));
        }
        let mut content = if entries == 0 { format!("{} is empty.", self.shown) } else { out.into_string() };
        for note in &notes {
            if !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&format!("[{note}]\n"));
        }
        let truncated = !notes.is_empty();
        Ok(ToolOutput::ok(content.trim_end().to_owned())
            .with_metadata(json!({"entries": entries, "depth": depth}))
            .truncated(truncated))
    }

    /// Entries in the tree `depth` levels deep, counting no further than `cap + 1`.
    fn count(
        &self,
        guard: &Arc<PathGuard>,
        depth: usize,
        cap: usize,
        cancel: &CancellationToken,
    ) -> Result<usize, ToolError> {
        let mut builder = walk::builder(&self.root, guard, true);
        builder.max_depth(Some(depth));
        let mut walk = Walk::new(&builder, self.limits.max_walk, cancel);
        let mut count = 0usize;
        while let Some(entry) = walk.next_entry()? {
            if entry.depth() > 0 {
                count += 1;
                if count > cap {
                    break;
                }
            }
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{ctx_in, ctx_with, run_err, run_ok};

    fn tree(root: &std::path::Path, files: &[&str]) {
        for f in files {
            let path = root.join(f);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
    }

    #[tokio::test]
    async fn a_directory_is_shown_as_an_indented_tree() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path(), &["Cargo.toml", "src/main.rs", "src/tools/read.rs", "src/tools/deep/x.rs", ".env.example"]);
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok("list", json!({}), &ctx).await;
        assert_eq!(out.content, ".env.example\nCargo.toml\nsrc/\n  main.rs\n  tools/");
        assert!(!out.truncated);
        let out = run_ok("list", json!({"path": "src", "depth": 3}), &ctx).await;
        assert_eq!(out.content, "main.rs\ntools/\n  deep/\n    x.rs\n  read.rs");
        assert_eq!(out.metadata["depth"], 3);
        let out = run_ok("list", Value::Null, &ctx).await;
        assert!(out.content.starts_with(".env.example\n"), "null input lists the working directory");
    }

    #[tokio::test]
    async fn ignored_git_and_forbidden_entries_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path(), &["keep.txt", "build/out", ".git/HEAD", "data/key"]);
        std::fs::write(dir.path().join(".gitignore"), "build/\n").unwrap();
        let ctx = ctx_in(dir.path(), &["data"]);
        let out = run_ok("list", json!({}), &ctx).await;
        assert_eq!(out.content, ".gitignore\nkeep.txt");
        let msg = run_err("list", json!({"path": "data"}), &ctx).await;
        assert!(msg.contains("may not access"), "{msg}");
    }

    #[tokio::test]
    async fn a_large_tree_is_shown_less_deep() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<String> = (0..4).flat_map(|d| (0..5).map(move |f| format!("d{d}/f{f}"))).collect();
        tree(dir.path(), &files.iter().map(String::as_str).collect::<Vec<_>>());
        let ctx = ctx_with(dir.path(), OutputLimits { max_entries: 10, ..OutputLimits::default() });
        let out = run_ok("list", json!({}), &ctx).await;
        assert!(out.truncated);
        assert_eq!(
            out.content,
            "d0/\nd1/\nd2/\nd3/\n[showing 1 of 2 levels, to stay within 10 entries; list a subdirectory to see more]"
        );
        let ctx = ctx_with(dir.path(), OutputLimits { max_entries: 2, ..OutputLimits::default() });
        let out = run_ok("list", json!({"depth": 1}), &ctx).await;
        assert_eq!(out.content, "d0/\nd1/\n[listing cut after 2 entries; list a subdirectory to see more]");
    }

    #[tokio::test]
    async fn files_missing_paths_and_bad_depths_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path(), &["f.txt"]);
        std::fs::create_dir(dir.path().join("empty")).unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let msg = run_err("list", json!({"path": "f.txt"}), &ctx).await;
        assert!(msg.contains("is not a directory") && msg.contains("read"), "{msg}");
        let msg = run_err("list", json!({"path": "nope"}), &ctx).await;
        assert_eq!(msg, "nope does not exist");
        let msg = run_err("list", json!({"depth": 0}), &ctx).await;
        assert!(msg.contains("depth must be at least 1"), "{msg}");
        let out = run_ok("list", json!({"path": "empty"}), &ctx).await;
        assert_eq!(out.content, "empty is empty.");
        let out = run_ok("list", json!({"depth": 99}), &ctx).await;
        assert_eq!(out.metadata["depth"], MAX_DEPTH, "deeper requests are capped");
    }
}
