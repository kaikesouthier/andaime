//! What a diff does to one of its files.

use super::{PreparedKind, PreparedOp, check_size, free_name, read_existing, read_writable, text_of};
use crate::PathGuard;
use crate::diff::{LineStats, line_stats};
use crate::error::ToolError;
use crate::patch::diff::{DiffFile, DiffKind};
use crate::patch::hunks::apply_hunks;
use std::path::Path;

pub(super) fn prepare_diff_file(guard: &PathGuard, cwd: &Path, file: &DiffFile) -> Result<PreparedOp, ToolError> {
    match file.kind {
        DiffKind::Create => create(guard, cwd, file),
        DiffKind::Update => update(guard, cwd, file),
        DiffKind::Delete => delete(guard, cwd, file),
        DiffKind::Move => rename(guard, cwd, file),
    }
}

fn create(guard: &PathGuard, cwd: &Path, file: &DiffFile) -> Result<PreparedOp, ToolError> {
    let shown = file.to.clone().ok_or_else(|| ToolError::Patch("a new file has no path".to_owned()))?;
    let path = guard.resolve(cwd, &shown)?;
    PathGuard::new_name(&path, &shown)?;
    if read_existing(guard, &path, &shown)?.is_some() {
        return Err(ToolError::Patch(format!("{shown} already exists; edit or write it instead")));
    }
    if file.hunks.iter().any(|h| h.old_count != 0) {
        return Err(ToolError::Patch(format!("the diff creating {shown} expects old lines in an empty file")));
    }
    let text = apply_hunks("", &file.hunks, true).map_err(ToolError::Patch)?;
    check_size(&shown, text.len())?;
    let stats = line_stats(None, Some(text.as_str()));
    Ok(PreparedOp {
        kind: PreparedKind::Write,
        path,
        shown,
        target: None,
        bytes: text.into_bytes(),
        original: None,
        permissions: None,
        existed: false,
        stats,
    })
}

fn update(guard: &PathGuard, cwd: &Path, file: &DiffFile) -> Result<PreparedOp, ToolError> {
    let shown = file.from.clone().ok_or_else(|| ToolError::Patch("an update has no path".to_owned()))?;
    let path = guard.resolve(cwd, &shown)?;
    let (original, permissions) = read_writable(guard, &path, &shown)?;
    let (bytes, stats) = patched(&original, file, &shown)?;
    Ok(PreparedOp {
        kind: PreparedKind::Edit,
        path,
        shown,
        target: None,
        bytes,
        original: Some(original),
        permissions: Some(permissions),
        existed: true,
        stats,
    })
}

fn delete(guard: &PathGuard, cwd: &Path, file: &DiffFile) -> Result<PreparedOp, ToolError> {
    let shown = file.from.clone().ok_or_else(|| ToolError::Patch("a deletion has no path".to_owned()))?;
    let path = guard.resolve(cwd, &shown)?;
    let (original, permissions) = read_writable(guard, &path, &shown)?;
    if !file.hunks.is_empty() {
        let old_text = text_of(&original, &shown)?;
        let left = apply_hunks(&old_text, &file.hunks, false).map_err(ToolError::Patch)?;
        if !left.is_empty() {
            return Err(ToolError::Patch(format!("the diff deleting {shown} leaves lines behind")));
        }
    }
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

fn rename(guard: &PathGuard, cwd: &Path, file: &DiffFile) -> Result<PreparedOp, ToolError> {
    let shown = file.from.clone().ok_or_else(|| ToolError::Patch("a rename has no source path".to_owned()))?;
    let to_raw = file.to.clone().ok_or_else(|| ToolError::Patch("a rename has no destination path".to_owned()))?;
    let path = guard.resolve(cwd, &shown)?;
    let to = guard.resolve(cwd, &to_raw)?;
    if path == to {
        return Err(ToolError::Patch(format!("rename source and destination are both {to_raw}")));
    }
    let (original, permissions) = read_writable(guard, &path, &shown)?;
    free_name(guard, &to, &to_raw, &shown)?;
    let (bytes, stats) = if file.hunks.is_empty() {
        (original.clone(), LineStats::default())
    } else {
        patched(&original, file, &shown)?
    };
    Ok(PreparedOp {
        kind: PreparedKind::Move,
        path,
        shown,
        target: Some((to, to_raw)),
        bytes,
        original: Some(original),
        permissions: Some(permissions),
        existed: true,
        stats,
    })
}

/// The new content of a file whose content was `original`.
fn patched(original: &[u8], file: &DiffFile, shown: &str) -> Result<(Vec<u8>, LineStats), ToolError> {
    let old_text = text_of(original, shown)?;
    let new_text = apply_hunks(&old_text, &file.hunks, false).map_err(ToolError::Patch)?;
    check_size(shown, new_text.len())?;
    let stats = line_stats(Some(old_text.as_str()), Some(new_text.as_str()));
    Ok((new_text.into_bytes(), stats))
}
