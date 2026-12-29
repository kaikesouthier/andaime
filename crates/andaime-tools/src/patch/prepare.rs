//! Every change is read and checked in memory before the first file is touched.

mod change;
mod diffed;

use super::Input;
use super::diff::parse_diff;
use crate::PathGuard;
use crate::beneath::{Opened, Target};
use crate::diff::LineStats;
use crate::edit::MAX_EDIT_BYTES;
use crate::error::ToolError;
use crate::fsutil::looks_binary;
use change::prepare_change;
use diffed::prepare_diff_file;
use std::collections::HashSet;
use std::fs::Permissions;
use std::io::Read as _;
use std::path::{Path, PathBuf};

// ---- preparing changes ---------------------------------------------------------------------------

pub(super) struct PreparedOp {
    pub(super) kind: PreparedKind,
    pub(super) path: PathBuf,
    pub(super) shown: String,
    pub(super) target: Option<(PathBuf, String)>,
    pub(super) bytes: Vec<u8>,
    pub(super) original: Option<Vec<u8>>,
    pub(super) permissions: Option<Permissions>,
    pub(super) existed: bool,
    pub(super) stats: LineStats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PreparedKind {
    Write,
    Edit,
    Delete,
    Move,
}

pub(super) fn prepare(guard: &PathGuard, cwd: &Path, input: &Input) -> Result<Vec<PreparedOp>, ToolError> {
    match (&input.changes, &input.diff) {
        (Some(changes), None) => {
            let mut ops = Vec::with_capacity(changes.len());
            for (i, change) in changes.iter().enumerate() {
                let op = prepare_change(guard, cwd, change, &mut ops).map_err(|e| contextual(i + 1, e))?;
                ops.extend(op);
            }
            reject_duplicates(&ops)?;
            Ok(ops)
        }
        (None, Some(diff)) => {
            let files = parse_diff(diff).map_err(ToolError::Patch)?;
            let mut ops = Vec::with_capacity(files.len());
            for file in &files {
                ops.push(prepare_diff_file(guard, cwd, file)?);
            }
            reject_duplicates(&ops)?;
            Ok(ops)
        }
        _ => Err(ToolError::Patch("give exactly one of `changes` and `diff`".to_owned())),
    }
}

fn contextual(index: usize, error: ToolError) -> ToolError {
    match error {
        ToolError::Patch(message) => ToolError::Patch(format!("change {index}: {message}")),
        other => other,
    }
}

fn reject_duplicates(ops: &[PreparedOp]) -> Result<(), ToolError> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for op in ops {
        let mut paths = vec![op.path.clone()];
        if let Some((to, _)) = &op.target {
            paths.push(to.clone());
        }
        for path in paths {
            if !seen.insert(path) {
                return Err(ToolError::Patch(format!(
                    "{} is named more than once; combine its changes into one operation",
                    op.shown
                )));
            }
        }
    }
    Ok(())
}

/// The content and the permissions of the file a change needs to be there, and to be writable.
fn read_writable(guard: &PathGuard, path: &Path, shown: &str) -> Result<(Vec<u8>, Permissions), ToolError> {
    let (original, permissions) =
        read_existing(guard, path, shown)?.ok_or_else(|| ToolError::NotFound(shown.to_owned()))?;
    if permissions.readonly() {
        return Err(ToolError::ReadOnly(shown.to_owned()));
    }
    Ok((original, permissions))
}

/// Refuses to move `shown` to a name that cannot be made, or that something has already.
fn free_name(guard: &PathGuard, to: &Path, to_raw: &str, shown: &str) -> Result<(), ToolError> {
    PathGuard::new_name(to, to_raw)?;
    if read_existing(guard, to, to_raw)?.is_some() {
        return Err(ToolError::Patch(format!("{to_raw} already exists, so {shown} cannot be moved there")));
    }
    Ok(())
}

fn check_size(shown: &str, size: usize) -> Result<(), ToolError> {
    let size_limit = u64::try_from(size).unwrap_or(u64::MAX);
    if size_limit > MAX_EDIT_BYTES {
        Err(ToolError::TooLarge { path: shown.to_owned(), size: size_limit, max: MAX_EDIT_BYTES })
    } else {
        Ok(())
    }
}

fn text_of(bytes: &[u8], shown: &str) -> Result<String, ToolError> {
    if looks_binary(bytes) {
        return Err(ToolError::Binary(shown.to_owned()));
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| ToolError::NotUtf8(shown.to_owned()))
}

/// Reads an existing regular file, `None` when it (or a parent) is missing. Refuses directories,
/// special files and files over the edit limit.
fn read_existing(guard: &PathGuard, path: &Path, shown: &str) -> Result<Option<(Vec<u8>, Permissions)>, ToolError> {
    let target = match Target::new(guard, path, false) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ToolError::io("read", shown, e)),
    };
    let meta = match target.metadata() {
        Ok(Some(meta)) => meta,
        Ok(None) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ToolError::io("read", shown, e)),
    };
    if meta.is_dir() {
        return Err(ToolError::IsDir { path: shown.to_owned(), hint: "pass the path of a file" });
    }
    if !meta.is_file() {
        return Err(ToolError::NotFile(shown.to_owned()));
    }
    if meta.len() > MAX_EDIT_BYTES {
        return Err(ToolError::TooLarge { path: shown.to_owned(), size: meta.len(), max: MAX_EDIT_BYTES });
    }
    let (mut file, meta) = match target.open().map_err(|e| ToolError::io("read", shown, e))? {
        Opened::File(file, meta) => (file, meta),
        Opened::Dir => return Err(ToolError::IsDir { path: shown.to_owned(), hint: "pass the path of a file" }),
        Opened::Other => return Err(ToolError::NotFile(shown.to_owned())),
    };
    let mut bytes = Vec::new();
    file.by_ref().take(MAX_EDIT_BYTES + 1).read_to_end(&mut bytes).map_err(|e| ToolError::io("read", shown, e))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_EDIT_BYTES {
        return Err(ToolError::TooLarge {
            path: shown.to_owned(),
            size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            max: MAX_EDIT_BYTES,
        });
    }
    Ok(Some((bytes, meta.permissions())))
}
