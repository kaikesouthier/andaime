//! One scope of a lease: what it names, and whether two of them can name the same.

use super::pattern::{glob_matches, literal_suffix, normalize_path, path_literal_prefix, unsafe_path};
use andaime_core::glob::first_wildcard;
use serde::{Deserialize, Serialize};

/// One parsed scope: a path glob, a named resource, or the universal "any file" scope
/// (a non-research task with an empty `files` list).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Scope {
    Any,
    Path { raw: String, prefix: String, exact: bool },
    Resource { raw: String, name: String },
}

impl Scope {
    /// Parses a raw entry: `resource:<name>` is a Resource; anything else is a path glob.
    /// Same normalization as the legacy lease shapes: trim, `\` -> `/`, strip leading `./`; the
    /// literal prefix (text before `* ? [ {`) is kept, empty string means "any path". A folder or file
    /// named in brackets, such as `[id]`, is no wildcard ([`andaime_core::glob`]).
    #[must_use]
    pub fn of(raw: &str) -> Self {
        let trimmed = raw.trim();
        if let Some(name) = trimmed.strip_prefix("resource:") {
            return Self::Resource { raw: raw.to_owned(), name: name.trim().to_owned() };
        }
        Self::path(raw)
    }

    /// Parses an entry strictly as a path glob (legacy `leases_overlap` semantics).
    pub(super) fn path(raw: &str) -> Self {
        let normalized = normalize_path(raw);
        let end = first_wildcard(&normalized).unwrap_or(normalized.len());
        if end < normalized.len() {
            Self::Path {
                raw: raw.to_owned(),
                prefix: normalized.get(..end).unwrap_or_default().to_owned(),
                exact: false,
            }
        } else if normalized.ends_with('/') || normalized.is_empty() {
            Self::Path { raw: raw.to_owned(), prefix: normalized, exact: false }
        } else {
            Self::Path { raw: raw.to_owned(), prefix: normalized, exact: true }
        }
    }

    /// The entry as declared (for diagnostics and planner/digest text).
    #[must_use]
    pub fn raw(&self) -> &str {
        match self {
            Self::Any => "",
            Self::Path { raw, .. } | Self::Resource { raw, .. } => raw,
        }
    }

    /// Whether this scope names every path: the universal `Any` scope or an empty path entry
    /// (such as `""`, whitespace or `./`, which legacy rows may still carry). A wildcard-only
    /// glob such as `**` or `*.py` is not "any path" here: it is a path pattern whose real
    /// extension can differ, so callers should use the overlap checks for it.
    #[must_use]
    pub fn is_any_path(&self) -> bool {
        match self {
            Self::Any => true,
            // One with a literal part names something.
            Self::Path { raw, prefix, exact: false } => prefix.is_empty() && normalize_path(raw).is_empty(),
            _ => false,
        }
    }

