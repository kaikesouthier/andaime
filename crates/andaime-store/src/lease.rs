//! The lease algebra: scopes, effective leases, hard conflicts, merge risk and monotonic
//! subset checks. Pure and shared by the store (transactional lease edits) and the controller
//! (the occupancy oracle, dispatch and the finish check).

use crate::tasks::{LeaseMode, TaskData, TaskRow};
use andaime_core::glob::{escape_names, first_wildcard};
use globset::{Glob, GlobMatcher};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{LazyLock, PoisonError, RwLock};

/// How a run treats a task's declared write files (`[project] lease_model`). The default keeps
/// today's serial behavior.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeasePolicy {
    /// Every task is enforced as `serial`, exactly as before. This is also the kill switch:
    /// a stored `lease_mode = "optimistic"` is serialized while the policy is legacy.
    #[default]
    Legacy,
    /// A task's `lease_mode` decides (`serial` default for rows that never opted in).
    Optimistic,
}

impl LeasePolicy {
    /// The configuration name of this policy.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Optimistic => "optimistic",
        }
    }

    /// The mode of a task whose maker says nothing about it.
    #[must_use]
    pub fn mode(self) -> LeaseMode {
        match self {
            Self::Legacy => LeaseMode::Serial,
            Self::Optimistic => LeaseMode::Optimistic,
        }
    }
}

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
    fn path(raw: &str) -> Self {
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
    fn may_share(&self, other: &Self) -> bool {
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

/// The most compiled globs kept: far more than the open tasks of a run declare.
const GLOBS_KEPT: usize = 1024;

/// The globs matched lately, compiled; `None` for one that is not valid. Every pass of the
/// dispatcher and the gate compares every open task's lease with the others', and compiling a glob
/// takes a thousand times as long as matching it.
static GLOBS: LazyLock<RwLock<HashMap<String, Option<GlobMatcher>>>> = LazyLock::new(RwLock::default);

/// Whether the normalized glob `pattern` matches `path`; an invalid one matches nothing.
fn glob_matches(pattern: &str, path: &str) -> bool {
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
fn path_literal_prefix(normalized: &str) -> &str {
    let end = first_wildcard(normalized).unwrap_or(normalized.len());
    normalized.get(..end).unwrap_or(normalized)
}

/// The literal suffix after the last wildcard of a normalized path pattern, when it is safe to
/// reason about: braces and character classes are ignored (their trailing text is not literal),
/// and a pattern with no wildcard or ending at a wildcard has no fixed suffix. Any path matched
/// by the pattern must end with the returned text (globset's `*`/`?` may cross `/`, but the
/// literal text after the last wildcard is fixed either way).
fn literal_suffix(normalized: &str) -> Option<&str> {
    if normalized.contains(['[', ']', '{', '}']) {
        return None;
    }
    let last = normalized.rfind(['*', '?'])?;
    let suffix = normalized.get(last + 1..)?;
    (!suffix.is_empty()).then_some(suffix)
}

/// Trim, `\` -> `/`, and strip repeated leading `./`.
fn normalize_path(raw: &str) -> String {
    let mut path = raw.trim().replace('\\', "/");
    while path.starts_with("./") {
        path.drain(..2);
    }
    path
}

/// Whether a normalized path leaves the workspace or names a parent component: absolute paths,
/// drive/home prefixes or any `..` segment.
fn unsafe_path(normalized: &str) -> bool {
    normalized.starts_with('/')
        || normalized.starts_with('~')
        || normalized.as_bytes().get(1) == Some(&b':')
        || normalized.split('/').any(|segment| segment == "..")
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

/// The declared lease of one task under a run's policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub mode: LeaseMode,
    /// Research with no `files` and no `exclusive`: never holds, never waits, never conflicts.
    pub read_only: bool,
    /// Hard claims: `exclusive` scopes always, plus `files` when `mode == Serial`.
    pub hard: Vec<Scope>,
    /// Declared write intent: `files` (or `Any`) plus `exclusive`. Used for merge risk and
    /// for the opposite direction of a hard conflict (a waiter's hard claim against a
    /// holder's writes).
    pub writes: Vec<Scope>,
}

impl Lease {
    /// Builds the effective lease of a task's data: `files`/`exclusive` are parsed here;
    /// `policy` decides the effective mode (Legacy -> Serial for every task; Optimistic ->
    /// `data.lease_mode`). Under the optimistic policy a research task's `files` are advisory:
    /// research never commits (its finish goes straight to `Merged`), so they are neither a
    /// hard claim nor merge risk; `exclusive` scopes still hold in either mode. Under Legacy
    /// research keeps its legacy serial behavior.
    ///
    /// A task without `files` may write any. Once it has finished, an optimistic one stands for the
    /// files it changed: the merge gate would have to merge it all alone otherwise.
    #[must_use]
    pub fn of_data(data: &TaskData, kind: &str, policy: LeasePolicy) -> Self {
        let research = kind == "research";
        let advisory_files = research && policy == LeasePolicy::Optimistic;
        let mode = match policy {
            LeasePolicy::Legacy => LeaseMode::Serial,
            LeasePolicy::Optimistic => data.lease_mode,
        };
        let files: Vec<Scope> = if advisory_files || (research && data.files.is_empty()) {
            Vec::new()
        } else {
            let known = mode == LeaseMode::Optimistic && data.files.is_empty();
            match if known { &data.actual_files } else { &data.files } {
                none if none.is_empty() => vec![Scope::Any],
                some => some.iter().map(|s| Scope::of(s)).collect(),
            }
        };
        let exclusives: Vec<Scope> = data.exclusive.iter().map(|s| Scope::of(s)).collect();
        let read_only = research && files.is_empty() && exclusives.is_empty();
        let mut writes = files.clone();
        writes.extend(exclusives.iter().cloned());
        let mut hard = if mode == LeaseMode::Serial { files } else { Vec::new() };
        hard.extend(exclusives);
        Self { mode, read_only, hard, writes }
    }

    /// Whether the task said that it would write `path`. Research claims none of its `files` under
    /// the optimistic policy, but they are still what it said.
    #[must_use]
    pub fn declares_file(data: &TaskData, kind: &str, policy: LeasePolicy, path: &str) -> bool {
        let research = kind == "research";
        let policy = if research { LeasePolicy::Legacy } else { policy };
        (data.files.is_empty() && !research) || Self::of_data(data, kind, policy).allows_file(path)
    }

    /// The effective lease of a stored task row.
    #[must_use]
    pub fn of_task(task: &TaskRow, policy: LeasePolicy) -> Self {
        Self::of_data(&task.data, &task.kind, policy)
    }

    /// Rebuilds a persisted claim's lease. A claim with neither hard nor write scopes is
    /// read-only (a research task with no scopes); any scope keeps it occupying.
    #[must_use]
    pub fn from_claim(claim: &LeaseClaim) -> Self {
        Self {
            mode: claim.mode,
            read_only: claim.hard.is_empty() && claim.writes.is_empty(),
            hard: claim.hard.clone(),
            writes: claim.writes.clone(),
        }
    }

    /// Whether the task declares any lease at all (not read-only).
    #[must_use]
    pub fn declares(&self) -> bool {
        !self.read_only
    }

    /// Whether this lease's write intent includes a scope that names every path (`Any` or an
    /// empty path entry). Read-only leases are never "any write". This is the safe replacement
    /// for treating every empty-prefix glob (such as `*.py`) as universal.
    #[must_use]
    pub fn is_any_write(&self) -> bool {
        !self.read_only && self.writes.iter().any(Scope::is_any_path)
    }

    /// Whether the two leases' write intents may name the same file or resource, using the
    /// refined soft-overlap test [`Scope::write_overlap`]. Read-only leases and empty write
    /// intents never overlap.
    #[must_use]
    pub fn write_overlap(&self, other: &Lease) -> bool {
        if self.read_only || other.read_only || self.writes.is_empty() || other.writes.is_empty() {
            return false;
        }
        self.writes.iter().any(|a| other.writes.iter().any(|b| a.write_overlap(b)))
    }

    /// Whether a concrete changed file is inside the declared write intent (`files` plus
    /// `exclusive` paths; `resource:` entries name no path). `Any` allows every file.
    #[must_use]
    pub fn allows_file(&self, path: &str) -> bool {
        self.writes.iter().any(|scope| scope.allows_path(path))
    }

    /// The globs an agent's writes are held to while it works: [`Lease::path_globs`] of a serial
    /// lease, none of an optimistic one. What an optimistic task declares is a forecast that work
    /// is planned by: `finish` takes whatever else the task needed, and the merge gate settles
    /// overlaps, so refusing the write first would only stop the agent.
    #[must_use]
    pub fn enforced_globs(&self) -> Vec<String> {
        match self.mode {
            LeaseMode::Serial => self.path_globs(),
            LeaseMode::Optimistic => Vec::new(),
        }
    }

    /// Globs to give `PathRules::new` (`files` plus `exclusive` path entries; empty when the
    /// write intent is `Any` or has an empty path entry, or when there is no path intent,
    /// matching today's research behavior). Patterns are normalized (`\` -> `/`, trimmed,
    /// leading `./` stripped) and a non-wildcard trailing-slash directory scope becomes
    /// `<prefix>**`, so `PathRules` matches exactly what [`Scope::allows_path`] accepts.
    #[must_use]
    pub fn path_globs(&self) -> Vec<String> {
        let any_path = self.writes.iter().any(|scope| match scope {
            Scope::Any => true,
            Scope::Path { raw, .. } => normalize_path(raw).is_empty(),
            Scope::Resource { .. } => false,
        });
        if any_path {
            return Vec::new();
        }
        self.writes
            .iter()
            .filter_map(|scope| match scope {
                Scope::Path { raw, .. } => {
                    let pattern = normalize_path(raw);
                    if first_wildcard(&pattern).is_none() && pattern.ends_with('/') {
                        Some(format!("{pattern}**"))
                    } else {
                        Some(pattern)
                    }
                }
                _ => None,
            })
            .collect()
    }

    /// The holder's entries that block `waiter`, for diagnostics: holder `hard` entries
    /// overlapping waiter `writes`, plus holder `writes` entries overlapping waiter `hard`;
    /// deduplicated, sorted raw strings. Empty means "any file".
    #[must_use]
    pub fn blocking_entries(&self, waiter: &Lease) -> Vec<String> {
        let mut out = Vec::new();
        let mut any = false;
        for scope in &self.hard {
            if waiter.writes.iter().any(|write| scope.overlaps(write)) {
                if matches!(scope, Scope::Any) {
                    any = true;
                } else {
                    out.push(scope.raw().to_owned());
                }
            }
        }
        for scope in &self.writes {
            if waiter.hard.iter().any(|hard| scope.overlaps(hard)) {
                if matches!(scope, Scope::Any) {
                    any = true;
                } else {
                    out.push(scope.raw().to_owned());
                }
            }
        }
        if any {
            return Vec::new();
        }
        out.sort();
        out.dedup();
        out
    }

    /// The holder's write entries that overlap `other`'s writes (for merge-risk diagnostics,
    /// sorted and deduplicated; empty means any file). Uses the refined soft overlap.
    #[must_use]
    pub fn overlapping_writes(&self, other: &Lease) -> Vec<String> {
        let mut out = Vec::new();
        let mut any = false;
        for scope in &self.writes {
            if other.writes.iter().any(|write| scope.write_overlap(write)) {
                if matches!(scope, Scope::Any) || scope.is_any_path() {
                    any = true;
                } else {
                    out.push(scope.raw().to_owned());
                }
            }
        }
        if any {
            return Vec::new();
        }
        out.sort();
        out.dedup();
        out
    }

    /// Persisted form for `task_claims`.
    #[must_use]
    pub fn claim(&self, generation: u32) -> LeaseClaim {
        LeaseClaim { generation, mode: self.mode, hard: self.hard.clone(), writes: self.writes.clone() }
    }
}

/// A generation-tagged snapshot persisted in `task_claims`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseClaim {
    pub generation: u32,
    pub mode: LeaseMode,
    pub hard: Vec<Scope>,
    pub writes: Vec<Scope>,
}

/// The single **hard** conflict rule, symmetric in the two tasks:
/// `holder.hard` overlaps `waiter.writes` OR `waiter.hard` overlaps `holder.writes`.
/// A read-only task never conflicts. A serial holder's files are hard; an optimistic holder's
/// files are only writes; an exclusive scope is hard in either mode. Optimistic-vs-optimistic
/// write overlap is [`merge_risk`], never a hard conflict.
#[must_use]
pub fn hard_conflict(holder: &Lease, waiter: &Lease) -> bool {
    if holder.read_only || waiter.read_only {
        return false;
    }
    holder.hard.iter().any(|hard| waiter.writes.iter().any(|write| hard.overlaps(write)))
        || waiter.hard.iter().any(|hard| holder.writes.iter().any(|write| hard.overlaps(write)))
}

/// Overlap that is allowed to run and is reconciled by the merge gate: both declare writes
/// and their soft write intents may overlap ([`Lease::write_overlap`]), and [`hard_conflict`]
/// is false (optimistic vs optimistic only in practice). Uses the refined soft overlap so
/// provably disjoint broad globs are not reported as merge risk.
#[must_use]
pub fn merge_risk(a: &Lease, b: &Lease) -> bool {
    a.write_overlap(b) && !hard_conflict(a, b)
}

/// Legacy files-only overlap helper, kept with its exact current semantics (empty = any file,
/// every string parsed as a path glob, never as a resource).
#[must_use]
pub fn leases_overlap(a: &[String], b: &[String]) -> bool {
    if a.is_empty() || b.is_empty() {
        return true;
    }
    a.iter().any(|x| {
        let left = Scope::path(x);
        b.iter().any(|y| left.overlaps(&Scope::path(y)))
    })
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(globs: &[&str]) -> Vec<String> {
        globs.iter().map(|g| (*g).to_owned()).collect()
    }

    fn data(files: &[&str], exclusive: &[&str], mode: LeaseMode) -> TaskData {
        TaskData { files: lease(files), exclusive: lease(exclusive), lease_mode: mode, ..TaskData::default() }
    }

    #[test]
    fn scopes_keep_the_existing_overlap_matrix_and_name_resources() {
        assert_eq!(literal_prefix("src/links/**/*.py"), "src/links/");
        assert_eq!(literal_prefix("./tests/test_[ab].py"), "tests/test_");
        assert!(leases_overlap(&lease(&["src/links/**"]), &lease(&["src/links/store.py"])));
        assert!(leases_overlap(&lease(&["src/**"]), &lease(&["src/links/*.py"])));
        assert!(!leases_overlap(&lease(&["src/links/**"]), &lease(&["src/links.py"])));
        assert!(!leases_overlap(&lease(&["src/a/**", "docs/a.md"]), &lease(&["src/b/**", "tests/**"])));
        assert!(leases_overlap(&lease(&[]), &lease(&["anything"])), "no lease is every file");
        assert!(leases_overlap(&lease(&["src/{a,b}.py"]), &lease(&["src/c.py"])), "braces err toward waiting");
        assert!(leases_overlap(&lease(&["src/a"]), &lease(&["src/a"])), "the same file overlaps itself");
        assert!(leases_overlap(&lease(&["src/a", "docs/x.md"]), &lease(&["docs/x.md"])));
        assert!(!leases_overlap(&lease(&["src/a"]), &lease(&["src/ab"])), "a prefix is not a directory");
        assert!(!leases_overlap(&lease(&["src/a"]), &lease(&["src/a/b"])), "a file is not its child path");
        assert!(!leases_overlap(&lease(&["src/a"]), &lease(&["src/a/**"])), "a file is not a directory tree");
        assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/a/b"])));
        assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/a/b/c.rs"])));
        assert!(!leases_overlap(&lease(&["src/a/"]), &lease(&["src/ab"])));
        assert!(!leases_overlap(&lease(&["src/a/"]), &lease(&["src/a"])), "the directory name is not a file in it");
        assert!(leases_overlap(&lease(&["src/"]), &lease(&["src/a/b.rs"])));
        assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/"])));
        assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/a"])));
        assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/ab"])));
        assert!(!leases_overlap(&lease(&["src/ab*"]), &lease(&["src/a"])));
        assert!(!leases_overlap(&lease(&["src/a*"]), &lease(&["src/b*"])));
        assert!(leases_overlap(&lease(&["src/a*"]), &lease(&["src/ab*"])));
        assert!(leases_overlap(&lease(&["src/a/b*"]), &lease(&["src/a*"])));
        assert!(!leases_overlap(&lease(&["src/a/b*"]), &lease(&["src/ab*"])));
        assert!(leases_overlap(&lease(&["src/**"]), &lease(&["src/ab"])));
        assert!(!leases_overlap(&lease(&["src/**"]), &lease(&["srcx"])));
        assert!(!leases_overlap(&lease(&["src/**"]), &lease(&["src"])));
        assert!(leases_overlap(&lease(&["src/a/"]), &lease(&["src/a/b*"])));
        assert!(!leases_overlap(&lease(&["src/a/"]), &lease(&["src/ab*"])));
        assert!(leases_overlap(&lease(&["././src/a*"]), &lease(&["src/ab"])));
        assert!(leases_overlap(&lease(&["src\\a"]), &lease(&["src/a"])));
        assert!(leases_overlap(&lease(&[""]), &lease(&["src/a"])), "an empty glob names any file");
        // Resources: equality only among themselves, never overlapping paths.
        let db = Scope::of("resource:db");
        let db2 = Scope::of("resource:db");
        let other = Scope::of("resource:cache");
        assert_eq!(db, db2);
        assert!(db.overlaps(&db2));
        assert!(!db.overlaps(&other));
        assert!(!db.overlaps(&Scope::of("src/**")));
        assert!(Scope::Any.overlaps(&db) && db.overlaps(&Scope::Any));
        // An empty path entry is the universal any-path scope and must overlap resources like
        // `Any`, while a root-level glob such as `*.py` is not any path at all.
        let empty = Scope::of("");
        assert!(empty.overlaps(&db) && db.overlaps(&empty));
        assert!(empty.is_any_path() && Scope::Any.is_any_path());
        assert!(Scope::of("   ").is_any_path() && Scope::of("./").is_any_path());
        assert!(!Scope::of("**").is_any_path(), "a wildcard pattern is not the universal scope");
        assert!(!Scope::of("*.py").is_any_path());
        assert!(Scope::Any.overlaps(&Scope::of("*.py")));
        assert!(!db.overlaps(&Scope::of("*.py")));
    }

    #[test]
    fn write_overlap_proves_disjointness_without_missing_real_overlaps() {
        let s = Scope::of;
        // Exact paths use the same matcher as allows_path/PathRules.
        assert!(!s("src/a.rs").write_overlap(&s("src/b.rs")));
        assert!(s("src/a.rs").write_overlap(&s("src/a.rs")));
        assert!(s("src/a.rs").write_overlap(&s("src/*.rs")));
        assert!(!s("src/a.rs").write_overlap(&s("src/*.py")));
        assert!(!s("src/a/b.rs").write_overlap(&s("src/a/*.py")));
        assert!(s("src/a/b.py").write_overlap(&s("src/a/*.py")));
        assert!(s("src/a/b.rs").write_overlap(&s("src/a/**")));
        assert!(!s("src/a").write_overlap(&s("src/a/**")), "foo/** does not match foo itself");
        assert!(!s("src/ab/c.rs").write_overlap(&s("src/a/")));
        // Globset's default `*` crosses `/` (the finish check and PathRules use the same
        // semantics), so `tests/*.py` really does allow `tests/sub/a.py`: never prove these
        // disjoint, even though a single-segment reading of `*` would.
        assert!(s("tests/*.py").write_overlap(&s("tests/sub/**")));
        assert!(s("tests/*.py").allows_path("tests/sub/a.py"));
        // Incompatible literal prefixes and incompatible fixed suffixes are safe to separate.
        assert!(!s("tests/**").write_overlap(&s("site/**")));
        assert!(s("tests/**").write_overlap(&s("tests/unit/**")));
        assert!(!s("src/a*").write_overlap(&s("src/b*")));
        assert!(s("src/a*").write_overlap(&s("src/ab*")));
        assert!(!s("src/*.py").write_overlap(&s("src/*.rs")));
        assert!(!s("src/*/c").write_overlap(&s("src/*/d")));
        assert!(s("src/*a.py").write_overlap(&s("src/*.py")));
        assert!(!s("src/a/").write_overlap(&s("src/ab/**")));
        assert!(s("src/a/").write_overlap(&s("src/a/b*")));
        // Hard overlap stays conservative for braces; the soft check may prove disjointness.
        assert!(s("src/{a,b}.py").overlaps(&s("src/c.py")));
        assert!(!s("src/{a,b}.py").write_overlap(&s("src/c.py")));
        // Universal/anyscope and resource consistency.
        assert!(s("").write_overlap(&s("src/a.rs")));
        assert!(s("**").write_overlap(&s("src/a.rs")));
        assert!(s("").write_overlap(&s("resource:db")));
        assert!(!s("*.py").write_overlap(&s("resource:db")));
        assert!(s("resource:db").write_overlap(&s("resource:db")));
        assert!(!s("resource:db").write_overlap(&s("resource:cache")));
        assert!(!s("resource:db").write_overlap(&s("src/**")));
    }

    /// The literal parts alone settle most pairs; they never say anything else than the close look does.
    #[test]
    fn the_quick_look_at_two_paths_answers_as_the_close_one() {
        let all = [
            "src/a.rs",
            "./src/a.rs",
            "src\\a.rs",
            " src/a.rs ",
            "src/a.rs.bak",
            "src",
            "src/",
            "src/**",
            "src/*.rs",
            "src/*",
            "s*",
            "**",
            "*.rs",
            "**/*.rs",
            "?rc/a.rs",
            "src/{a,b}.rs",
            "src/[ab].rs",
            "app/[id]/page.tsx",
            "app/[id]/**",
            "app/[id]",
            "app/**",
            "app/i/page.tsx",
            "products/x/**",
            "products/xy/**",
            "products/x/fixed.tsv",
            "docs/*.md",
            "docs/a.md",
            "/etc/passwd",
            "/etc/**",
            "~/x",
            "../src/a.rs",
            "src/../src/a.rs",
            "src/../**",
            "C:/x",
            "C:/**",
            "Src/a.rs",
        ];
        let scopes = all.map(Scope::of);
        let mut settled = 0;
        for a in &scopes {
            for b in &scopes {
                assert_eq!(a.write_overlap(b), a.may_share(b), "{} and {}", a.raw(), b.raw());
                settled += usize::from(!a.write_overlap(b));
            }
        }
        assert!(settled > 500, "{settled} pairs have nothing in common");
        for any in ["", "  ", "./", "././"] {
            assert!(Scope::of(any).is_any_path() && Scope::of(any).write_overlap(&Scope::of("src/a.rs")), "{any:?}");
        }
        assert!(scopes.iter().all(|s| !s.is_any_path()));
    }

    #[test]
    fn merge_risk_uses_refined_write_overlap_and_research_files_are_advisory_under_optimistic() {
        let opt = LeasePolicy::Optimistic;
        let legacy = LeasePolicy::Legacy;
        let py = Lease::of_data(&data(&["src/*.py"], &[], LeaseMode::Optimistic), "build", opt);
        let rs = Lease::of_data(&data(&["src/*.rs"], &[], LeaseMode::Optimistic), "build", opt);
        let broad = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Optimistic), "build", opt);
        assert!(!merge_risk(&py, &rs), "provably disjoint suffixes are not merge risk");
        assert!(!py.write_overlap(&rs));
        assert!(!hard_conflict(&py, &rs));
        assert!(merge_risk(&py, &broad));
        assert_eq!(py.overlapping_writes(&rs), Vec::<String>::new());
        assert_eq!(broad.overlapping_writes(&py), vec!["src/**".to_owned()]);

        // Research files: legacy stays a serial hard lease; under optimistic they are advisory
        // (research never commits), while explicit `exclusive` scopes stay hard.
        let legacy_research = Lease::of_data(&data(&["docs/**"], &[], LeaseMode::Serial), "research", legacy);
        assert!(!legacy_research.read_only);
        assert!(!legacy_research.hard.is_empty() && !legacy_research.writes.is_empty());
        let opt_research = Lease::of_data(&data(&["docs/**"], &[], LeaseMode::Optimistic), "research", opt);
        assert!(opt_research.read_only && !opt_research.declares());
        assert!(opt_research.hard.is_empty() && opt_research.writes.is_empty());
        assert!(!hard_conflict(&opt_research, &broad));
        assert!(!merge_risk(&opt_research, &broad));
        assert!(!merge_risk(&broad, &opt_research));
        let opt_research_ex = Lease::of_data(&data(&["docs/**"], &["resource:db"], LeaseMode::Serial), "research", opt);
        assert!(!opt_research_ex.read_only);
        assert_eq!(opt_research_ex.writes.len(), 1, "files stay advisory; only exclusive remains");
        assert_eq!(opt_research_ex.hard.len(), 1);
        let db = Lease::of_data(&data(&["src/a.rs"], &["resource:db"], LeaseMode::Optimistic), "build", opt);
        assert!(hard_conflict(&opt_research_ex, &db));
        assert!(!merge_risk(&opt_research_ex, &db));
    }

    /// The machine's own tasks name no files: their builder looks for the cause first.
    #[test]
    fn a_task_without_files_stands_for_what_it_changed_once_it_finished() {
        let mut open = data(&[], &[], LeaseMode::Optimistic);
        let of = |data: &TaskData, policy| Lease::of_data(data, "build", policy);
        assert!(of(&open, LeasePolicy::Optimistic).hard.is_empty(), "it holds nothing back");
        open.actual_files = vec!["src/a.rs".into()];
        let done = of(&open, LeasePolicy::Optimistic);
        assert!(!done.is_any_write() && done.allows_file("src/a.rs") && !done.allows_file("src/b.rs"));
        assert!(of(&open, LeasePolicy::Legacy).is_any_write(), "a serial task holds what it may write");
        let declares = |file: &str| Lease::declares_file(&open, "build", LeasePolicy::Optimistic, file);
        assert!(declares("src/b.rs"), "whatever it changes after it was sent back is as it should be");
    }

    #[test]
    fn any_write_is_distinct_from_read_only_and_root_globs() {
        let legacy = LeasePolicy::Legacy;
        let any = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "build", legacy);
        assert!(any.is_any_write());
        let blank = Lease::of_data(&data(&["  "], &[], LeaseMode::Serial), "build", legacy);
        assert!(blank.is_any_write(), "legacy blank entries still mean any path");
        let root_glob = Lease::of_data(&data(&["*.py"], &[], LeaseMode::Serial), "build", legacy);
        assert!(!root_glob.is_any_write(), "an empty literal prefix does not make a glob universal");
        let research = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "research", legacy);
        assert!(!research.is_any_write(), "read-only is not any-write");
        let exclusive = Lease::of_data(&data(&[], &["resource:db"], LeaseMode::Serial), "research", legacy);
        assert!(!exclusive.is_any_write());
        let opt_any = Lease::of_data(&data(&[], &[], LeaseMode::Optimistic), "build", LeasePolicy::Optimistic);
        assert!(opt_any.is_any_write());
    }

    #[test]
    fn hard_conflict_is_symmetric_and_mode_aware() {
        let legacy = LeasePolicy::Legacy;
        let opt = LeasePolicy::Optimistic;
        let serial_broad = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Serial), "build", legacy);
        let serial_narrow = Lease::of_data(&data(&["src/a.rs"], &[], LeaseMode::Serial), "build", legacy);
        let serial_empty = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "build", legacy);
        let opt_broad = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Optimistic), "build", opt);
        let opt_narrow = Lease::of_data(&data(&["src/a.rs"], &[], LeaseMode::Optimistic), "build", opt);
        let opt_res = Lease::of_data(&data(&["src/a.rs"], &["resource:db"], LeaseMode::Optimistic), "build", opt);
        let opt_res2 = Lease::of_data(&data(&["src/b.rs"], &["resource:db"], LeaseMode::Optimistic), "build", opt);
        let read_only = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "research", legacy);

        assert!(hard_conflict(&serial_broad, &serial_narrow));
        assert!(hard_conflict(&serial_narrow, &serial_broad));
        assert!(hard_conflict(&serial_empty, &opt_narrow), "a serial universal lease blocks writers");
        assert!(hard_conflict(&opt_narrow, &serial_empty));
        assert!(hard_conflict(&serial_broad, &opt_narrow), "serial holder vs optimistic writes");
        assert!(hard_conflict(&opt_narrow, &serial_broad), "optimistic holder vs serial waiter");
        assert!(!hard_conflict(&opt_broad, &opt_narrow));
        assert!(!hard_conflict(&opt_narrow, &opt_broad));
        assert!(merge_risk(&opt_broad, &opt_narrow));
        assert!(merge_risk(&opt_narrow, &opt_broad));
        assert!(!merge_risk(&serial_broad, &serial_narrow));
        assert!(!merge_risk(&serial_broad, &opt_narrow));
        let excl_file = Lease::of_data(&data(&["src/a.rs"], &["migrations/**"], LeaseMode::Optimistic), "build", opt);
        let migrations = Lease::of_data(&data(&["migrations/001.sql"], &[], LeaseMode::Optimistic), "build", opt);
        assert!(hard_conflict(&excl_file, &migrations), "an exclusive path is hard in optimistic mode");
        assert!(hard_conflict(&migrations, &excl_file));
        assert!(hard_conflict(&opt_res, &opt_res2), "the same resource name is hard even with disjoint files");
        assert!(!hard_conflict(&opt_res, &opt_narrow), "a resource does not conflict with path-only files");
        assert!(!hard_conflict(&read_only, &serial_empty));
        assert!(!hard_conflict(&serial_empty, &read_only));
        assert!(!merge_risk(&read_only, &opt_broad));
        assert!(!hard_conflict(
            &opt_broad,
            &Lease::of_data(&data(&["docs/a.md"], &[], LeaseMode::Optimistic), "build", opt)
        ));
    }

    #[test]
    fn subset_is_conservative_and_monotonic() {
        let s = Scope::of;
        assert!(s("docs/research/topic.md").subset_of(&s("docs/research/*.md")));
        assert!(!s("docs/research/topic.txt").subset_of(&s("docs/research/*.md")), "suffix-bearing old glob");
        assert!(!s("docs/other.md").subset_of(&s("docs/research/*.md")));
        assert!(!s("docs/**").subset_of(&s("docs/research/*.md")));
        assert!(s("src/a.rs").subset_of(&s("src/*.rs")));
        assert!(!s("src/a.py").subset_of(&s("src/*.rs")));
        assert!(!s("src/sub/**").subset_of(&s("src/*.rs")), "a wildcard old scope does not contain a subtree");
        assert!(s("src/a/**").subset_of(&s("src/**")));
        assert!(s("src/a/b.rs").subset_of(&s("src/**")));
        assert!(s("src/a/b.rs").subset_of(&s("src/a/")));
        assert!(s("src/a/").subset_of(&s("src/a/")));
        assert!(s("src/a/*.rs").subset_of(&s("src/")), "new glob under a bare directory prefix");
        assert!(!s("src/b/**").subset_of(&s("src/a/")));
        assert!(s("src/a.rs").subset_of(&s("src/a.rs")));
        assert!(!s("src/a.rs").subset_of(&s("src/ab.rs")));
        assert!(!s("src/a.rs").subset_of(&s("src/a/")), "a file exact scope only matches itself");
        assert!(s("resource:db").subset_of(&s("resource:db")));
        assert!(!s("resource:db").subset_of(&s("resource:cache")));
        assert!(!s("resource:db").subset_of(&s("src/**")));
        assert!(!s("src/**").subset_of(&s("resource:db")));
        assert!(s("anything").subset_of(&Scope::Any));
        assert!(Scope::Any.subset_of(&Scope::Any));
        assert!(!Scope::Any.subset_of(&s("src/**")));
        assert!(s("src/a/").subset_of(&Scope::Any));
        // The empty-path universal scope behaves like Any in the subset relation too.
        assert!(s("").subset_of(&s("")));
        assert!(s("src/a.rs").subset_of(&s("")));
        assert!(!s("").subset_of(&s("src/**")));
        assert!(s("").subset_of(&Scope::Any), "the empty-path universal scope is a subset of Any");
        // Identical non-exact patterns are subsets of themselves, even with suffix globs.
        assert!(s("docs/research/*.md").subset_of(&s("docs/research/*.md")));
        assert!(!s("docs/research/*.md").subset_of(&s("docs/research/*.txt")));
    }

    #[test]
    fn allows_file_and_path_globs_cover_files_and_exclusive_paths() {
        let legacy = LeasePolicy::Legacy;
        let opt = LeasePolicy::Optimistic;
        let serial =
            Lease::of_data(&data(&["src/**"], &["migrations/**", "resource:db"], LeaseMode::Serial), "build", legacy);
        assert!(serial.allows_file("src/a.rs"));
        assert!(serial.allows_file("migrations/001.sql"));
        assert!(!serial.allows_file("docs/a.md"));
        assert!(!serial.allows_file("resource:db"), "resources name no path");
        assert_eq!(serial.path_globs(), vec!["src/**".to_owned(), "migrations/**".to_owned()]);
        assert_eq!(serial.enforced_globs(), serial.path_globs());
        let forecast = Lease::of_data(&data(&["src/**"], &["migrations/**"], LeaseMode::Optimistic), "build", opt);
        assert!(!forecast.path_globs().is_empty() && forecast.enforced_globs().is_empty());
        let narrow = Lease::of_data(&data(&["src/a.rs"], &[], LeaseMode::Serial), "build", legacy);
        assert_eq!(serial.blocking_entries(&narrow), vec!["src/**".to_owned()]);
        assert_eq!(narrow.blocking_entries(&serial), vec!["src/a.rs".to_owned()]);

        let star = Lease::of_data(&data(&["src/*.rs"], &[], LeaseMode::Serial), "build", legacy);
        assert!(star.allows_file("src/a.rs"));
        assert!(!star.allows_file("src/a.py"));
        assert!(!star.allows_file("src/a.txt"));
        assert!(!star.allows_file("src/a/b"), "globset semantics for the finish check");
        let dir = Lease::of_data(&data(&["src/a/"], &[], LeaseMode::Serial), "build", legacy);
        assert!(dir.allows_file("src/a/b.rs"));

        let any = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "build", legacy);
        assert!(any.allows_file("anything"));
        assert!(any.path_globs().is_empty());

        let read_only = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "research", legacy);
        assert!(read_only.read_only && !read_only.declares());
        assert!(!read_only.allows_file("anything"));
        assert!(read_only.path_globs().is_empty());

        // Optimistic: files are write intent, not hard claims; exclusive stays hard.
        let optimistic = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Optimistic), "build", opt);
        assert!(optimistic.hard.is_empty());
        assert!(optimistic.allows_file("src/a.rs"));
        assert!(!optimistic.allows_file("docs/a.md"));
        // Legacy policy serializes a stored optimistic row (kill switch).
        let forced = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Optimistic), "build", legacy);
        assert_eq!(forced.mode, LeaseMode::Serial);
        assert!(!forced.hard.is_empty());
        // PathRules gets files plus exclusive paths, skipping resources.
        let mixed = Lease::of_data(
            &data(&["docs/**"], &["migrations/**", "resource:db"], LeaseMode::Serial),
            "research",
            legacy,
        );
        assert_eq!(mixed.path_globs(), vec!["docs/**".to_owned(), "migrations/**".to_owned()]);
        assert!(!mixed.read_only, "exclusive scopes keep a research task from being read-only");
    }

    #[test]
    fn claim_round_trips_the_effective_lease_and_rebuilds_it() {
        let serial =
            Lease::of_data(&data(&["src/**"], &["resource:db"], LeaseMode::Serial), "build", LeasePolicy::Legacy);
        let claim = serial.claim(3);
        assert_eq!((claim.generation, claim.mode), (3, LeaseMode::Serial));
        assert_eq!(Lease::from_claim(&claim), serial);
        let read_only = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "research", LeasePolicy::Legacy);
        let rebuilt = Lease::from_claim(&read_only.claim(0));
        assert!(rebuilt.read_only && !rebuilt.declares());
        let optimistic =
            Lease::of_data(&data(&["docs/**"], &[], LeaseMode::Optimistic), "build", LeasePolicy::Optimistic);
        let rebuilt = Lease::from_claim(&optimistic.claim(1));
        assert_eq!(rebuilt.mode, LeaseMode::Optimistic);
        assert!(rebuilt.hard.is_empty() && !rebuilt.writes.is_empty());
        assert_eq!(rebuilt, optimistic);
    }

    #[test]
    fn blocking_entries_are_holder_only_and_any_is_empty() {
        let legacy = LeasePolicy::Legacy;
        let holder = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Serial), "build", legacy);
        let waiter = Lease::of_data(&data(&["src/a.rs"], &[], LeaseMode::Serial), "build", legacy);
        assert_eq!(holder.blocking_entries(&waiter), vec!["src/**".to_owned()], "holder entry, never waiter entry");
        let any = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "build", legacy);
        assert!(any.blocking_entries(&waiter).is_empty(), "Any is represented as empty");
        assert_eq!(
            holder.blocking_entries(&any),
            vec!["src/**".to_owned()],
            "a universal waiter overlaps every holder entry, which stays holder-only"
        );
        let opt_holder =
            Lease::of_data(&data(&["src/**"], &[], LeaseMode::Optimistic), "build", LeasePolicy::Optimistic);
        let serial_waiter = Lease::of_data(&data(&["src/a.rs"], &[], LeaseMode::Serial), "build", legacy);
        assert_eq!(
            opt_holder.blocking_entries(&serial_waiter),
            vec!["src/**".to_owned()],
            "holder writes block a serial waiter's hard claim"
        );
    }

    /// Compiling the glob for each question was a third of a busy controller's CPU time. The
    /// shortcuts must answer as a glob compiled for the question does.
    #[test]
    fn a_kept_glob_answers_as_a_freshly_compiled_one() {
        let globs = [
            "**",
            "*",
            "*.py",
            "**/b.py",
            "src/**",
            "src/*.rs",
            "src/**/a.rs",
            "src/{a,b}.rs",
            "src/[a-b].rs",
            "src/x[ab].rs",
            "s?c/a.rs",
            "docs/research/*.md",
            "src/a*",
            "[",
            "src/[",
            "{a,b",
            "\u{e9}t\u{e9}/*",
        ];
        let paths = [
            "a.py",
            "b.py",
            "src/a.rs",
            "src/b.rs",
            "src/x/a.rs",
            "src/x/y/a.rs",
            "src",
            "srcs/a.rs",
            "docs/research/x.md",
            "docs/x.md",
            "Src/a.rs",
            "\u{e9}t\u{e9}/x",
            "[",
            "{a",
        ];
        for round in ["compiled", "kept"] {
            for glob in globs {
                for path in paths {
                    let fresh = Glob::new(glob).is_ok_and(|g| g.compile_matcher().is_match(path));
                    assert_eq!(Scope::of(glob).allows_path(path), fresh, "{glob} on {path}, {round}");
                }
            }
        }
        // More globs than are kept: the answers stay right.
        for n in 0..=GLOBS_KEPT {
            assert!(Scope::of(&format!("d{n}/*.rs")).allows_path(&format!("d{n}/a.rs")));
        }
        assert!(GLOBS.read().unwrap().len() <= GLOBS_KEPT);
        assert!(Scope::of("src/*.rs").allows_path("src/a.rs") && !Scope::of("src/*.rs").allows_path("src/a.py"));
    }

    #[test]
    fn a_folder_named_in_brackets_is_that_folder() {
        let start = "app/servers/[vmid]/start/route.ts";
        assert!(matches!(Scope::of(start), Scope::Path { exact: true, .. }));
        for scope in [start, "app/servers/[vmid]/", "app/servers/[vmid]/**", "app/servers/[vmid]/*/route.ts", "app/**"]
        {
            assert!(Scope::of(scope).allows_path(start), "{scope}");
            assert!(valid_entry("files", scope).is_ok(), "{scope}");
        }
        assert!(!Scope::of(start).allows_path("app/servers/v/start/route.ts"));
        assert!(!Scope::of("app/servers/[vmid]/**").allows_path("app/servers/route.ts"));
        assert!(valid_entry("files", "app/[server-id]/route.ts").is_ok() && valid_entry("files", "app/[").is_err());

        // Two routes of one server are two files; the whole folder holds both.
        let (start, stop) = (Scope::of(start), Scope::of("app/servers/[vmid]/stop/route.ts"));
        assert!(!start.overlaps(&stop) && !start.write_overlap(&stop));
        let all = Scope::of("app/servers/[vmid]/**");
        assert!(all.overlaps(&stop) && all.write_overlap(&stop) && stop.subset_of(&all));

        // A claim kept from before, when this was taken for a pattern.
        let kept = Scope::Path { raw: start.raw().to_owned(), prefix: "app/servers/".to_owned(), exact: false };
        assert!(kept.allows_path(start.raw()) && kept.overlaps(&start));
    }

    #[test]
    fn path_globs_matches_allows_path_for_directory_empty_and_windows_scopes() {
        let legacy = LeasePolicy::Legacy;
        let dir = Lease::of_data(&data(&["src/a/"], &[], LeaseMode::Serial), "build", legacy);
        assert_eq!(dir.path_globs(), vec!["src/a/**".to_owned()]);
        assert!(dir.allows_file("src/a/b.rs") && dir.allows_file("src/a/b/c.rs"));
        assert!(!dir.allows_file("src/ab/b.rs"));

        // An empty or whitespace entry means any path; mixed with globs it still means any file.
        for files in [vec![""], vec!["   "], vec!["", "src/**"], vec!["./"]] {
            let any = Lease::of_data(&data(&files, &[], LeaseMode::Serial), "build", legacy);
            assert!(any.path_globs().is_empty(), "{files:?} becomes unrestricted");
            assert!(any.allows_file("anything/at/all.rs"), "{files:?}");
        }

        // Raw entries are normalized before they reach PathRules: whitespace, `\` and `./`.
        let windows = Lease::of_data(&data(&["  .\\src\\a\\  "], &[], LeaseMode::Serial), "build", legacy);
        assert_eq!(windows.path_globs(), vec!["src/a/**".to_owned()]);
        assert!(windows.allows_file("src/a/b.rs"));
        let glob = Lease::of_data(&data(&[" ./src\\*.rs "], &[], LeaseMode::Serial), "build", legacy);
        assert_eq!(glob.path_globs(), vec!["src/*.rs".to_owned()]);
        assert!(glob.allows_file("src/a.rs"));

        // Exclusive paths get the same normalization as `files`.
        let mixed = Lease::of_data(&data(&["docs/"], &["migrations\\001\\"], LeaseMode::Serial), "build", legacy);
        assert_eq!(mixed.path_globs(), vec!["docs/**".to_owned(), "migrations/001/**".to_owned()]);
    }

    #[test]
    fn subset_and_valid_entry_reject_parent_segments_and_absolute_paths() {
        let s = Scope::of;
        assert!(!s("src/../etc/**").subset_of(&s("src/**")));
        assert!(!s("src/../etc/x").subset_of(&s("src/**")));
        assert!(!s("src/./../etc/**").subset_of(&s("src/")));
        assert!(!s("src/**").subset_of(&s("src/../etc/**")));
        assert!(!s("src/../etc/**").subset_of(&s("src/../etc/**")), "unsafe scopes never prove a subset");
        assert!(s("src/a.rs").subset_of(&s("src/**")));

        for raw in ["/etc/**", "\\etc\\**", "../src/**", "src/../etc/**", "src\\..\\etc\\x", "C:/src/**", "~/src/**"] {
            let err = valid_entry("files", raw).unwrap_err();
            assert!(err.contains("relative path"), "{raw}: {err}");
            assert!(valid_entry("exclusive", raw).is_err(), "{raw}");
            assert!(valid_entry("reads", raw).is_err(), "{raw}");
        }
        assert!(valid_entry("files", "src/a.rs").is_ok());
        assert!(valid_entry("exclusive", "resource:db").is_ok());

        // A concrete changed path with `..` never matches, even a broad scope.
        let broad = Lease::of_data(&data(&["src/**"], &[], LeaseMode::Serial), "build", LeasePolicy::Legacy);
        assert!(!broad.allows_file("src/../etc/passwd"));
        assert!(!broad.allows_file("../etc/passwd"));
        assert!(!broad.allows_file("/etc/passwd"));
        let any = Lease::of_data(&data(&[], &[], LeaseMode::Serial), "build", LeasePolicy::Legacy);
        assert!(!any.allows_file("../etc/passwd"));
    }

    #[test]
    fn valid_entry_checks_each_field() {
        assert!(valid_entry("files", "src/**").is_ok());
        assert!(valid_entry("files", "src/[").unwrap_err().contains("is not a valid glob"));
        assert!(valid_entry("files", "resource:db").unwrap_err().contains("put shared resources in `exclusive`"));
        assert!(valid_entry("reads", "docs/**").is_ok());
        assert!(valid_entry("reads", "resource:db").unwrap_err().contains("reads name paths, not resources"));
        assert!(valid_entry("exclusive", "migrations/**").is_ok());
        assert!(valid_entry("exclusive", "resource:db").is_ok());
        assert!(valid_entry("exclusive", "resource:").is_err());
        assert!(valid_entry("exclusive", "resource:two words").is_err());
        assert!(valid_entry("exclusive", "src/[").unwrap_err().contains("is not a valid glob"));
        assert!(matches!(valid_entry("exclusive", "resource:db"), Ok(Scope::Resource { name, .. }) if name == "db"));
        // Blank entries are refused instead of silently becoming the universal any-path scope.
        for field in ["files", "reads", "exclusive"] {
            for raw in ["", "   ", "\t"] {
                let err = valid_entry(field, raw).unwrap_err();
                assert!(err.contains(field) && err.contains("empty"), "{field} {raw:?}: {err}");
            }
        }
        assert!(valid_entry("nope", "src/**").unwrap_err().contains("unknown lease field"));
    }
}
