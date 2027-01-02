//! The checkouts on the workers that something stored still needs.

use crate::query::query_all;
use crate::{Store, StoreError};
use std::collections::HashSet;

/// The checkouts that the open work of all runs needs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckoutsInUse {
    /// The folders that are named: those of attempts at work and of open batches, and those in the
    /// notes of a run.
    folders: HashSet<String>,
    /// The attempts at work as `<entry>.<attempt>` and the open batches as `<batch>.0`: what the folders begin with
    /// that are made beside theirs.
    owners: HashSet<String>,
}

impl CheckoutsInUse {
    /// Whether the checkout `dir`, relative to a worker's workspace, is still needed.
    #[must_use]
    pub fn needs(&self, dir: &str) -> bool {
        if self.folders.contains(dir) {
            return true;
        }
        let Some((root, rest)) = dir.split_once('/') else { return false };
        let Some((_, name)) = rest.split_once('/') else { return false };
        let mut parts = name.splitn(3, '.');
        let owner = format!("{}.{}", parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        matches!(root, "gate-audit" | "gate-baselines" | "gate-test") && self.owners.contains(&owner)
    }
}

/// The checkouts under the gate's roots that `text` names.
fn named_in(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')))
        .filter(|word| word.starts_with("gate-") || word.starts_with("preflight/"))
}

impl Store {
    /// The checkouts that attempts at work and open batches have, whatever the state of their run, and those that a
    /// run wrote down to go on in them. An attempt that is ready needs none: it lands from its branch. What only
    /// waits to be cleaned is not among them either.
    ///
    /// # Errors
    /// A read failed.
    pub async fn checkouts_in_use(&self) -> Result<CheckoutsInUse, StoreError> {
        self.db
            .read(|c| {
                let attempts: Vec<(i64, i64, String)> = query_all(
                    c,
                    "SELECT gate_id, attempt_no, checkout_dir FROM gate_attempt
                     WHERE state = 'running'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    ("prepare checkouts of attempts", "list checkouts of attempts"),
                )?;
                let batches: Vec<(i64, String)> = query_all(
                    c,
                    "SELECT id, checkout_dir FROM gate_batch
                     WHERE state IN ('constructing', 'checking', 'ready', 'landing')",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare checkouts of batches", "list checkouts of batches"),
                )?;
                // The outputs under `exec:` are most of this table's bytes, and name no checkout to go on in.
                let notes: Vec<String> = query_all(
                    c,
                    // `CASE`, so that no value is read before its key was looked at.
                    "SELECT value FROM meta
                     WHERE CASE WHEN key GLOB 'exec:*' OR key GLOB 'gate.dir_clean.*' THEN 0
                           ELSE instr(value, 'gate-') + instr(value, 'preflight/') END",
                    [],
                    |r| r.get(0),
                    ("prepare checkouts in notes", "list checkouts in notes"),
                )?;
                let owners = attempts.iter().map(|(entry, no, _)| format!("{entry}.{no}"));
                let owners = owners.chain(batches.iter().map(|(id, _)| format!("{id}.0"))).collect();
                let named = notes.iter().flat_map(|text| named_in(text)).map(str::to_owned).collect::<Vec<_>>();
                let own = attempts.into_iter().map(|(_, _, dir)| dir).chain(batches.into_iter().map(|(_, dir)| dir));
                Ok(CheckoutsInUse { folders: own.chain(named).collect(), owners })
            })
            .await
    }
}

#[cfg(test)]
#[path = "in_use_tests.rs"]
mod tests;
