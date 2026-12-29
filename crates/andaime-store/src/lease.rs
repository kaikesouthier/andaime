//! The lease algebra: scopes, effective leases, hard conflicts, merge risk and monotonic
//! subset checks. Pure and shared by the store (transactional lease edits) and the controller
//! (the occupancy oracle, dispatch and the finish check).

mod entry;
mod pattern;
mod scope;

pub use entry::valid_entry;
pub use pattern::literal_prefix;
pub use scope::Scope;

use crate::tasks::{LeaseMode, TaskData, TaskRow};
use andaime_core::glob::first_wildcard;
use pattern::normalize_path;
use serde::{Deserialize, Serialize};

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

#[cfg(test)]
#[path = "lease_tests.rs"]
mod tests;
