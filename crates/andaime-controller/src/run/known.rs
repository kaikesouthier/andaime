//! What a run remembers of the commits of main while the controller runs, so that nobody has to find
//! it out twice: which checks passed there, and which skills go with what it holds.
//!
//! A commit never changes, so a builder whose `finish` fails a check again, or the next one from the
//! same main, need not wait for main to run it once more. A pass is kept for minutes only: the
//! machine around the commit does change, and a check that main began to fail there must not be held
//! against anyone's work.

use super::skills::KnownSkills;
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// All of it.
#[derive(Debug, Default)]
pub struct Known {
    pub(crate) passes: KnownPasses,
    pub(crate) skills: KnownSkills,
}

/// How long a pass counts.
const KEPT: Duration = Duration::from_secs(20 * 60);

/// The passes, by what ran, where and on which commit.
#[derive(Debug, Default)]
pub struct KnownPasses(Mutex<HashMap<String, Instant>>);

impl KnownPasses {
    /// Names a run of `command` on `commit` in the environment `env_tag`, which names a machine.
    pub(crate) fn key(commit: &str, env_tag: &str, timeout_secs: u32, command: &str) -> String {
        format!("{commit}\n{env_tag}\n{timeout_secs}\n{command}")
    }

    pub(crate) fn add(&self, key: String) {
        let mut passes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        passes.retain(|_, at| at.elapsed() < KEPT);
        passes.insert(key, Instant::now());
    }

    pub(crate) fn has(&self, key: &str) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).get(key).is_some_and(|at| at.elapsed() < KEPT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_pass_counts_for_its_own_run_and_for_a_while() {
        let passes = KnownPasses::default();
        let key = KnownPasses::key("c1", "w-01", 60, "lint");
        passes.add(key.clone());
        assert!(passes.has(&key));
        for other in [
            KnownPasses::key("c2", "w-01", 60, "lint"),
            KnownPasses::key("c1", "w-02", 60, "lint"),
            KnownPasses::key("c1", "w-01", 90, "lint"),
            KnownPasses::key("c1", "w-01", 60, "unit"),
        ] {
            assert!(!passes.has(&other));
        }
        tokio::time::advance(KEPT).await;
        assert!(!passes.has(&key));
        passes.add(KnownPasses::key("c2", "w-01", 60, "lint"));
        assert_eq!(passes.0.lock().unwrap().len(), 1, "what no longer counts is dropped");
    }
}
