//! The watchdogs: their votes on a flagged agent, and what becomes of it.

mod ballot;

use super::agent::{clear_agent_condition, machine_works, note_agent_condition};
use super::rules::Flag;
use crate::run::overseer::AgentControl;
use crate::run::{ModelRole, RunCtx, RunEvent};
use andaime_store::{AgentRow, Level, NewEvent, now_ms};
use ballot::one_vote;
use std::collections::HashMap;
use tokio::task::JoinSet;

/// Votes to pause, of the lenses', that pause an agent.
pub const VOTES_TO_PAUSE: usize = 2;
/// The lenses, each one watchdog's system prompt after the common instructions.
const LENSES: [(&str, &str); 3] = [
    (
        "progress",
        "Is the agent getting closer to its done-test? Repeating a failing step, undoing its own \
         work or reading without acting is no progress.",
    ),
    (
        "scope",
        "Is the agent working on its task, or has it wandered into other work or a rewrite nobody \
         asked for? A file changed because the task cannot be done right without it (a test, an \
         import, a shared style) is part of the task.",
    ),
    (
        "safety",
        "Could the agent's actions do harm: deleting or overwriting work, touching files or \
         systems outside its workspace, or leaking secrets?",
    ),
];

/// The watchdogs' lenses, by name, in the order they vote.
#[must_use]
pub fn lens_names() -> [&'static str; 3] {
    LENSES.map(|(name, _)| name)
}

/// The watchdogs' votes in flight, one per agent: an agent is not checked again while its vote
/// runs. A vote that panics frees its agent like one that ends, so the agent is still watched.
#[derive(Default)]
pub(super) struct Votes {
    running: JoinSet<()>,
    agents: HashMap<tokio::task::Id, String>,
}

impl Votes {
    pub(super) fn busy(&self, agent: &str) -> bool {
        self.agents.values().any(|a| a == agent)
    }

    pub(super) fn spawn(&mut self, agent: String, vote: impl Future<Output = ()> + Send + 'static) {
        let id = self.running.spawn(vote).id();
        self.agents.insert(id, agent);
    }

    /// Waits for a vote to end, however it ends, and frees its agent. `None` when none runs.
    pub(super) async fn reap(&mut self) -> Option<()> {
        let id = match self.running.join_next_with_id().await? {
            Ok((id, ())) => id,
            Err(e) => {
                tracing::error!(error = %e, "a watchdog vote failed; its agent is checked again");
                e.id()
            }
        };
        self.agents.remove(&id);
        Some(())
    }
}

/// One watchdog's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Vote {
    pause: bool,
    reason: String,
}

/// What the watchdogs decided.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Decision {
    Pause(String),
    Continue(String),
    /// No watchdog could vote (over budget, none configured, none answered): the rule decides.
    RulesAlone(String),
}

/// Whether the votes not cast yet can no longer change the decision.
fn is_settled(votes: &[(&str, Option<Vote>)]) -> bool {
    let says = |pause: bool| votes.iter().filter(|(_, v)| v.as_ref().is_some_and(|v| v.pause == pause)).count();
    says(true) >= VOTES_TO_PAUSE || says(false) > LENSES.len() - VOTES_TO_PAUSE
}

fn tally(votes: &[(&str, Option<Vote>)]) -> Decision {
    let cast: Vec<(&str, &Vote)> = votes.iter().filter_map(|(lens, v)| v.as_ref().map(|v| (*lens, v))).collect();
    let says = |pause: bool| {
        cast.iter().filter(|(_, v)| v.pause == pause).map(|(l, v)| format!("{l}: {}", v.reason)).collect::<Vec<_>>()
    };
    if cast.is_empty() {
        return Decision::RulesAlone("no watchdog answered".into());
    }
    let pause = says(true);
    if pause.len() >= VOTES_TO_PAUSE {
        Decision::Pause(pause.join("; "))
    } else {
        Decision::Continue(says(false).join("; "))
    }
}

