//! `apply_patch`: change several files in one call, from structured operations or a unified
//! diff, with strict path checks, atomic per-file replacement and rollback on failure.
//!
//! Every path goes through the guard before anything is touched, the same per-file locks as
//! `write` and `edit` serialise concurrent calls, and every target is read and checked in memory
//! before the first write. A change that fails part way restores the files already changed.

mod diff;
mod hunks;
mod prepare;
mod write;

use crate::error::{ToolError, blocking};
use crate::fsutil::FileLocks;
use crate::input::parse;
use crate::{Tool, ToolCtx};
use andaime_core::{ToolOutput, ToolSpec};
use async_trait::async_trait;
use diff::parse_diff;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use write::execute;

/// The most operations one call may make.
const MAX_CHANGES: usize = 100;
/// The most bytes of patch text or content one call may carry.
const MAX_PATCH_BYTES: usize = 8 * 1024 * 1024;
/// Lines listed in a summary before it says how many more there are.
const MAX_LISTED: usize = 40;

pub(crate) struct ApplyPatchTool {
    locks: Arc<FileLocks>,
}

impl ApplyPatchTool {
    pub(crate) fn new(locks: Arc<FileLocks>) -> Self {
        Self { locks }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    changes: Option<Vec<Change>>,
    #[serde(default)]
    diff: Option<String>,
    #[serde(default)]
    dry_run: Option<bool>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Op {
    Write,
    Edit,
    Delete,
    Move,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    op: Op,
    path: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    old_string: Option<String>,
    #[serde(default)]
    new_string: Option<String>,
    #[serde(default)]
    replace_all: Option<bool>,
    #[serde(default)]
    to: Option<String>,
}

#[async_trait]
impl Tool for ApplyPatchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apply_patch".to_owned(),
            description: "Change several files at once: all of it, or nothing when a part does not fit. Give \
                          `changes`, done in order, or `diff`, a unified diff whose context lines are exactly the \
                          file's."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "changes": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "op": {"type": "string", "enum": ["write", "edit", "delete", "move"]},
                                "path": {"type": "string"},
                                "content": {"type": "string", "description": "write: the whole file"},
                                "old_string": {"type": "string", "description": "edit: as in the edit tool"},
                                "new_string": {"type": "string"},
                                "replace_all": {"type": "boolean"},
                                "to": {"type": "string", "description": "move: the new path"}
                            },
                            "required": ["op", "path"]
                        }
                    },
                    "diff": {"type": "string"},
                    "dry_run": {"type": "boolean"}
                }
            }),
        }
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        self.apply(input, ctx).await.unwrap_or_else(ToolOutput::from)
    }

    fn mutates_files(&self) -> bool {
        true
    }

    fn requires(&self) -> Vec<&'static str> {
        vec!["fs"]
    }
}

