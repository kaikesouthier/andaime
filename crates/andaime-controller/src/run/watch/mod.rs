//! Rules in code over an agent's recent turns, and the watchdogs a flag wakes.
//!
//! The rules read what the store holds of an agent's session: the same tool error three times
//! in a row, no new passing test, file change or note for 20 minutes, the same edit undone three
//! times, a write outside the task's file lease. A flag starts single-turn votes on
//! [`ModelRole::Watchdog`], one per lens (progress, scope, safety): two in parallel, and the third
//! when those do not agree. Two votes to pause pause the agent and escalate to the overseer. Past the paid provider's cap, or when no
//! watchdog answers, the rule alone pauses.

mod agent;
mod health;
mod retry;
mod rules;
#[cfg(test)]
mod testkit;
mod votes;

pub(crate) use agent::FINISH;
pub(in crate::run) use agent::{machine_works, owner_makes_progress, worked_on};
pub use rules::{CallRecord, Evidence, Flag, REPEATS, Rule, STALL, check_rules};
pub use votes::{VOTES_TO_PAUSE, lens_names};

use super::done::is_done;
use super::overseer::AgentControl;
use super::{RunCtx, RunEvent, run_paused};
use crate::overview::IssueSeverity;
use agent::{Checked, all_agents, check_agent};
use health::check_run_health;
use retry::{AutoRetry, retry_paused};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use votes::{Votes, judge};

/// The watchdogs' common instructions.
const WATCHDOG: &str = include_str!("../../../../andaime-agent/src/prompts/watchdog.md");

/// The stall rule needs the clock: every agent is checked this often.
const CHECK_EVERY: Duration = Duration::from_secs(60);
/// An agent is checked at most this often on its own events.
const MIN_GAP: Duration = Duration::from_secs(2);

// ---- the loop -----------------------------------------------------------------------------------

/// Where the rules last flagged an agent: they look only at what came after.
#[derive(Clone, Copy, Debug)]
struct Mark {
    session: u32,
    seq: u64,
    at: i64,
}

/// Watches every agent of the run until shutdown: on its events (at most every two seconds)
/// and every minute for the stall rule. It listens to the run's events from this call on.
pub fn run_watch(ctx: RunCtx, control: Arc<dyn AgentControl>) -> impl Future<Output = ()> + Send {
    let events = ctx.events.subscribe();
    watch_loop(ctx, control, events)
}

async fn watch_loop(ctx: RunCtx, control: Arc<dyn AgentControl>, mut events: broadcast::Receiver<RunEvent>) {
    let mut marks: HashMap<String, Mark> = HashMap::new();
    // Agents last seen not working: their stall clock starts again when they are back.
    let mut away: HashSet<String> = HashSet::new();
    let mut checked: HashMap<String, tokio::time::Instant> = HashMap::new();
    let mut votes = Votes::default();
    let mut retry = AutoRetry::default();
    // Stalled-helper signatures by child id, separate from the agent rule marks.
    let mut helper_marks: HashMap<String, String> = HashMap::new();
    // Active health episodes, so each issue is announced and escalated once per episode.
    let mut health_active: BTreeMap<String, IssueSeverity> = BTreeMap::new();
    let mut tick = tokio::time::interval(CHECK_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let due: Vec<String> = tokio::select! {
            biased;
            () = ctx.shutdown.cancelled() => return,
            Some(()) = votes.reap() => continue,
            e = events.recv() => match e {
                Ok(RunEvent::Agent { id }) => {
                    let now = tokio::time::Instant::now();
                    if checked.get(&id).is_some_and(|t| now.duration_since(*t) < MIN_GAP) {
                        continue;
                    }
                    checked.insert(id.clone(), now);
                    vec![id]
                }
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Lagged(_)) => all_agents(&ctx).await,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            _ = tick.tick() => {
                retry_paused(&ctx, &control, &mut retry).await;
                super::helpers::escalate_stalled_helpers(&ctx, &mut helper_marks).await;
                check_run_health(&ctx, &mut health_active).await;
                all_agents(&ctx).await
            },
        };
        for id in due {
            if votes.busy(&id) {
                continue;
            }
            match check_agent(&ctx, &id, marks.get(&id).copied(), away.contains(&id)).await {
                Ok(Checked::Away) => {
                    away.insert(id);
                }
                Ok(Checked::Back(mark)) => {
                    away.remove(&id);
                    marks.insert(id, mark);
                }
                Ok(Checked::Flagged(found)) => {
                    let (agent, flag, mark, digest) = *found;
                    // A done run spends nothing more: no watchdog votes.
                    if is_done(&ctx).await {
                        tracing::info!("the run is done: the watchdogs stop");
                        return;
                    }
                    // A paused run spends nothing: no vote now; the rule flags it again after
                    // the resume.
                    if run_paused(&ctx).await {
                        continue;
                    }
                    tracing::info!(agent = %id, rule = ?flag.rule, detail = %flag.detail, "a rule flagged an agent");
                    marks.insert(id.clone(), mark);
                    let (ctx, control) = (ctx.clone(), Arc::clone(&control));
                    votes.spawn(id.clone(), async move {
                        judge(&ctx, control.as_ref(), &agent, &flag, &digest).await;
                    });
                }
                Ok(Checked::Quiet) => {}
                Err(e) => tracing::warn!(agent = %id, error = %e, "checking an agent failed"),
            }
        }
    }
}
