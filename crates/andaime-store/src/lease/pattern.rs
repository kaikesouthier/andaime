//! Paths and globs as text: how they are written one way, what of them is literal, and what they match.

use andaime_core::glob::{escape_names, first_wildcard};
use globset::{Glob, GlobMatcher};
use std::collections::HashMap;
use std::sync::{LazyLock, PoisonError, RwLock};

/// The most compiled globs kept: far more than the open tasks of a run declare.
pub(super) const GLOBS_KEPT: usize = 1024;

/// The globs matched lately, compiled; `None` for one that is not valid. Every pass of the
/// dispatcher and the gate compares every open task's lease with the others', and compiling a glob
/// takes a thousand times as long as matching it.
pub(super) static GLOBS: LazyLock<RwLock<HashMap<String, Option<GlobMatcher>>>> = LazyLock::new(RwLock::default);

/// Whether the normalized glob `pattern` matches `path`; an invalid one matches nothing.
pub(super) fn glob_matches(pattern: &str, path: &str) -> bool {
    let answer = |glob: &Option<GlobMatcher>| glob.as_ref().is_some_and(|g| g.is_match(path));
    if let Some(glob) = GLOBS.read().unwrap_or_else(PoisonError::into_inner).get(pattern) {
        return answer(glob);
    }
    let glob = Glob::new(&escape_names(pattern)).ok().map(|g| g.compile_matcher());
    let matches = answer(&glob);
    let mut globs = GLOBS.write().unwrap_or_else(PoisonError::into_inner);
    if globs.len() >= GLOBS_KEPT {
        globs.clear();
    }
    globs.insert(pattern.to_owned(), glob);
    matches
}

/// The part of a glob before its first wildcard (kept with the legacy normalization).
#[must_use]
pub fn literal_prefix(glob: &str) -> &str {
    let glob = glob.trim().trim_start_matches("./");
    let end = first_wildcard(glob).unwrap_or(glob.len());
    glob.get(..end).unwrap_or(glob)
}

/// The literal prefix of an already normalized path pattern.
pub(super) fn path_literal_prefix(normalized: &str) -> &str {
    let end = first_wildcard(normalized).unwrap_or(normalized.len());
    normalized.get(..end).unwrap_or(normalized)
}

/// The literal suffix after the last wildcard of a normalized path pattern, when it is safe to
/// reason about: braces and character classes are ignored (their trailing text is not literal),
/// and a pattern with no wildcard or ending at a wildcard has no fixed suffix. Any path matched
/// by the pattern must end with the returned text (globset's `*`/`?` may cross `/`, but the
/// literal text after the last wildcard is fixed either way).
pub(super) fn literal_suffix(normalized: &str) -> Option<&str> {
    if normalized.contains(['[', ']', '{', '}']) {
        return None;
    }
    let last = normalized.rfind(['*', '?'])?;
    let suffix = normalized.get(last + 1..)?;
    (!suffix.is_empty()).then_some(suffix)
}

/// Trim, `\` -> `/`, and strip repeated leading `./`.
pub(super) fn normalize_path(raw: &str) -> String {
    let mut path = raw.trim().replace('\\', "/");
    while path.starts_with("./") {
        path.drain(..2);
    }
    path
}

/// Whether a normalized path leaves the workspace or names a parent component: absolute paths,
/// drive/home prefixes or any `..` segment.
pub(super) fn unsafe_path(normalized: &str) -> bool {
    normalized.starts_with('/')
        || normalized.starts_with('~')
        || normalized.as_bytes().get(1) == Some(&b':')
        || normalized.split('/').any(|segment| segment == "..")
}
