//! How a piece of the gate's work ends before its last step.

use super::GateError;
use crate::git::GitError;
use andaime_store::StoreError;

/// Why the steps that would follow are not taken.
pub(super) enum End<O> {
    /// It is settled: this is what came of it.
    With(O),
    /// The store or the repository failed.
    Failed(GateError),
}

impl<O> End<O> {
    /// What the whole of it comes to.
    pub(super) fn outcome(self) -> Result<O, GateError> {
        match self {
            Self::With(outcome) => Ok(outcome),
            Self::Failed(e) => Err(e),
        }
    }
}

impl<O> From<GateError> for End<O> {
    fn from(e: GateError) -> Self {
        Self::Failed(e)
    }
}

impl<O> From<StoreError> for End<O> {
    fn from(e: StoreError) -> Self {
        Self::Failed(e.into())
    }
}

impl<O> From<GitError> for End<O> {
    fn from(e: GitError) -> Self {
        Self::Failed(e.into())
    }
}
