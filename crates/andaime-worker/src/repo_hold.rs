//! Holding an agent's checkout out of the agent's reach while the worker's git runs on it.
//!
//! Git takes its work tree by name and goes there by name: it turns `--work-tree` (a
//! `/proc/self/fd/<n>` path or a descriptor's folder as its `cwd` alike) back into a path,
//! then changes into that path. In an agent's folder the agent's own processes can rename
//! what is there, so no check of the path, before or after, says where git went: a folder
//! swapped for a link to the worker's data directory in between makes git commit and push
//! that directory, or check a branch out into it.
//!
//! So on Linux the checkout is moved, for the length of the call, into a folder of the
//! worker's ([`HELD`] in the workspace) that no sandbox mounts, and git is given that path,
//! every part of which is the worker's. The move is checked: the folder is opened from the
//! workspace down, one name at a time and following no link (`O_NOFOLLOW`, as `beneath.rs`
//! opens the file tools' paths), its device and inode are noted, it is moved by name from the
//! folder so opened, and what arrived must be that folder. [`Held::check`] tells whether it
//! still is, around every git command, and dropping the hold moves it back. A process in the
//! container whose current folder is inside it cannot follow it out (`..` from a folder moved
//! out of a bind mount fails).
//!
//! A checkout still held when the worker stopped goes back when the worker next starts (or
//! before one of the agent's tool calls runs): a small sidecar file beside it in [`HELD`]
//! records which folder it belongs to. Elsewhere (Windows, macOS: no sandboxes) the path is
//! used as it is.

#[cfg(not(target_os = "linux"))]
#[path = "repo_hold/elsewhere.rs"]
mod elsewhere;
#[cfg(target_os = "linux")]
#[path = "repo_hold/linux.rs"]
mod linux;

#[cfg(not(target_os = "linux"))]
pub(crate) use elsewhere::Held;
#[cfg(not(target_os = "linux"))]
pub(crate) use elsewhere::restore_stranded;
#[cfg(target_os = "linux")]
pub(crate) use linux::Held;
#[cfg(target_os = "linux")]
pub(crate) use linux::restore_stranded;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

/// The folder in the workspace where agents' checkouts are held while git runs on them.
pub(crate) const HELD: &str = ".andaime-held";

/// The set of held checkouts' names in [`HELD`].
type HeldNames = Mutex<HashSet<OsString>>;

/// The checkouts held by this worker's calls now, by their name in [`HELD`]: a second call
/// on one waits for no one and is refused.
pub(crate) type Claims = Arc<HeldNames>;

/// The claims of the checkouts held in `workspace`, shared by every call in this process: a
/// call restoring what a crash left in [`HELD`] must not take a checkout another call holds.
pub(crate) fn claims_for(workspace: &Path) -> Claims {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<HeldNames>>>> = OnceLock::new();
    let mut registry =
        REGISTRY.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(claims) = registry.get(workspace).and_then(Weak::upgrade) {
        return claims;
    }
    if registry.len() >= 64 {
        registry.retain(|_, weak| weak.strong_count() > 0);
    }
    let claims = Claims::default();
    registry.insert(workspace.to_owned(), Arc::downgrade(&claims));
    claims
}

/// Workspaces a restore is running on now: one restore per workspace at a time.
#[cfg(target_os = "linux")]
static RESTORING: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

/// Holds the one-restore-at-a-time place for `workspace`; `None` when another restore has it.
#[cfg(target_os = "linux")]
fn restore_lock(workspace: &Path) -> Option<RestoreGuard> {
    let mut running =
        RESTORING.get_or_init(|| Mutex::new(HashSet::new())).lock().unwrap_or_else(PoisonError::into_inner);
    if running.insert(workspace.to_owned()) { Some(RestoreGuard { path: workspace.to_owned() }) } else { None }
}

/// Releases the workspace's restore place when dropped.
#[cfg(target_os = "linux")]
struct RestoreGuard {
    path: PathBuf,
}

#[cfg(target_os = "linux")]
impl Drop for RestoreGuard {
    fn drop(&mut self) {
        if let Some(running) = RESTORING.get() {
            running.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.path);
        }
    }
}

#[cfg(test)]
#[path = "repo_hold_tests.rs"]
mod tests;
