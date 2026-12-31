//! The overseer's run digest and its liveness and unblocker formatters.

mod gate;
mod lines;
mod money;
mod said;
mod state;
#[cfg(test)]
mod testkit;

pub(crate) use lines::DATA_NOTE;

use super::OWNER;
use crate::overview::health_with_rows;
use crate::run::RunCtx;
use crate::run::flow::{FlowLimits, gate_is_full, says_agents_idle};
use crate::run::plan::{queued_plans, quote};
use andaime_store::{AgentRow, CardKind, RunRow, StoreError, TaskRow, now_ms};
use gate::Gate;
use lines::{Hints, MAX_LISTED, STATUS_CHARS, health_lines, liveness_lines};
use said::{on_one_line, own_acts, owner_words};
use std::collections::{HashSet, VecDeque};
use std::fmt::Write as _;

/// An agent's escalation reason or pause reason in the digest is cut to this many characters.
const REASON_CHARS: usize = 400;

/// One escalation in the digest: the owner's words as they are, on one line; anything else
/// quoted, as data.
fn escalation_line(agent: &str, reason: &str) -> String {
    if agent == OWNER {
        format!("- {OWNER}: {}", on_one_line(reason, usize::MAX))
    } else {
        format!("- {agent}: {}", quote(reason, REASON_CHARS))
    }
}

/// The run's digest, as the overseer reviews it and the desk reads it. The head (goal,
/// done-test) is the same for every review of the run; the volatile parts follow, always in the
/// same order.
pub(crate) async fn digest(
    ctx: &RunCtx,
    escalations: &VecDeque<(String, String)>,
    working: &HashSet<String>,
) -> Result<String, StoreError> {
    digest_at(ctx, escalations, working, now_ms()).await
}

async fn digest_at(
    ctx: &RunCtx,
    escalations: &VecDeque<(String, String)>,
    working: &HashSet<String>,
    now: i64,
) -> Result<String, StoreError> {
    let mut d = String::with_capacity(4096);
    d.push_str(&state::head(&ctx.settings));
    d.push_str(&state::phase(ctx).await?);
    d.push_str(&state::first_wave(ctx).await?);
    d.push_str(&state::outcomes(ctx).await?);

    let counts = ctx.store.task_counts(ctx.run_id).await?;
    let open = ctx.store.open_tasks(ctx.run_id).await?;
    let helpers = ctx.store.helper_totals(ctx.run_id).await?;
    d.push_str(&state::tasks(&counts, &open, ctx.settings.lease_policy));
    let all_agents = ctx.store.agents(ctx.run_id).await?;
    let agents: Vec<AgentRow> = all_agents.iter().filter(|a| !a.is_retired()).cloned().collect();
    d.push_str(&state::agents(&agents));
    d.push_str(&owner_words(ctx, &agents, escalations, now).await?);
    d.push_str(&own_acts(ctx, now).await?);
    d.push_str(&state::liveness(ctx, &agents, now).await?);

    let gate = Gate::of(ctx, now).await?;
    let limits = FlowLimits::for_settings(&ctx.settings);
    let hints = Hints {
        agents: &agents,
        tasks: &open,
        helpers,
        working,
        pools: ctx.models.schedulers(),
        online: &online(ctx),
        gate: &gate.queue,
        now,
        policy: ctx.settings.lease_policy,
        limits: &limits,
    };
    let _ = write!(d, "\n## Unblocker hints\n\n{}", hints.lines());
    d.push_str(&crate::run::models::accounts::told(&ctx.models.accounts()));
    d.push_str(&gate.section(&open));
    d.push_str(&plans(ctx).await);
    let run = ctx.store.run_by_id(ctx.run_id).await?;
    let gate_full = gate_is_full(&open, gate.queue.waiting(), &limits);
    d.push_str(&health(ctx, now, gate_full, run.as_ref(), &open, &all_agents).await?);

    d.push_str(&escalated(escalations));
    d.push_str(&questions(ctx).await?);
    d.push_str(&money::spend(ctx));
    d.push_str(&money::own_model(ctx));
    Ok(d)
}

/// The workers that take work now.
fn online(ctx: &RunCtx) -> HashSet<String> {
    let live = ctx.hub.live_workers().into_iter();
    live.filter(|w| !w.draining && !ctx.settings.exclude_workers.contains(&w.id)).map(|w| w.id).collect()
}

async fn plans(ctx: &RunCtx) -> String {
    let plans = queued_plans(ctx).await;
    format!("\n## Plans running and waiting\n\n{}", if plans.is_empty() { "None.\n" } else { &plans })
}

async fn health(
    ctx: &RunCtx,
    now: i64,
    gate_full: bool,
    run: Option<&RunRow>,
    open: &[TaskRow],
    agents: &[AgentRow],
) -> Result<String, StoreError> {
    let mut health = health_with_rows(ctx, run, open, agents, now).await?;
    if gate_full {
        // Agents that wait for a full gate are no fault, and nothing the overseer does helps them.
        health.issues.retain(|i| !says_agents_idle(&i.id));
    }
    Ok(format!("\n## Run health\n\n{}", health_lines(&health, now)))
}

fn escalated(escalations: &VecDeque<(String, String)>) -> String {
    let mut d = "\n## Escalations since the last review\n\n".to_owned();
    if escalations.is_empty() {
        d.push_str("None.\n");
    }
    for (agent, reason) in escalations {
        let _ = writeln!(d, "{}", escalation_line(agent, reason));
    }
    d
}

async fn questions(ctx: &RunCtx) -> Result<String, StoreError> {
    let mut d = "\n## Questions waiting for the owner\n\n".to_owned();
    let mut asks = ctx.store.open_cards(ctx.run_id).await?;
    asks.retain(|c| c.kind == CardKind::Decision);
    if asks.is_empty() {
        d.push_str("None.\n");
    }
    for c in &asks {
        let _ = write!(d, "- D-{} ({}): {}", c.id, c.matter, quote(&c.title, REASON_CHARS));
        if !c.waiting.is_empty() {
            let _ = write!(d, "; waiting on it: {}", quote(&c.waiting, REASON_CHARS));
        }
        d.push('\n');
    }
    Ok(d)
}

/// Whether `agent` is the one that reads the digest.
fn is_overseer(agent: &AgentRow) -> bool {
    agent.role == "overseer"
}

#[cfg(test)]
mod tests;
