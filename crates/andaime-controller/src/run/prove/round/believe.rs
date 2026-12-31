//! Whose answer counts: another worker is asked where more depends on the round's worker than on the product.

use super::site::Site;
use super::state::Round;
use super::{NOTHING_THERE, Prover, idle_first};
use crate::run::gate::GateError;
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::prove::next::Case;
use crate::run::prove::script::{self, Seen};
use crate::run::prove::{Recipe, left};
use crate::run::repo;
use andaime_store::{ProofResult, ProofRunRow};

/// Whether nothing could be tried, for the product or one of its stand-ins did not start.
fn did_not_start(result: ProofResult, detail: &str) -> bool {
    result == ProofResult::NotStarted || detail.starts_with(script::STAND_IN)
}

/// What does not start keeps every outcome from being tried, and each try waits for it. Once two in a row
/// found the same, the others take that answer.
#[derive(Default)]
pub(super) struct Down {
    seen: Option<Seen>,
    pub(super) again: bool,
}

impl Down {
    pub(super) fn saw(&mut self, seen: &Seen) {
        let down = did_not_start(seen.result, &seen.detail);
        self.again = down && self.seen.as_ref().is_some_and(|s| s.detail == seen.detail);
        self.seen = down.then(|| seen.clone());
    }

    pub(super) fn known(&self) -> Option<&Seen> {
        self.seen.as_ref().filter(|_| self.again)
    }
}

/// A round's commit on another worker.
pub(super) struct Elsewhere {
    pub(super) round: Round,
    /// Whether it was built there: `None` where the worker gave no answer.
    pub(super) built: Option<Result<(), Seen>>,
    /// What does not start there either.
    pub(super) down: Down,
}

impl Prover {
    /// As [`Prover::believed`], for an outcome that is tried alone.
    pub(in crate::run::prove) async fn believed_alone(
        &self,
        case: &Case,
        round: &Round,
        recipe: &Recipe,
        seen: Seen,
    ) -> Result<(String, Seen), GateError> {
        let mut elsewhere = None;
        let told = self.believed((case, false), round, recipe, seen, &mut elsewhere).await;
        if let Some(Elsewhere { round, .. }) = elsewhere {
            enqueue_dir_clean(&self.ctx, &round.worker, &round.dir).await?;
        }
        told
    }

    /// What `seen`, the answer of the round's worker, comes to, and whose answer that is. Another worker is
    /// asked before anything else is believed where more depends on the worker than on the product: all of
    /// the outcome worked before on this very commit, with this test and this recipe; or nothing starts now,
    /// and it did when the outcome was tried last. A build that was too slow on one worker took all outcomes
    /// of a project with it, and the next changes landed untried. And with `others` tried before it in the
    /// round's checkout, one that worked the last time may stumble over what they left there ([`left`]).
    pub(super) async fn believed(
        &self,
        (case, others): (&Case, bool),
        round: &Round,
        recipe: &Recipe,
        seen: Seen,
        elsewhere: &mut Option<Elsewhere>,
    ) -> Result<(String, Seen), GateError> {
        let row = &case.row;
        let own = (round.worker.clone(), seen);
        if own.1.result == ProofResult::Green || own.1.detail == NOTHING_THERE {
            return Ok(own);
        }
        let started = case.last.as_ref().is_some_and(|l| !did_not_start(l.run.result, &l.run.detail));
        let good = self.ctx.store.last_good_run(&row.project, &row.id, row.steps()).await?;
        let same = |r: &ProofRunRow| {
            (r.run.commit.as_str(), r.run.proof, r.run.recipe) == (&round.commit, case.version, round.recipe)
        };
        let after_others = others && case.last.as_ref().is_some_and(|l| l.run.result == ProofResult::Green);
        let nothing_starts = started && did_not_start(own.1.result, &own.1.detail);
        if !nothing_starts && !after_others && !good.is_some_and(|r| same(&r)) {
            return Ok(own);
        }
        match self.asked_elsewhere(case, round, recipe, elsewhere).await {
            Ok(Some((worker, mut other))) => {
                if other.result == ProofResult::TimedOut {
                    tracing::warn!(outcome = %row.id, worker = %round.worker, other = %worker,
                        "the build on the other worker did not end in time, which says nothing");
                    return Ok(own);
                }
                tracing::warn!(outcome = %row.id, worker = %round.worker, found = %own.1.result, other = %worker,
                    says = %other.result, "an outcome that worked, or a product that started, did not, so another worker was asked");
                let slow = self.exec.worker_info(&round.worker).is_some_and(|w| w.strained);
                if after_others && other.result == ProofResult::Green && !nothing_starts && !slow {
                    let (exec, cancel) = (self.exec.as_ref(), &self.ctx.shutdown);
                    let site = Site { exec, cancel, worker: &round.worker, dir: &round.dir, ids: &round.ids };
                    let left = left::behind(&site, &format!("{}.left", row.id)).await;
                    other.chance = Some(Box::new(Seen { left, ..own.1 }));
                }
                Ok((worker, other))
            }
            Ok(None) => Ok(own),
            Err(GateError::Stopped) => Err(GateError::Stopped),
            Err(error) => {
                tracing::warn!(outcome = %row.id, %error, "no other worker could try an outcome once more");
                Ok(own)
            }
        }
    }

    /// Tries `case` as `round` does, on another worker. `None`: there is no other.
    async fn asked_elsewhere(
        &self,
        case: &Case,
        round: &Round,
        recipe: &Recipe,
        elsewhere: &mut Option<Elsewhere>,
    ) -> Result<Option<(String, Seen)>, GateError> {
        let known = elsewhere.is_some();
        if !known {
            let mut others = idle_first(&self.ctx, self.exec.as_ref()).into_iter();
            let Some(worker) = others.find(|w| *w != round.worker) else { return Ok(None) };
            let ulid = repo::new_ulid();
            let (dir, ids) = (
                repo::settle_dir(&self.ctx.settings.project, self.ctx.run_id, 0, &ulid),
                format!("prove.{}.{ulid}", self.ctx.run_id),
            );
            let round = Round { worker, dir, ids, ..round.clone() };
            *elsewhere = Some(Elsewhere { round, built: None, down: Down::default() });
        }
        let Some(Elsewhere { round: at, built, down }) = elsewhere else { return Ok(None) };
        let _kept = self.exec.keep(&at.worker);
        let cancel = self.ctx.shutdown.clone();
        let site = Site { exec: self.exec.as_ref(), cancel: &cancel, worker: &at.worker, dir: &at.dir, ids: &at.ids };
        if !known {
            site.checkout(&self.ctx.settings.project, &at.commit).await?;
            *built = Some(site.build(recipe).await?.map_or(Ok(()), Err));
        }
        let seen = match (&*built, down.known()) {
            (None, _) => return Ok(None),
            (Some(Err(seen)), _) | (Some(Ok(())), Some(seen)) => seen.clone(),
            (Some(Ok(())), None) => site.tried(recipe, at.recipe, case).await?,
        };
        down.saw(&seen);
        Ok(Some((at.worker.clone(), seen)))
    }
}
