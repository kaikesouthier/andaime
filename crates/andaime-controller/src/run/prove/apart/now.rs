//! What is to be tried on main now, and for whom.

use crate::run::RunCtx;
use crate::run::prove::next::Case;
use crate::run::prove::round::{self, Prover, Round};
use crate::run::prove::{Recipe, kept, recipe};
use crate::{git::MAIN, run::gate::GateError};
use andaime_store::now_ms;
use std::collections::{BTreeMap, HashSet};

/// Main moves often; an outcome is tried again at most this often, unless work on it landed.
const EVERY_MS: i64 = 60 * 60_000;
/// Shorter than this it is not worth a checkout and a build of its own.
const LONG_MS: i64 = 60_000;

/// How things stand when it looks.
pub(super) struct Now {
    /// When that was. Taken before main is read: what lands after this is not in what is tried.
    pub at: i64,
    pub main: String,
    pub version: u32,
    pub recipe: Recipe,
    /// The round that goes on.
    pub round: Option<Round>,
    /// The outcomes on which work landed since they were tried.
    landed: HashSet<String>,
    /// Those that failed on main while a batch was tried, and when.
    doubted: BTreeMap<String, i64>,
}

impl Now {
    /// `None`: there is nothing to try yet.
    pub(super) async fn of(ctx: &RunCtx, prover: &Prover, cases: &[Case]) -> Result<Option<Self>, GateError> {
        let Some((version, recipe)) = recipe(ctx).await? else { return Ok(None) };
        let at = now_ms();
        let Some(main) = ctx.repos.rev(&ctx.settings.project, MAIN).await? else { return Ok(None) };
        let (landed, doubted) = (prover.landed(cases).await?, kept::doubted(ctx).await?);
        let round = round::memory(&ctx.store, ctx.run_id).await?.round;
        Ok(Some(Self { at, main, version, recipe, round, landed, doubted }))
    }

    /// The order in which they are begun: first what somebody waits for, then what was not looked at for the longest.
    pub(super) fn turn(&self, case: &Case) -> (bool, bool, i64, i64) {
        let at = case.last.as_ref().map_or(0, |l| l.at);
        (!self.waited_for(case), !self.landed.contains(&case.row.id), at, case.row.rank)
    }

    /// Whether `case`, whose test makes machines, is to be tried.
    pub(super) fn due(&self, case: &Case) -> bool {
        let landed = self.landed.contains(&case.row.id);
        case.said(self.version)
            .is_none_or(|last| last.run.commit != self.main && (landed || self.at.saturating_sub(last.at) >= EVERY_MS))
    }

    /// Whether somebody waits to hear how `case` does: work on it landed, its test is new, or it failed on main since,
    /// while a batch was tried.
    pub(super) fn waited_for(&self, case: &Case) -> bool {
        let (landed, doubted) = (self.landed.contains(&case.row.id), self.doubted.get(&case.row.id));
        let waits = case.last.as_ref().is_none_or(|l| {
            l.run.proof != case.version || (landed && l.run.commit != self.main) || doubted.is_some_and(|at| *at > l.at)
        });
        waits && !self.in_round(case)
    }

    /// Whether `case` would still keep the round that goes on for long.
    pub(super) fn helps(&self, case: &Case) -> bool {
        let long = case.last.as_ref().zip(self.round.as_ref());
        long.is_some_and(|(l, round)| l.run.began < round.since && l.run.ms >= LONG_MS) && !self.in_round(case)
    }

    fn in_round(&self, case: &Case) -> bool {
        self.round.as_ref().and_then(|round| round.now.as_ref()).is_some_and(|(id, _)| *id == case.row.id)
    }
}
