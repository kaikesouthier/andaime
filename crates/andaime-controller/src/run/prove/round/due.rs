//! When the outcomes are tried on main, and in which order.

use super::Prover;
use crate::run::prove::next::{Case, has_what_it_needs};
use crate::run::prove::write::pieces;
use andaime_store::{ProofResult, ProofRunRow, StoreError, TaskRow, TaskState};
use std::collections::HashSet;

/// Main moves often; it is proven again at most this often, unless work on an outcome landed.
const EVERY_MS: i64 = 10 * 60_000;

/// Whether the outcomes are to be tried now on `main`. `landed`: work on one of them landed
/// since the last round started.
pub(super) fn due(cases: &[Case], recipe: u32, main: &str, last_round: i64, landed: bool, now: i64) -> bool {
    let current = |c: &Case, l: &ProofRunRow| l.run.proof == c.version && l.run.recipe == recipe;
    if cases.iter().any(|c| !c.last.as_ref().is_some_and(|l| current(c, l))) {
        return true;
    }
    let behind = cases.iter().any(|c| c.last.as_ref().is_some_and(|l| l.run.commit != main));
    behind && (landed || now.saturating_sub(last_round) >= EVERY_MS)
}

/// The order of a round: first what somebody waits for, the outcomes on which work `landed`, then what does
/// not work, then the rest. In each of them what was not looked at for the longest comes first, so that
/// those at the end have their turn too where a round is too short for all, and then the rank decides.
pub(in crate::run::prove) fn order(cases: &mut [Case], landed: &HashSet<String>) {
    cases.sort_by_key(|c| {
        let works = c.last.as_ref().is_some_and(|l| l.run.result == ProofResult::Green);
        let at = c.last.as_ref().map_or(0, |l| l.at);
        (!landed.contains(&c.row.id), works, at, c.row.rank)
    });
}

/// Where work `landed` on an outcome that worked once, all others that worked and do not now wait for the same
/// repair, or may.
///
/// Seen live: one line broke 21 outcomes, and after its repair the round began with those that never worked. For half
/// an hour the machine took the product for dead, and nothing of what worked in it was protected.
pub(super) fn with_what_broke(cases: &[Case], landed: &mut HashSet<String>) {
    let broke = |c: &&Case| c.worked() && c.fallen().is_some();
    if cases.iter().filter(broke).any(|c| landed.contains(&c.row.id)) {
        landed.extend(cases.iter().filter(broke).map(|c| c.row.id.clone()));
    }
}

impl Prover {
    /// The outcomes on which work landed since they were tried last. What was built in advance shows nothing
    /// before the outcome has what it needs.
    pub(in crate::run::prove) async fn landed(&self, cases: &[Case]) -> Result<HashSet<String>, StoreError> {
        let mut landed = HashSet::new();
        for c in cases {
            let tasks = pieces(self.ctx.store.outcome_tasks(self.ctx.run_id, &c.row.id).await?);
            let (since, ready) = (c.last.as_ref().map_or(0, |l| l.run.began), has_what_it_needs(&c.row, cases));
            let new = |t: &TaskRow| t.state == TaskState::Merged && t.updated_at > since;
            if tasks.iter().any(|t| new(t) && (ready || !t.data.in_advance)) {
                landed.insert(c.row.id.clone());
            }
        }
        Ok(landed)
    }
}