    /// Whether the two scopes can name the same file or resource. Identical results to the
    /// legacy `LeaseShape::overlaps` rules, with named resources added and the empty-path
    /// universal scope made consistent with [`Scope::Any`] (both overlap resources).
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        if self.is_any_path() || other.is_any_path() {
            return true;
        }
        match (self, other) {
            (Self::Any, _) | (_, Self::Any) => true,
            (Self::Resource { name: a, .. }, Self::Resource { name: b, .. }) => a == b,
            (Self::Resource { .. }, Self::Path { .. }) | (Self::Path { .. }, Self::Resource { .. }) => false,
            (Self::Path { prefix: a, exact: ea, .. }, Self::Path { prefix: b, exact: eb, .. }) => match (*ea, *eb) {
                (true, true) => a == b,
                (false, true) => b.starts_with(a.as_str()),
                (true, false) => a.starts_with(b.as_str()),
                (false, false) => a.starts_with(b.as_str()) || b.starts_with(a.as_str()),
            },
        }
    }

    /// Whether the two scopes can name the same file or resource, for **soft write intent**
    /// (merge risk and diagnostics). Conservative: never false when the actual matchers can
    /// match the same path. It proves disjointness where safe: an exact path is tested with
    /// the same matcher as [`Scope::allows_path`] (so an exact file outside a glob's suffix or
    /// directory is disjoint), unequal literal prefixes are disjoint, and two globs whose
    /// literal suffixes cannot both end a path are disjoint. It deliberately assumes globset's
    /// default semantics, where `*` and `?` can cross `/` (the same semantics `allows_path`
    /// and `PathRules` use), so `tests/*.py` still overlaps `tests/sub/a.py`.
    #[must_use]
    pub fn write_overlap(&self, other: &Self) -> bool {
        if self.is_any_path() || other.is_any_path() {
            return true;
        }
        match (self, other) {
            (Self::Any, _) | (_, Self::Any) => true,
            (Self::Resource { name: a, .. }, Self::Resource { name: b, .. }) => a == b,
            (Self::Resource { .. }, Self::Path { .. }) | (Self::Path { .. }, Self::Resource { .. }) => false,
            (Self::Path { prefix: a, .. }, Self::Path { prefix: b, .. }) => {
                // Whatever one of them names begins with its literal part. Nearly all pairs end here, and there are
                // many: every pass of the dispatcher and the gate compares each open task with all the others. Seen
                // live: taking both paths apart first was more than half of what the controller did all day.
                (a.starts_with(b.as_str()) || b.starts_with(a.as_str())) && self.may_share(other)
            }
        }
    }

    /// [`Scope::write_overlap`] of two paths, looked at closely.
    pub(super) fn may_share(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Path { raw: a_raw, exact: a_exact, .. }, Self::Path { raw: b_raw, exact: b_exact, .. }) => {
                let a_norm = normalize_path(a_raw);
                let b_norm = normalize_path(b_raw);
                if unsafe_path(&a_norm) || unsafe_path(&b_norm) {
                    return self.overlaps(other);
                }
                if *a_exact && *b_exact {
                    return a_norm == b_norm;
                }
                if *a_exact {
                    return other.allows_path(&a_norm);
                }
                if *b_exact {
                    return self.allows_path(&b_norm);
                }
                let (a_prefix, b_prefix) = (path_literal_prefix(&a_norm), path_literal_prefix(&b_norm));
                if !(a_prefix.starts_with(b_prefix) || b_prefix.starts_with(a_prefix)) {
                    return false;
                }
                match (literal_suffix(&a_norm), literal_suffix(&b_norm)) {
                    // A matched path must end with each literal suffix; if neither suffix ends
                    // the other, no path can end with both.
                    (Some(a), Some(b)) => a.ends_with(b) || b.ends_with(a),
                    _ => true,
                }
            }
            _ => self.overlaps(other),
        }
    }

    /// True when every path/resource this scope can name is also named by `old`.
    /// Conservative for globs: a new exact path must match `old` by the same matcher
    /// [`Scope::allows_path`] uses; a new non-exact scope must be identical to `old`, or `old`
    /// must be `Any` or an unconstrained directory prefix (`src/` or `src/**`).
    #[must_use]
    pub fn subset_of(&self, old: &Self) -> bool {
        match (self, old) {
            (_, Self::Any) => true,
            (Self::Any, _) => false,
            (Self::Resource { name: a, .. }, Self::Resource { name: b, .. }) => a == b,
            (Self::Resource { .. }, Self::Path { .. }) | (Self::Path { .. }, Self::Resource { .. }) => false,
            (Self::Path { raw: new_raw, exact: new_exact, .. }, Self::Path { raw: old_raw, .. }) => {
                let new_norm = normalize_path(new_raw);
                let old_norm = normalize_path(old_raw);
                if unsafe_path(&new_norm) || unsafe_path(&old_norm) {
                    return false;
                }
                if *new_exact {
                    old.allows_path(&new_norm)
                } else if new_norm == old_norm {
                    true
                } else if let Some(base) = unconstrained_dir_prefix(old) {
                    new_norm.starts_with(base.as_str())
                } else {
                    false
                }
            }
        }
    }

    /// Whether a concrete changed file is allowed by this scope (finish check, `PathRules`):
    /// globs match with globset after the same normalization; a trailing-slash directory prefix
    /// allows every file under it; `Any` allows every file; resources name no path. Unsafe
    /// concrete paths (absolute or with a `..` component) never match.
    #[must_use]
    pub fn allows_path(&self, path: &str) -> bool {
        let path = normalize_path(path);
        if unsafe_path(&path) {
            return false;
        }
        match self {
            Self::Any => true,
            Self::Resource { .. } => false,
            Self::Path { raw, exact, .. } => {
                let pattern = normalize_path(raw);
                if *exact {
                    return path == pattern;
                }
                if pattern.is_empty() {
                    return true;
                }
                if first_wildcard(&pattern).is_none() && pattern.ends_with('/') {
                    return path.starts_with(pattern.as_str());
                }
                // Whatever the pattern matches starts with its literal part, which most paths do not.
                path.starts_with(path_literal_prefix(&pattern)) && glob_matches(&pattern, &path)
            }
        }
    }
}

/// The normalized prefix when `scope` is an unconstrained directory scope: a directory ending
/// in `/` (no wildcards) or an exact `<prefix>/**` subtree. `None` for suffix-bearing globs
/// such as `src/*.rs` or `docs/research/*.md`.
fn unconstrained_dir_prefix(scope: &Scope) -> Option<String> {
    let Scope::Path { raw, exact: false, .. } = scope else { return None };
    let normalized = normalize_path(raw);
    if normalized.is_empty() {
        return Some(normalized);
    }
    let end = first_wildcard(&normalized).unwrap_or(normalized.len());
    if end == normalized.len() {
        return normalized.ends_with('/').then_some(normalized);
    }
    let prefix = normalized.get(..end)?;
    (normalized == format!("{prefix}**") && (prefix.is_empty() || prefix.ends_with('/'))).then(|| prefix.to_owned())
}
