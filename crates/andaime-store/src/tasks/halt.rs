//! How a write ends before its last step: what was asked for is refused, or the store failed.

use crate::StoreError;

/// Why the steps of a write go no further.
#[derive(Debug)]
pub(super) enum Halt<P> {
    Refused(P),
    Failed(StoreError),
}

impl<P> From<StoreError> for Halt<P> {
    fn from(error: StoreError) -> Self {
        Self::Failed(error)
    }
}

/// What the write answers after its steps. A refusal is an answer too.
pub(super) fn answer<T, P>(steps: Result<T, Halt<P>>) -> Result<Result<T, P>, StoreError> {
    match steps {
        Ok(value) => Ok(Ok(value)),
        Err(Halt::Refused(problem)) => Ok(Err(problem)),
        Err(Halt::Failed(error)) => Err(error),
    }
}
