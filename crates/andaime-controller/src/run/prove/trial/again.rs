//! Whether what was found and mended is gone: the machine runs the same scripts on another main. No model is asked.

use super::super::Recipe;
use super::super::round::Site;
use super::{At, Probe, built, known, proof, say, shows, stopped, why_not};
use crate::run::RunCtx;
use crate::run::gate::{GateError, GateExec, Sealed};
use andaime_store::{AgentState, ProofResult};
use std::collections::BTreeMap;
use std::sync::Arc;

/// What the machine saw of one fault that it had seen before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::run::prove) enum Still {
    Gone,
    There,
    /// The script says neither, and why.
    Unclear(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::run::prove) enum Again {
    Seen(Vec<(Probe, Still)>),
    /// The product did not come up in the closed copy.
    NotStarted(String),
    /// It could not be built, in the open.
    NotBuilt(String),
    /// It was cut short by something that has nothing to do with it.
    Later,
}

/// Runs `probes` of `agent`, each for `secs` seconds at most, on what `at.main` holds.
///
/// # Errors
/// A call could not be made.
pub(in crate::run::prove) async fn again(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    recipe: &Recipe,
    at: At<'_>,
    (agent, probes, secs): (&str, &[Probe], u32),
) -> Result<Again, GateError> {
    known(ctx, agent).await?;
    if stopped(ctx, agent).await {
        return Ok(Again::Later);
    }
    say(ctx, agent, AgentState::Tool, "sees whether what it found is gone").await?;
    let seen = tried(ctx, exec, recipe, at, (Some(agent), probes, secs)).await;
    say(ctx, agent, AgentState::Idle, "").await?;
    match seen {
        Err(GateError::WorkerGone(why)) => {
            tracing::info!(%agent, %why, "what was found is tried again elsewhere");
            Ok(Again::Later)
        }
        seen => seen,
    }
}

/// The same for whoever mends them, on their work: `at.main` is their commit, and no `agent` has a part in it.
///
/// # Errors
/// A call could not be made.
pub(in crate::run::prove) async fn tried(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    recipe: &Recipe,
    at: At<'_>,
    (agent, probes, secs): (Option<&str>, &[Probe], u32),
) -> Result<Again, GateError> {
    let halt = async || match agent {
        Some(agent) => stopped(ctx, agent).await,
        None => ctx.shutdown.is_cancelled(),
    };
    let (open, ids) = (format!("{}.c", at.ids), format!("{}.c.s", at.ids));
    if let Some(seen) = built(ctx, exec, recipe, (at, at.court, &open), BTreeMap::new()).await? {
        return Ok(Again::NotBuilt(seen.detail));
    }
    let sealed = Sealed::new(exec);
    let site = Site { exec: &sealed, cancel: &ctx.shutdown, worker: at.worker, dir: at.court, ids: &ids };
    let (mut turn, mut all) = (0, Vec::new());
    for probe in probes {
        let mut still = Still::Gone;
        // Once is enough for what was there before. That it is gone has to be seen twice.
        for _ in 0..2 {
            if halt().await {
                return Ok(Again::Later);
            }
            turn += 1;
            still = match site.attempt(recipe, ("probe", &proof(&probe.script, secs)), turn).await {
                Ok(tried) if tried.seen.result == ProofResult::NotStarted => {
                    return Ok(Again::NotStarted(why_not(&tried.seen)));
                }
                Ok(tried) => match shows(&tried.seen) {
                    Ok(()) => Still::There,
                    Err(_) if tried.seen.result == ProofResult::Green => Still::Gone,
                    Err(why) => Still::Unclear(why),
                },
                Err(GateError::Worker(why)) => Still::Unclear(why),
                Err(error) => return Err(error),
            };
            if still != Still::Gone {
                break;
            }
        }
        all.push((probe.clone(), still));
    }
    Ok(Again::Seen(all))
}