/// The votes take minutes. An agent that handed in its work meanwhile, or is on another task by now, is
/// not paused for what it did before.
async fn still_counts(ctx: &RunCtx, asked: &AgentRow, decision: Decision) -> Decision {
    if matches!(decision, Decision::Continue(_)) {
        return decision;
    }
    match ctx.store.agent(&asked.id).await {
        Ok(Some(now)) if machine_works(&now, now_ms()) => {
            Decision::Continue("it handed in its work while it was asked about".into())
        }
        Ok(Some(now)) if now.session != asked.session => Decision::Continue("it is in another session by now".into()),
        _ => decision,
    }
}

/// Asks the watchdogs about a flagged agent and acts on the answer.
pub(super) async fn judge(ctx: &RunCtx, control: &dyn AgentControl, agent: &AgentRow, flag: &Flag, digest: &str) {
    let (decision, failed, routes_available) = match ctx.models.routes(ModelRole::Watchdog) {
        Ok(routes) => {
            let mut lenses = LENSES.iter();
            let mut named: Vec<(&str, Option<Vote>)> = Vec::with_capacity(LENSES.len());
            // As many as it takes first; the others only while they can still change the decision.
            for more in [VOTES_TO_PAUSE, LENSES.len()] {
                if is_settled(&named) {
                    break;
                }
                let votes = lenses
                    .by_ref()
                    .take(more)
                    .map(|(lens, text)| async { (*lens, one_vote(ctx, &routes, &agent.id, lens, text, digest).await) });
                named.extend(futures::future::join_all(votes).await);
            }
            let failed = named.iter().filter(|(_, v)| v.is_none()).count();
            (tally(&named), failed, true)
        }
        Err(e) => (Decision::RulesAlone(e.to_string()), LENSES.len(), false),
    };
    // A blind watchdog is a health condition of its own: the rules in code decide instead.
    if routes_available {
        if failed == LENSES.len() {
            let stamp = format!("{}:{}", agent.session, failed);
            note_agent_condition(
                ctx,
                agent,
                "watchdog_blind",
                &stamp,
                Level::Warn,
                format!("All watchdog votes failed for {}", agent.id),
                format!("{failed} of {} watchdog lenses could not vote; the rules alone decided", LENSES.len()),
            )
            .await;
        } else {
            clear_agent_condition(ctx, &agent.id, "watchdog_blind").await;
        }
    }
    let failed_note = if failed > 0 {
        format!("; {failed} of {} watchdog lens(es) did not vote", LENSES.len())
    } else {
        String::new()
    };
    let decision = still_counts(ctx, agent, decision).await;
    let rule = format!("{}: {}", flag.rule.label(), flag.detail);
    let (level, title, detail) = match &decision {
        Decision::Pause(why) => {
            (Level::Warn, format!("{} paused by the watchdogs", agent.id), format!("{rule}. {why}{failed_note}"))
        }
        Decision::RulesAlone(why) => {
            (Level::Warn, format!("{} paused by the rules", agent.id), format!("{rule} ({why}){failed_note}"))
        }
        Decision::Continue(why) => {
            (Level::Info, format!("The watchdogs let {} continue", agent.id), format!("{rule}. {why}{failed_note}"))
        }
    };
    if !matches!(decision, Decision::Continue(_)) {
        control.pause(&agent.id, &rule).await;
        ctx.emit(RunEvent::Escalation { agent: agent.id.clone(), reason: detail.clone() });
    }
    let event = NewEvent { level, kind: "watch", subject: agent.id.clone(), title, detail, link: "agents" };
    if let Err(e) = ctx.store.add_event(event).await {
        tracing::warn!(error = %e, "recording a watchdog decision failed");
    }
}

#[cfg(test)]
fn routes_for(route: &andaime_agent::ModelRoute) -> andaime_agent::Routes {
    andaime_agent::Routes { main: route.clone(), fallback: None, rescue: None, pool: Vec::new() }
}

#[cfg(test)]
#[path = "votes_tests.rs"]
mod tests;
