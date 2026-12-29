//! What an agent hears when its work may not go on yet: everything that is known, and not only what comes first.

use super::{Over, refused};
use crate::run::reasons::together;

/// The reasons why the work may not go on, in the order they were found.
#[derive(Default)]
pub(super) struct Reasons(Vec<String>);

impl Reasons {
    /// Keeps a refusal, for the agent to hear it with the others. Anything else ends the call at once.
    pub(super) fn keep(&mut self, found: Result<(), Over>) -> Result<(), Over> {
        match found {
            Err(Over::Told(answer)) if answer.is_error && !answer.end => {
                self.0.push(answer.content);
                Ok(())
            }
            other => other,
        }
    }

    /// Goes on with what was `found` last, unless there is something to tell.
    pub(super) fn tell<T>(&mut self, found: Result<T, Over>) -> Result<T, Over> {
        let (found, refusal) = match found {
            Ok(found) => (Some(found), Ok(())),
            Err(over) => (None, Err(over)),
        };
        self.keep(refusal)?;
        found.filter(|_| self.0.is_empty()).ok_or_else(|| refused(together(&self.0)))
    }
}
