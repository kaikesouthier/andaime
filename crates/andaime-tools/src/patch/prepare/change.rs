//! What one of the `changes` of a call does to its file.

use super::{PreparedKind, PreparedOp, check_size, free_name, read_existing, read_writable, text_of};
use crate::PathGuard;
use crate::diff::{LineStats, line_stats};
use crate::edit::plan as plan_edit;
use crate::error::ToolError;
use crate::patch::{Change, Op, validate_change};
use std::path::{Path, PathBuf};

/// Edits the new content of `op`, which writes or edits the file already.
fn edit_again(op: &mut PreparedOp, change: &Change) -> Result<(), ToolError> {
    let (old, new) =
        (change.old_string.as_deref().unwrap_or_default(), change.new_string.as_deref().unwrap_or_default());
    let text = text_of(&op.bytes, &op.shown)?;
    let plan = plan_edit(&text, old, new, change.replace_all.unwrap_or(false), &op.shown)?;
    check_size(&op.shown, plan.text.len())?;
    let before = op.original.as_deref().map(String::from_utf8_lossy);
    op.stats = line_stats(before.as_deref(), Some(plan.text.as_str()));
    op.bytes = plan.text.into_bytes();
    Ok(())
}

/// What `change` does to its file; `None` when it was added to the operation of `earlier` that
/// changes the same file.
pub(super) fn prepare_change(
    guard: &PathGuard,
    cwd: &Path,
    change: &Change,
    earlier: &mut [PreparedOp],
) -> Result<Option<PreparedOp>, ToolError> {
    validate_change(change).map_err(ToolError::Patch)?;
    let path = guard.resolve(cwd, &change.path)?;
    if change.op == Op::Edit
        && let Some(op) =
            earlier.iter_mut().find(|op| op.path == path && matches!(op.kind, PreparedKind::Write | PreparedKind::Edit))
    {
        return edit_again(op, change).map(|()| None);
    }
    let first = match change.op {
        Op::Write => write(guard, change, path),
        Op::Edit => edit(guard, change, path),
        Op::Delete => delete(guard, change, path),
        Op::Move => rename(guard, cwd, change, path),
    };
    first.map(Some)
}

fn write(guard: &PathGuard, change: &Change, path: PathBuf) -> Result<PreparedOp, ToolError> {
    let shown = change.path.clone();
    let content = change.content.clone().unwrap_or_default();
    let bytes = content.as_bytes().to_vec();
    check_size(&shown, bytes.len())?;
    PathGuard::new_name(&path, &shown)?;
    let existing = read_existing(guard, &path, &shown)?;
    if existing.as_ref().is_some_and(|(_, perms)| perms.readonly()) {
        return Err(ToolError::ReadOnly(shown));
    }
    let (original, permissions, existed) = match existing {
        Some((bytes, perms)) => (Some(bytes), Some(perms), true),
        None => (None, None, false),
    };
    let old_text = original.as_deref().map(String::from_utf8_lossy);
    let stats = line_stats(old_text.as_deref(), Some(content.as_str()));
    Ok(PreparedOp {
        kind: PreparedKind::Write,
        path,
        shown,
        target: None,
        bytes,
        original,
        permissions,
        existed,
        stats,
    })
}

fn edit(guard: &PathGuard, change: &Change, path: PathBuf) -> Result<PreparedOp, ToolError> {
    let shown = change.path.clone();
    let new_text = change.new_string.clone().unwrap_or_default();
    let old_string = change.old_string.clone().unwrap_or_default();
    check_size(&shown, new_text.len())?;
    let (original, permissions) = read_writable(guard, &path, &shown)?;
    let text = text_of(&original, &shown)?;
    let plan = plan_edit(&text, &old_string, &new_text, change.replace_all.unwrap_or(false), &shown)?;
    check_size(&shown, plan.text.len())?;
    let stats = line_stats(Some(text.as_str()), Some(plan.text.as_str()));
    Ok(PreparedOp {
        kind: PreparedKind::Edit,
        path,
        shown,
        target: None,
        bytes: plan.text.into_bytes(),
        original: Some(original),
        permissions: Some(permissions),
        existed: true,
        stats,
    })
}

fn delete(guard: &PathGuard, change: &Change, path: PathBuf) -> Result<PreparedOp, ToolError> {
    let shown = change.path.clone();
    let (original, permissions) = read_writable(guard, &path, &shown)?;
    let old_text = String::from_utf8_lossy(&original);
    let stats = line_stats(Some(old_text.as_ref()), None);
    Ok(PreparedOp {
        kind: PreparedKind::Delete,
        path,
        shown,
        target: None,
        bytes: Vec::new(),
        original: Some(original),
        permissions: Some(permissions),
        existed: true,
        stats,
    })
}

fn rename(guard: &PathGuard, cwd: &Path, change: &Change, path: PathBuf) -> Result<PreparedOp, ToolError> {
    let shown = change.path.clone();
    let to_raw = change.to.clone().unwrap_or_default();
    let to = guard.resolve(cwd, &to_raw)?;
    if to == path {
        return Err(ToolError::Patch(format!("move source and destination are both {to_raw}")));
    }
    let (original, permissions) = read_writable(guard, &path, &shown)?;
    free_name(guard, &to, &to_raw, &shown)?;
    Ok(PreparedOp {
        kind: PreparedKind::Move,
        path,
        shown,
        target: Some((to, to_raw)),
        bytes: original.clone(),
        original: Some(original),
        permissions: Some(permissions),
        existed: true,
        stats: LineStats::default(),
    })
}
