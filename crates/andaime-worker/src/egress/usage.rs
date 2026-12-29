//! What went through the proxy and what it refused: in all, of an agent, and during one call.

use andaime_proto::MAX_BLOCKED_HOSTS;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Requests in all, since the worker started.
#[derive(Debug, Default)]
pub(crate) struct Totals {
    pub(crate) allowed: AtomicU64,
    pub(crate) blocked: AtomicU64,
}

/// One agent's requests: in all, and during the call in progress.
#[derive(Debug, Default)]
pub(crate) struct Usage {
    pub(super) allowed: AtomicU64,
    pub(super) blocked: AtomicU64,
    /// `Some` while a call is in progress.
    pub(super) call: Mutex<Option<CallUse>>,
}

#[derive(Debug, Default)]
pub(super) struct CallUse {
    pub(super) allowed: u64,
    pub(super) blocked: u64,
    pub(super) hosts: Vec<String>,
}

impl Usage {
    pub(super) fn call(&self) -> MutexGuard<'_, Option<CallUse>> {
        self.call.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn allowed(&self) {
        self.allowed.fetch_add(1, Ordering::Relaxed);
        if let Some(call) = self.call().as_mut() {
            call.allowed = call.allowed.saturating_add(1);
        }
    }

    pub(crate) fn blocked(&self, dest: &str) {
        self.blocked.fetch_add(1, Ordering::Relaxed);
        if let Some(call) = self.call().as_mut() {
            call.blocked = call.blocked.saturating_add(1);
            if call.hosts.len() < MAX_BLOCKED_HOSTS && !call.hosts.iter().any(|h| h == dest) {
                call.hosts.push(dest.to_owned());
            }
        }
    }
}
