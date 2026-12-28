//! `write`: create a file or replace all of it, atomically.

use crate::beneath::Target;
use crate::error::{ToolError, blocking};
use crate::fsutil::{FileLocks, count_lines};
use crate::input::parse;
use crate::text::plural;
use crate::{PathGuard, Tool, ToolCtx};
use andaime_core::{ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

pub(crate) struct WriteTool {
    locks: Arc<FileLocks>,
}

impl WriteTool {
    pub(crate) fn new(locks: Arc<FileLocks>) -> Self {
        Self { locks }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(alias = "file_path", alias = "filePath")]
    path: String,
    content: String,
}

#[async_trait]
impl Tool for WriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".to_owned(),
            description: "Create a file, or replace all of it. Missing folders are made. To change a part, use edit."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
                "required": ["path", "content"]
            }),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        self.write(input, ctx).await.unwrap_or_else(ToolOutput::from)
    }

    fn mutates_files(&self) -> bool {
        true
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["fs"]
    }
}

impl WriteTool {
    async fn write(&self, input: Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
        let input: Input = parse(input)?;
        let path = ctx.guard.resolve(&ctx.cwd, &input.path)?;
        tracing::debug!(path = %path.display(), bytes = input.content.len(), "write");
        let _lock = self.locks.lock(&path).await;
        let guard = Arc::clone(&ctx.guard);
        blocking(move || write_file(&guard, &path, &input.path, &input.content)).await
    }
}

fn write_file(guard: &PathGuard, path: &Path, shown: &str, content: &str) -> Result<ToolOutput, ToolError> {
    PathGuard::new_name(path, shown)?;
    // Missing folders are made inside the agent's folder only, through no link.
    let target = Target::new(guard, path, true).map_err(|e| ToolError::io("create the directories for", shown, e))?;
    let existing = match target.metadata().map_err(|e| ToolError::io("write", shown, e))? {
        Some(meta) if meta.is_dir() => {
            return Err(ToolError::IsDir { path: shown.to_owned(), hint: "pass the path of a file" });
        }
        Some(meta) if !meta.is_file() => return Err(ToolError::NotFile(shown.to_owned())),
        Some(meta) if meta.permissions().readonly() => return Err(ToolError::ReadOnly(shown.to_owned())),
        Some(meta) => Some(meta.permissions()),
        None => None,
    };
    let created = existing.is_none();
    target.replace(content.as_bytes(), existing).map_err(|e| ToolError::io("write", shown, e))?;
    let lines = count_lines(content);
    let bytes = content.len();
    let verb = if created { "Created" } else { "Updated" };
    let summary = format!("{verb} {shown} ({}, {}).", plural(lines, "line"), plural(bytes, "byte"));
    Ok(ToolOutput::ok(summary).with_metadata(json!({
        "path": path.display().to_string(),
        "created": created,
        "lines": lines,
        "bytes": bytes,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{ctx_in, run_err, run_ok};

    #[tokio::test]
    async fn creates_a_file_and_its_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok("write", json!({"path": "a/b/c.txt", "content": "one\ntwo\n"}), &ctx).await;
        assert_eq!(out.content, "Created a/b/c.txt (2 lines, 8 bytes).");
        assert_eq!(out.metadata["created"], true);
        assert_eq!(std::fs::read_to_string(ctx.cwd.join("a/b/c.txt")).unwrap(), "one\ntwo\n");
    }

    #[tokio::test]
    async fn a_new_file_gets_no_quotation_mark_around_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        for path in [" \"docs/a.md", "docs/a.md\"", "'docs/a.md'", "`docs/a.md`"] {
            let msg = run_err("write", json!({"path": path, "content": "x"}), &ctx).await;
            assert!(msg.contains("leave the mark out"), "{path}: {msg}");
            let change = json!({"changes": [{"op": "write", "path": path, "content": "x"}]});
            let msg = run_err("apply_patch", change, &ctx).await;
            assert!(msg.contains("leave the mark out"), "{path}: {msg}");
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "and no folder is left");
        run_ok("write", json!({"path": "it's.md", "content": "x"}), &ctx).await;
        // One that is there already is a name like any other.
        std::fs::write(dir.path().join("'old'"), "x").unwrap();
        run_ok("write", json!({"path": "'old'", "content": "y"}), &ctx).await;
    }

    #[tokio::test]
    async fn replaces_an_existing_file_without_leaving_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "old content that is longer").unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        let out = run_ok("write", json!({"path": "f.txt", "content": "new"}), &ctx).await;
        assert_eq!(out.content, "Updated f.txt (1 line, 3 bytes).");
        assert_eq!(out.metadata["created"], false);
        assert_eq!(std::fs::read_to_string(dir.path().join("f.txt")).unwrap(), "new");
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["f.txt"]);
        let out = run_ok("write", json!({"path": "f.txt", "content": ""}), &ctx).await;
        assert_eq!(out.content, "Updated f.txt (0 lines, 0 bytes).");
    }

    #[tokio::test]
    async fn directories_read_only_files_and_forbidden_paths_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        let locked = dir.path().join("locked.txt");
        std::fs::write(&locked, "keep").unwrap();
        let mut permissions = std::fs::metadata(&locked).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&locked, permissions).unwrap();
        let ctx = ctx_in(dir.path(), &["data"]);
        let msg = run_err("write", json!({"path": "sub", "content": "x"}), &ctx).await;
        assert!(msg.contains("is a directory"), "{msg}");
        let msg = run_err("write", json!({"path": "locked.txt", "content": "x"}), &ctx).await;
        assert_eq!(msg, "locked.txt is read-only");
        assert_eq!(std::fs::read_to_string(&locked).unwrap(), "keep");
        let msg = run_err("write", json!({"path": "data/new.txt", "content": "x"}), &ctx).await;
        assert!(msg.contains("may not access"), "{msg}");
        assert!(!dir.path().join("data/new.txt").exists());
        let msg = run_err("write", json!({"path": "f.txt"}), &ctx).await;
        assert!(msg.contains("missing field `content`"), "{msg}");
        make_writable(&locked);
    }

    /// Lets the temporary directory clean up on every platform.
    #[expect(clippy::permissions_set_readonly_false, reason = "a test file, made writable again to be deleted")]
    fn make_writable(path: &std::path::Path) {
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn writing_through_a_link_replaces_the_target_and_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "old").unwrap();
        std::os::unix::fs::symlink("real.txt", dir.path().join("link.txt")).unwrap();
        let ctx = ctx_in(dir.path(), &[]);
        run_ok("write", json!({"path": "link.txt", "content": "new"}), &ctx).await;
        assert_eq!(std::fs::read_to_string(dir.path().join("real.txt")).unwrap(), "new");
        assert!(std::fs::symlink_metadata(dir.path().join("link.txt")).unwrap().file_type().is_symlink());
    }
}
