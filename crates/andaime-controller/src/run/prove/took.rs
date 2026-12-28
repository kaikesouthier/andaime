//! A field that takes nothing like what the test types. A new test that does so is wrong: no browser would send it. But
//! where the same test typed it before, and got further, it is the product that changed. Seen live: a page asked for
//! `[0-9]6` instead of six digits, so nobody could sign in with a code any more. Three goals stopped there, the change
//! landed, for a test at fault holds nobody up, and three agents were sent to mend the tests.

use super::RunCtx;
use super::script::Seen;
use andaime_store::{OutcomeRow, ProofResult, ProofRunRow, StoreError};

/// Told with what the field takes. A run that says so stands for one that got further.
const BEFORE: &str = "The same test typed that before, and the field took it: something in the product changed since, and \
                      now customers are stuck here. Where the field is right to refuse it, the test has to change.";

/// What the test of `row` found, in `version` of it, with the product at fault where it took before what it refuses now.
pub(super) async fn judged(ctx: &RunCtx, row: &OutcomeRow, version: u32, seen: Seen) -> Result<Seen, StoreError> {
    let Some(refused) = &seen.refused else { return Ok(seen) };
    let further = |l: &ProofRunRow| l.run.green > seen.green || l.run.detail.contains(BEFORE);
    let last = ctx.store.last_telling_run(&row.project, &row.id).await?;
    if !last.is_some_and(|l| l.run.proof == version && further(&l)) {
        return Ok(seen);
    }
    let detail = format!("{refused} {BEFORE}");
    tracing::info!(outcome = %row.id, %detail, "the product refuses what it took before");
    Ok(Seen { result: ProofResult::Wrong, detail, refused: None, ..seen })
}