impl ApplyPatchTool {
    async fn apply(&self, input: Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolError> {
        let input: Input = parse(input)?;
        let raw_paths = raw_paths(&input).map_err(ToolError::Patch)?;
        if raw_paths.is_empty() {
            return Err(ToolError::Patch("the call names no files to change".to_owned()));
        }
        // Every path once, in one order, so that two calls cannot wait for each other's locks.
        let resolved =
            raw_paths.iter().map(|raw| ctx.guard.resolve(&ctx.cwd, raw)).collect::<Result<BTreeSet<PathBuf>, _>>()?;
        let _locks: Vec<_> = {
            let mut locks = Vec::with_capacity(resolved.len());
            for path in &resolved {
                locks.push(self.locks.lock(path).await);
            }
            locks
        };
        let guard = Arc::clone(&ctx.guard);
        let cwd = ctx.cwd.clone();
        blocking(move || execute(&guard, &cwd, &input)).await
    }
}

/// The paths an `apply_patch` call would touch, without touching the disk. For the controller's
/// workspace and lease checks: every path is treated as one the call writes.
///
/// # Errors
/// The input is not a valid patch, or names no files.
pub fn patch_target_paths(input: &Value) -> Result<Vec<String>, String> {
    if !input.is_object() && !input.is_null() {
        return Err("expected a JSON object with the tool's parameters".to_owned());
    }
    let parsed: Input = serde_json::from_value(input.clone()).map_err(|e| e.to_string())?;
    let paths = raw_paths(&parsed)?;
    if paths.is_empty() {
        return Err("the patch names no files".to_owned());
    }
    Ok(paths)
}

/// Every path named by the parsed input, in order, validating the shape first.
fn raw_paths(input: &Input) -> Result<Vec<String>, String> {
    match (&input.changes, &input.diff) {
        (Some(_), Some(_)) => Err("give exactly one of `changes` and `diff`".to_owned()),
        (None, None) => Err("give one of `changes` and `diff`".to_owned()),
        (Some(changes), None) => {
            if changes.is_empty() {
                return Err("`changes` is empty".to_owned());
            }
            if changes.len() > MAX_CHANGES {
                return Err(format!("at most {MAX_CHANGES} changes in one call"));
            }
            let mut bytes = 0usize;
            let mut paths = Vec::with_capacity(changes.len() * 2);
            for (i, change) in changes.iter().enumerate() {
                validate_change(change).map_err(|e| format!("change {}: {e}", i + 1))?;
                bytes = bytes.saturating_add(change.path.len());
                bytes = bytes.saturating_add(change.to.as_deref().map_or(0, str::len));
                bytes = bytes.saturating_add(change.content.as_deref().map_or(0, str::len));
                bytes = bytes.saturating_add(change.old_string.as_deref().map_or(0, str::len));
                bytes = bytes.saturating_add(change.new_string.as_deref().map_or(0, str::len));
                paths.push(change.path.clone());
                if let Some(to) = &change.to {
                    paths.push(to.clone());
                }
            }
            if bytes > MAX_PATCH_BYTES {
                return Err(format!("the patch is larger than {MAX_PATCH_BYTES} bytes; split it into smaller calls"));
            }
            Ok(paths)
        }
        (None, Some(diff)) => {
            if diff.len() > MAX_PATCH_BYTES {
                return Err(format!("the diff is larger than {MAX_PATCH_BYTES} bytes; split it into smaller calls"));
            }
            let files = parse_diff(diff)?;
            let mut paths = Vec::with_capacity(files.len() * 2);
            for file in &files {
                for path in file.paths() {
                    paths.push(path);
                }
            }
            Ok(paths)
        }
    }
}

fn validate_change(change: &Change) -> Result<(), String> {
    let forbid = |value: &Option<String>, name: &str| -> Result<(), String> {
        if value.is_some() { Err(format!("`{name}` does not go with op={}", op_name(change.op))) } else { Ok(()) }
    };
    if change.path.trim().is_empty() {
        return Err("`path` is empty".to_owned());
    }
    match change.op {
        Op::Write => {
            if change.content.is_none() {
                return Err("op=write needs `content`".to_owned());
            }
            forbid(&change.old_string, "old_string")?;
            forbid(&change.new_string, "new_string")?;
            forbid(&change.to, "to")?;
            if change.replace_all.is_some() {
                return Err("`replace_all` does not go with op=write".to_owned());
            }
        }
        Op::Edit => {
            let old = change.old_string.as_deref().ok_or("op=edit needs `old_string`")?;
            let new = change.new_string.as_deref().ok_or("op=edit needs `new_string`")?;
            if old.is_empty() {
                return Err("`old_string` is empty; use op=write to replace the whole file".to_owned());
            }
            if old == new {
                return Err("`old_string` and `new_string` are the same, so nothing would change".to_owned());
            }
            forbid(&change.content, "content")?;
            forbid(&change.to, "to")?;
        }
        Op::Delete => {
            forbid(&change.content, "content")?;
            forbid(&change.old_string, "old_string")?;
            forbid(&change.new_string, "new_string")?;
            forbid(&change.to, "to")?;
            if change.replace_all.is_some() {
                return Err("`replace_all` does not go with op=delete".to_owned());
            }
        }
        Op::Move => {
            let to = change.to.as_deref().ok_or("op=move needs `to`")?;
            if to.trim().is_empty() {
                return Err("`to` is empty".to_owned());
            }
            forbid(&change.content, "content")?;
            forbid(&change.old_string, "old_string")?;
            forbid(&change.new_string, "new_string")?;
            if change.replace_all.is_some() {
                return Err("`replace_all` does not go with op=move".to_owned());
            }
        }
    }
    Ok(())
}

fn op_name(op: Op) -> &'static str {
    match op {
        Op::Write => "write",
        Op::Edit => "edit",
        Op::Delete => "delete",
        Op::Move => "move",
    }
}

#[cfg(test)]
mod tests;
