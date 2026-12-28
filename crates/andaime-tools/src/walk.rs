//! The directory walk `grep`, `glob` and `list` share: `.gitignore`-aware, never following links,
//! sorted by name, skipping `.git` and forbidden roots, and bounded. Under a confined guard every
//! entry is checked to be in the agent's folder through no link (`beneath`), since the walk
//! reads folders by their path.

use crate::error::ToolError;
use crate::guard::PathGuard;
use ignore::{DirEntry, WalkBuilder};
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// A walk of `root` that honours `.gitignore` (also outside a git repository), `.ignore` and the
/// global git excludes, skips `.git` and every forbidden root, and skips hidden entries unless
/// `hidden` is true. Entries come in a stable, name-sorted order.
pub(crate) fn builder(root: &Path, guard: &Arc<PathGuard>, hidden: bool) -> WalkBuilder {
    let guard = Arc::clone(guard);
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(!hidden)
        .parents(true)
        .ignore(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .require_git(false)
        .follow_links(false)
        .sort_by_file_name(Ord::cmp)
        .filter_entry(move |entry| {
            entry.file_name() != ".git"
                && !guard.is_forbidden(entry.path())
                && crate::beneath::is_beneath(&guard, entry.path())
        });
    builder
}

/// A walk that stops after `max` entries or once `cancel` fires.
pub(crate) struct Walk<'a> {
    inner: ignore::Walk,
    cancel: &'a CancellationToken,
    visited: usize,
    max: usize,
    /// The walk stopped at `max` entries.
    pub(crate) capped: bool,
    /// Entries that could not be read (permission denied, a broken ignore file).
    pub(crate) errors: usize,
}

impl<'a> Walk<'a> {
    pub(crate) fn new(builder: &WalkBuilder, max: usize, cancel: &'a CancellationToken) -> Self {
        Self { inner: builder.build(), cancel, visited: 0, max, capped: false, errors: 0 }
    }

    /// The next entry, `None` at the end or at the cap, or an error once cancelled.
    pub(crate) fn next_entry(&mut self) -> Result<Option<DirEntry>, ToolError> {
        loop {
            if self.cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if self.visited >= self.max {
                self.capped = true;
                return Ok(None);
            }
            match self.inner.next() {
                None => return Ok(None),
                Some(entry) => {
                    self.visited += 1;
                    match entry {
                        Ok(entry) => return Ok(Some(entry)),
                        Err(e) => {
                            tracing::debug!(error = %e, "walk entry skipped");
                            self.errors += 1;
                        }
                    }
                }
            }
        }
    }
}

/// Whether a walk entry is a directory (links are never followed, so a link is not one).
pub(crate) fn is_dir(entry: &DirEntry) -> bool {
    entry.file_type().is_some_and(|t| t.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::real_dir;

    fn walk_all(root: &Path, guard: PathGuard, hidden: bool, max: usize) -> (Vec<String>, bool) {
        let cancel = CancellationToken::new();
        let builder = builder(root, &Arc::new(guard), hidden);
        let mut walk = Walk::new(&builder, max, &cancel);
        let mut seen = Vec::new();
        while let Some(entry) = walk.next_entry().unwrap() {
            if entry.depth() > 0 {
                seen.push(crate::fsutil::display_path(entry.path(), root));
            }
        }
        (seen, walk.capped)
    }

    #[test]
    fn walks_honour_gitignore_and_skip_git_hidden_and_forbidden_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = real_dir(dir.path());
        for d in ["src", "target", ".git", ".github", "data"] {
            std::fs::create_dir(root.join(d)).unwrap();
        }
        for f in ["src/b.rs", "src/a.rs", "target/out", ".git/HEAD", ".github/ci.yml", "data/key", "x.log", "README"] {
            std::fs::write(root.join(f), "x").unwrap();
        }
        std::fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();
        let guard = PathGuard::new(vec![root.join("data")]);
        let (seen, capped) = walk_all(&root, guard.clone(), false, 1000);
        assert!(!capped);
        assert_eq!(seen, ["README", "src", "src/a.rs", "src/b.rs"], "sorted, ignored and hidden left out");
        let (seen, _) = walk_all(&root, guard, true, 1000);
        assert_eq!(seen, [".github", ".github/ci.yml", ".gitignore", "README", "src", "src/a.rs", "src/b.rs"]);
    }

    #[test]
    fn walks_stop_at_the_cap_and_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let root = real_dir(dir.path());
        for i in 0..10 {
            std::fs::write(root.join(format!("f{i}")), "").unwrap();
        }
        let (seen, capped) = walk_all(&root, PathGuard::default(), false, 4);
        assert!(capped);
        assert_eq!(seen.len(), 3, "the root counts as a visited entry");

        let cancel = CancellationToken::new();
        cancel.cancel();
        let builder = builder(&root, &Arc::new(PathGuard::default()), false);
        let mut walk = Walk::new(&builder, 100, &cancel);
        assert!(matches!(walk.next_entry(), Err(ToolError::Cancelled)));
    }
}
