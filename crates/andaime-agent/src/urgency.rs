//! A priority that changes while a session runs.

use crate::scheduler::Priority;
use std::sync::{Arc, Mutex, PoisonError};

/// How urgent a running session's turns are, once somebody said so: until then its ticket says it. A session lives for
/// hours, and what its task is worth may change meanwhile. All clones are one.
#[derive(Clone, Debug, Default)]
pub struct Urgency(Arc<Mutex<Option<Priority>>>);

impl Urgency {
    /// From its next turn on, the session is as urgent as `priority`.
    pub fn set(&self, priority: Priority) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(priority);
    }

    /// What was said last, if anything was.
    #[must_use]
    pub fn get(&self) -> Option<Priority> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
