//! What works on main now, which a change could break.

use crate::run::RunCtx;
use crate::run::prove::doubt::Doubt;
use crate::run::prove::round;
use crate::run::prove::script::STAND_IN;
use crate::run::prove::{self, Proof, Recipe, Standing, standing};
use andaime_store::{OutcomeRow, ProofResult, ProofRunRow, StoreError};
use std::collections::BTreeSet;

/// An outcome that works on main.
#[derive(Clone)]
pub(super) struct Kept {
    pub(super) row: OutcomeRow,
    pub(super) version: u32,
    pub(super) proof: Proof,
    /// The run on main that says so.
    pub(super) last: ProofRunRow,
}

/// Whether the run says nothing of whether the outcome works: the product did not start, or the test failed
/// by itself. Without a stand-in, or without a product, nothing can be tried on a batch either.
fn silent(last: &ProofRunRow) -> bool {
    match last.run.result {
        ProofResult::NotStarted => last.run.detail != round::NOTHING_THERE,
        ProofResult::Broken => !last.run.detail.starts_with(STAND_IN),
        ProofResult::TimedOut => true,
        _ => false,
    }
}

/// The recipe with its version, and the outcomes that work on main with the test they have now, without those
/// of `but`. `None`: there is none.
///
/// Seen live: a project's recipe got one more stand-in. For fourteen minutes, until the next round began, no
/// outcome worked with it as far as anyone knew. Four changes landed untried, one of them had broken an outcome
/// in its trial a minute before, and six of seven outcomes were lost.
pub(super) async fn on_main(
    ctx: &RunCtx,
    but: &BTreeSet<String>,
) -> Result<Option<(u32, Recipe, Vec<Kept>)>, StoreError> {
    let Some((version, recipe)) = prove::recipe(ctx).await? else { return Ok(None) };
    let mut all = Vec::new();
    let machines = prove::machines(ctx);
    for (row, last) in prove::list(ctx).await? {
        let last = match last {
            Some(last) if silent(&last) => ctx.store.last_telling_run(&row.project, &row.id).await?,
            last => last,
        };
        let works = |l: &ProofRunRow| standing(&row, Some(l)) == Standing::Works;
        let Some(last) = last.filter(works).filter(|_| !row.data.is_approval() && !but.contains(&row.id)) else {
            continue;
        };
        let Some((version, proof)) = prove::proof(ctx, &row.id).await? else { continue };
        if last.run.proof != version || proof.makes_machines(&machines) || Doubt::of(ctx, &row.id).await?.holds(version)
        {
            continue;
        }
        let tasks = ctx.store.outcome_tasks(ctx.run_id, &row.id).await?;
        if !tasks.iter().any(|t| t.writes_test().is_some() && t.state.is_open()) {
            all.push(Kept { row, version, proof, last });
        }
    }
    Ok((!all.is_empty()).then_some((version, recipe, all)))
}

/// The ids of those that a batch would be tried on now.
#[cfg(test)]
pub(in crate::run::prove) async fn on_main_now(ctx: &RunCtx) -> Option<(u32, Recipe, Vec<String>)> {
    let (version, recipe, all) = on_main(ctx, &BTreeSet::new()).await.unwrap()?;
    Some((version, recipe, all.into_iter().map(|k| k.row.id).collect()))
}

/// Whether anything works on main that a change could break.
pub(in crate::run) async fn any(ctx: &RunCtx) -> bool {
    match on_main(ctx, &BTreeSet::new()).await {
        Ok(kept) => kept.is_some(),
        Err(error) => {
            tracing::warn!(%error, "could not read which outcomes work, so a change lands without a trial");
            false
        }
    }
}
