//! Shared gate control: the landing mutex that serializes pause writes with main moves and
//! terminal books.

use andaime_store::{Store, StoreError};
use std::collections::HashSet;
use std::sync::{Arc, PoisonError};
use tokio::sync::{Mutex, MutexGuard};

/// Shared per-run gate control. The committer holds [`GateControl::lock`] from the pause re-read
/// through the compare-and-swap and the terminal store write; the panel takes the same lock
/// around writing `runs.paused`, so either pause is recorded first (no landing follows) or an
/// in-progress landing finishes its books before pause returns.
#[derive(Default)]
pub struct GateControl {
    landing: Mutex<()>,
    /// Commits this run landed without an attempt ([`super::land_if_main_at`]) since the
    /// controller started. An attempt that loses main to one lost it to its own run, which must
    /// not count toward holding its task.
    direct: std::sync::Mutex<HashSet<String>>,
}

impl std::fmt::Debug for GateControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GateControl").finish_non_exhaustive()
    }
}

impl GateControl {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires the landing lock, held across the committer's decision and books.
    pub async fn lock(&self) -> MutexGuard<'_, ()> {
        self.landing.lock().await
    }

    pub(crate) fn note_direct(&self, commit: &str) {
        self.direct.lock().unwrap_or_else(PoisonError::into_inner).insert(commit.to_owned());
    }

    pub(in crate::run) fn is_direct(&self, commit: &str) -> bool {
        self.direct.lock().unwrap_or_else(PoisonError::into_inner).contains(commit)
    }
}

/// Writes `runs.paused` under the run's landing lock when the run is active (panel pause/resume).
///
/// # Errors
/// The store write failed.
pub async fn set_paused_locked(
    store: &Store,
    control: Option<&Arc<GateControl>>,
    run_id: i64,
    paused: bool,
) -> Result<(), StoreError> {
    let _guard = match control {
        Some(control) => Some(control.lock().await),
        None => None,
    };
    store.set_run_paused(run_id, paused).await
}
