//! The changes are written, taken back when one of them fails, and told in a few lines.

use super::prepare::{PreparedKind, PreparedOp, prepare};
use super::{Input, MAX_LISTED};
use crate::PathGuard;
use crate::beneath::Target;
use crate::error::ToolError;
use crate::text::plural;
use andaime_core::ToolOutput;
use serde_json::{Value, json};
use std::fs::Permissions;
use std::path::{Path, PathBuf};

pub(super) fn execute(guard: &PathGuard, cwd: &Path, input: &Input) -> Result<ToolOutput, ToolError> {
    let dry_run = input.dry_run.unwrap_or(false);
    let ops = prepare(guard, cwd, input)?;
    if ops.is_empty() {
        return Err(ToolError::Patch("the call names no files to change".to_owned()));
    }
    let summary = render_summary(&ops, dry_run);
    let meta = outcomes_metadata(&ops, dry_run);
    if !dry_run {
        apply_prepared(guard, &ops).map_err(ToolError::Patch)?;
    }
    Ok(ToolOutput::ok(summary).with_metadata(meta))
}

// ---- applying with rollback ----------------------------------------------------------------------

enum Undo {
    Restore { path: PathBuf, shown: String, bytes: Vec<u8>, permissions: Option<Permissions> },
    Remove { path: PathBuf, shown: String },
}

pub(super) fn apply_prepared(guard: &PathGuard, ops: &[PreparedOp]) -> Result<(), String> {
    let mut undo: Vec<Undo> = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        if let Err(error) = apply_one(guard, op, &mut undo) {
            let message = format!("change {} ({}) failed: {error}", i + 1, op.shown);
            return Err(match rollback(guard, undo) {
                Ok(()) => format!("{message}; all earlier changes were rolled back"),
                Err(rollback_error) => format!("{message}; rollback also failed: {rollback_error}"),
            });
        }
    }
    Ok(())
}

fn apply_one(guard: &PathGuard, op: &PreparedOp, undo: &mut Vec<Undo>) -> Result<(), String> {
    match op.kind {
        PreparedKind::Write | PreparedKind::Edit => {
            let target = Target::new(guard, &op.path, true).map_err(|e| io_message("write", &op.shown, e))?;
            target.replace(&op.bytes, op.permissions.clone()).map_err(|e| io_message("write", &op.shown, e))?;
            if op.existed {
                let bytes = op.original.clone().unwrap_or_default();
                undo.push(Undo::Restore {
                    path: op.path.clone(),
                    shown: op.shown.clone(),
                    bytes,
                    permissions: op.permissions.clone(),
                });
            } else {
                undo.push(Undo::Remove { path: op.path.clone(), shown: op.shown.clone() });
            }
            Ok(())
        }
        PreparedKind::Delete => {
            let target = Target::new(guard, &op.path, false).map_err(|e| io_message("delete", &op.shown, e))?;
            target.remove().map_err(|e| io_message("delete", &op.shown, e))?;
            undo.push(Undo::Restore {
                path: op.path.clone(),
                shown: op.shown.clone(),
                bytes: op.original.clone().unwrap_or_default(),
                permissions: op.permissions.clone(),
            });
            Ok(())
        }
        PreparedKind::Move => {
            let (to, to_shown) =
                op.target.as_ref().ok_or_else(|| format!("move of {} has no destination", op.shown))?;
            let dest = Target::new(guard, to, true).map_err(|e| io_message("move", to_shown, e))?;
            if dest.metadata().map_err(|e| io_message("move", to_shown, e))?.is_some() {
                return Err(format!("{to_shown} already exists"));
            }
            dest.replace(&op.bytes, op.permissions.clone()).map_err(|e| io_message("write", to_shown, e))?;
            undo.push(Undo::Remove { path: to.clone(), shown: to_shown.clone() });
            let source = Target::new(guard, &op.path, false).map_err(|e| io_message("move", &op.shown, e))?;
            source.remove().map_err(|e| io_message("move", &op.shown, e))?;
            undo.push(Undo::Restore {
                path: op.path.clone(),
                shown: op.shown.clone(),
                bytes: op.original.clone().unwrap_or_default(),
                permissions: op.permissions.clone(),
            });
            Ok(())
        }
    }
}

