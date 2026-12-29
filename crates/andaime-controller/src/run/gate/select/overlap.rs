//! Whether two tasks at the gate may be checked at the same time.

use andaime_store::lease::{Lease, Scope, hard_conflict, merge_risk};

/// Whether a normalized path entry names every path (empty after trimming, `\` -> `/` and
/// stripping leading `./`). A non-research task with empty `files` is `Scope::Any`; an explicit
/// empty `files` entry has the same meaning for `allows_path` and `Scope::overlaps`.
fn empty_path_scope(raw: &str) -> bool {
    let mut path = raw.trim().replace('\\', "/");
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.to_owned();
    }
    path.is_empty()
}

/// Whether a lease is "any file": a non-read-only lease that covers every path (empty `files`,
/// an explicit `Scope::Any`, or an empty path entry). Read-only research leases hold no writes
/// and never conflict, so they are not "any file". Empty-prefix wildcards such as `**` or
/// `*.py` are not any-file leases either: they follow [`Scope::overlaps`] conservatively and
/// only overlap the paths that rule says they do. Such an any-file lease runs alone and is
/// never batched with another entry.
#[must_use]
pub fn is_any_lease(lease: &Lease) -> bool {
    if lease.read_only {
        return false;
    }
    lease.writes.is_empty()
        || lease.writes.iter().any(|s| match s {
            Scope::Any => true,
            Scope::Path { raw, .. } => empty_path_scope(raw),
            Scope::Resource { .. } => false,
        })
}

/// Whether a lease overlaps every other lease under the conservative scope rule (an any-file
/// lease or a wildcard with an empty literal prefix such as `**` or `*.py`). Such an entry must
/// never become the single bounded head-of-line blocker: it would freeze the whole queue.
pub(super) fn overlaps_everything(lease: &Lease) -> bool {
    !lease.read_only
        && (is_any_lease(lease)
            || lease.writes.iter().any(|s| match s {
                Scope::Any => true,
                Scope::Path { prefix, .. } => prefix.is_empty(),
                Scope::Resource { .. } => false,
            }))
}

/// Whether two gate attempts overlap for parallelism: never speculative checks of overlapping
/// leases. `hard_conflict` covers serial globs, `exclusive` paths and resources; `merge_risk`
/// covers optimistic write overlaps; an any-file lease overlaps everything. Read-only work never
/// conflicts.
#[must_use]
pub fn leases_conflict(a: &Lease, b: &Lease) -> bool {
    if a.read_only || b.read_only {
        return false;
    }
    if is_any_lease(a) || is_any_lease(b) {
        return true;
    }
    hard_conflict(a, b) || merge_risk(a, b)
}

#[cfg(test)]
#[path = "overlap_tests.rs"]
mod tests;
