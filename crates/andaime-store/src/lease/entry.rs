//! What a task may write in the fields of its lease.

use super::Scope;
use super::pattern::{normalize_path, unsafe_path};
use andaime_core::glob::escape_names;
use globset::Glob;

/// Parses and validates one entry for `field` (`files`, `exclusive`, `reads`):
/// - `files` and `reads` accept path globs only (`resource:` is an error; `reads` names paths,
///   not resources);
/// - `exclusive` accepts path globs (valid via globset, like `PathRules`) or `resource:<name>`
///   with a name of 1..=256 characters, no whitespace or control characters.
///
/// # Errors
/// The entry is not valid for the field; the message names the field and entry. Empty or
/// whitespace-only entries are refused: they would silently become the universal any-path
/// scope (legacy stored rows with them still parse conservatively in [`Scope::of`]).
pub fn valid_entry(field: &str, raw: &str) -> Result<Scope, String> {
    if !matches!(field, "files" | "reads" | "exclusive") {
        return Err(format!("unknown lease field `{field}`"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "`{field}` entry {raw:?} is empty: give a relative path inside the workspace (or `resource:<name>` \
             for `exclusive`)"
        ));
    }
    match field {
        "files" => {
            if trimmed.starts_with("resource:") {
                return Err(format!(
                    "`files` entry {raw:?} is not a path: `files` names paths; put shared resources in `exclusive`"
                ));
            }
            validate_glob(field, raw)?;
            Ok(Scope::of(raw))
        }
        "reads" => {
            if trimmed.starts_with("resource:") {
                return Err(format!("`reads` entry {raw:?}: reads name paths, not resources"));
            }
            validate_glob(field, raw)?;
            Ok(Scope::of(raw))
        }
        "exclusive" => {
            if let Some(name) = trimmed.strip_prefix("resource:") {
                let chars = name.chars().count();
                if chars == 0 || chars > 256 || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    return Err(format!(
                        "`exclusive` entry {raw:?} is not a valid resource: use `resource:<name>` with 1 to 256 \
                         characters and no whitespace or control characters"
                    ));
                }
                return Ok(Scope::of(raw));
            }
            validate_glob(field, raw)?;
            Ok(Scope::of(raw))
        }
        _ => Err(format!("unknown lease field `{field}`")),
    }
}

fn validate_glob(field: &str, raw: &str) -> Result<(), String> {
    let normalized = normalize_path(raw);
    if unsafe_path(&normalized) {
        return Err(format!(
            "`{field}` entry {raw:?} must be a relative path inside the workspace without `..` components"
        ));
    }
    Glob::new(&escape_names(&normalized))
        .map(drop)
        .map_err(|e| format!("`{field}` entry {raw:?} is not a valid glob: {e}"))
}