fn io_message(op: &'static str, shown: &str, error: std::io::Error) -> String {
    match ToolError::io(op, shown, error) {
        ToolError::NotFound(_) => format!("{shown} does not exist"),
        ToolError::PermissionDenied { .. } => format!("permission denied: cannot {op} {shown}"),
        ToolError::Io { source, .. } => format!("cannot {op} {shown}: {source}"),
        other => other.to_string(),
    }
}

fn rollback(guard: &PathGuard, undo: Vec<Undo>) -> Result<(), String> {
    let mut problems = Vec::new();
    for entry in undo.into_iter().rev() {
        match entry {
            Undo::Restore { path, shown, bytes, permissions } => {
                let done = Target::new(guard, &path, true).and_then(|t| t.replace(&bytes, permissions));
                if let Err(e) = done {
                    problems.push(format!("could not restore {shown}: {e}"));
                }
            }
            Undo::Remove { path, shown } => {
                let done = match Target::new(guard, &path, false) {
                    Ok(target) => target.remove(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                };
                if let Err(e) = done {
                    problems.push(format!("could not remove {shown}: {e}"));
                }
            }
        }
    }
    if problems.is_empty() { Ok(()) } else { Err(problems.join("; ")) }
}

// ---- reporting ------------------------------------------------------------------------------------

fn verb(op: &PreparedOp) -> &'static str {
    match op.kind {
        PreparedKind::Write if op.existed => "updated",
        PreparedKind::Write => "created",
        PreparedKind::Edit => "edited",
        PreparedKind::Delete => "deleted",
        PreparedKind::Move => "moved",
    }
}

fn op_name_of(op: &PreparedOp) -> &'static str {
    match op.kind {
        PreparedKind::Write => "write",
        PreparedKind::Edit => "edit",
        PreparedKind::Delete => "delete",
        PreparedKind::Move => "move",
    }
}

fn render_summary(ops: &[PreparedOp], dry_run: bool) -> String {
    let header = if dry_run {
        format!("Dry run: would apply {}:", plural(ops.len(), "change"))
    } else {
        format!("Applied {}:", plural(ops.len(), "change"))
    };
    let mut lines = vec![header];
    for (i, op) in ops.iter().take(MAX_LISTED).enumerate() {
        let stats = format!("(+{} -{})", op.stats.added, op.stats.removed);
        match &op.target {
            Some((_, to)) => lines.push(format!("{}. {} {} -> {to} {stats}", i + 1, verb(op), op.shown)),
            None => lines.push(format!("{}. {} {} {stats}", i + 1, verb(op), op.shown)),
        }
    }
    if ops.len() > MAX_LISTED {
        lines.push(format!("... and {} more", ops.len() - MAX_LISTED));
    }
    lines.join("\n")
}

fn outcomes_metadata(ops: &[PreparedOp], dry_run: bool) -> Value {
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut files = Vec::with_capacity(ops.len());
    for op in ops {
        added = added.saturating_add(op.stats.added);
        removed = removed.saturating_add(op.stats.removed);
        let mut entry = json!({
            "path": op.path.display().to_string(),
            "shown": op.shown,
            "op": op_name_of(op),
            "status": verb(op),
            "added": op.stats.added,
            "removed": op.stats.removed,
        });
        if let (Some((to, to_shown)), Some(map)) = (&op.target, entry.as_object_mut()) {
            map.insert("to".to_owned(), json!(to.display().to_string()));
            map.insert("to_shown".to_owned(), json!(to_shown));
        }
        files.push(entry);
    }
    json!({
        "dry_run": dry_run,
        "count": ops.len(),
        "added": added,
        "removed": removed,
        "files": files,
    })
}

pub(super) fn shorten(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push_str("...");
    }
    out
}
