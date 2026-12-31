//! When the outcomes are tried on main, and in which order.

use super::Prover;
use crate::run::prove::next::{Case, has_what_it_needs};
use crate::run::prove::script::too_slow;
use crate::run::prove::write::pieces;
use andaime_store::{ProofResult, ProofRunRow, StoreError, TaskRow, TaskState};
use std::collections::HashSet;

/// Main moves often; it is proven again at most this often, unless work on an outcome landed.
const EVERY_MS: i64 = 10 * 60_000;
/// A build that did not end in its time says nothing of the product: on the same main it is tried again after this.
pub(super) const AFTER_TIMEOUT_MS: i64 = 5 * 60_000;

/// Whether the outcomes are to be tried now on `main`. `landed`: work on one of them landed
/// since the last round started. `timed_out`: when the last round's build on this main and recipe did not end in its time.
pub(super) fn due(
    cases: &[Case],
    recipe: u32,
    main: &str,
    last_round: i64,
    landed: bool,
    timed_out: Option<i64>,
    now: i64,
) -> bool {
    let current = |c: &Case, l: &ProofRunRow| l.run.proof == c.version && l.run.recipe == recipe && !too_slow(&l.run);
    // A build that did not end in time is no answer: whether it was noted for the round or stored with a last
    // run before timeouts had a result of their own, the outcomes are tried again after a pause.
    let slowed = cases
        .iter()
        .filter_map(|c| c.last.as_ref())
        .filter(|l| too_slow(&l.run) && l.run.recipe == recipe && l.run.commit == main)
        .map(|l| l.at)
        .max()
        .into_iter()
        .chain(timed_out)
        .max();
    if let Some(at) = slowed {
        if !landed && now.saturating_sub(at) < AFTER_TIMEOUT_MS {
            return false;
        }
        if cases.iter().any(|c| c.last.as_ref().is_none_or(|l| !current(c, l) || l.run.commit != main)) {
            return true;
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::prove::Proof;
    use andaime_store::{NewProofRun, OutcomeData, OutcomeRow, OutcomeState};

    const MAIN: &str = "c1";
    const AT: i64 = 1_000_000;
    const SLOW: &str = "The product could not be built: the build was not done after 600 s.";

    fn case(last: Option<ProofRunRow>) -> Case {
        let row = OutcomeRow {
            project: "p".into(),
            id: "A".into(),
            rank: 1,
            state: OutcomeState::Active,
            why: String::new(),
            data: OutcomeData::default(),
            best: 0,
            approach: 1,
            mark_at: 0,
            updated_at: 0,
        };
        Case { row, last, version: 1, proof: Proof::default() }
    }

    fn ran(result: ProofResult, detail: &str, at: i64) -> ProofRunRow {
        ProofRunRow {
            id: 1,
            at,
            run: NewProofRun {
                project: "p".into(),
                outcome: "A".into(),
                proof: 1,
                recipe: 1,
                commit: MAIN.into(),
                worker: "w".into(),
                task: None,
                result,
                green: 0,
                detail: detail.into(),
                log: String::new(),
                began: at - 1,
                ms: 1,
            },
        }
    }

    #[test]
    fn a_cached_build_timeout_does_not_suppress_retries_for_ever() {
        for run in [ran(ProofResult::TimedOut, SLOW, AT), ran(ProofResult::NotStarted, SLOW, AT)] {
            let cases = [case(Some(run))];
            assert!(!due(&cases, 1, MAIN, AT, false, None, AT + 1_000), "paused after a build timeout");
            assert!(due(&cases, 1, MAIN, AT, false, None, AT + AFTER_TIMEOUT_MS), "tried again after the pause");
            assert!(due(&cases, 1, MAIN, AT, true, None, AT + 1_000), "new work landed");
        }
        let failed =
            ran(ProofResult::NotStarted, "The product could not be built: the build ended with exit code 2.", AT);
        let cases = [case(Some(failed))];
        assert!(
            !due(&cases, 1, MAIN, AT, false, None, AT + AFTER_TIMEOUT_MS * 2),
            "a product that does not build is not tried again on this main"
        );
    }

    #[test]
    fn a_round_whose_build_timed_out_is_tried_again_after_a_pause() {
        let cases = [case(None)];
        assert!(!due(&cases, 1, MAIN, AT, false, Some(AT), AT + 1_000));
        assert!(due(&cases, 1, MAIN, AT, false, Some(AT), AT + AFTER_TIMEOUT_MS));
        assert!(due(&cases, 1, MAIN, AT, true, Some(AT), AT + 1_000));
        let current = [case(Some(ran(ProofResult::Green, "", AT)))];
        assert!(
            !due(&current, 1, MAIN, AT, false, Some(AT), AT + AFTER_TIMEOUT_MS),
            "what already works on this main is not tried again"
        );
    }
}
