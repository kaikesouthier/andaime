//! Agents that a passing fault paused are let go again, each time after a longer wait.

use crate::run::api::owner_hold_reason;
use crate::run::done::is_done;
use crate::run::overseer::{AgentControl, PAUSE, PAUSED_BY};
use crate::run::supervisor::{EVACUATION_PAUSED_PREFIX, WORKER_UNAVAILABLE_PREFIX};
use crate::run::{RunCtx, run_paused};
use andaime_store::{AgentState, now_ms};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// A rule- or watchdog-paused agent, or a parked session, gets another try after this long.
const AUTO_RETRY_FIRST: Duration = Duration::from_secs(10 * 60);
/// The longest wait between automatic retries of an agent that keeps getting paused.
const AUTO_RETRY_MAX: Duration = Duration::from_secs(60 * 60);
/// How long an agent must stay unpaused before its retry backoff resets.
const AUTO_RETRY_RESET: Duration = Duration::from_secs(30 * 60);

/// Automatic second chances for agents paused by a rule, the watchdogs or a parked session, and
/// the end of the overseer's pauses. Owner holds, turn-limit parks and worker evacuation holds
/// are never lifted here: those need a person, the control agents or the supervisor's own
/// recovery. Each retry doubles the wait, capped, so a hopeless loop
/// costs one attempt per hour rather than churning.
#[derive(Default)]
pub(super) struct AutoRetry {
    attempts: HashMap<String, u32>,
    resumed: HashMap<String, tokio::time::Instant>,
    /// When this process first saw each agent paused, for those an older version paused: it kept no time.
    paused_since: HashMap<String, tokio::time::Instant>,
}

impl AutoRetry {
    /// How long a paused agent waits before it goes on.
    fn wait(&self, agent: &str, reason: &str) -> Duration {
        if reason.starts_with(PAUSED_BY) {
            return PAUSE;
        }
        let n = self.attempts.get(agent).copied().unwrap_or(0).min(3);
        AUTO_RETRY_FIRST.saturating_mul(1u32 << n).min(AUTO_RETRY_MAX)
    }
}

/// Whether a paused agent's reason is a transient stall the watch may retry on its own.
fn auto_retry_eligible(reason: &str) -> bool {
    let reason = reason.trim();
    if reason.is_empty() || owner_hold_reason(reason) {
        return false;
    }
    if reason.starts_with("Restarting from its checkpoint.") {
        return false;
    }
    if reason.starts_with(EVACUATION_PAUSED_PREFIX) || reason.starts_with(WORKER_UNAVAILABLE_PREFIX) {
        return false;
    }
    true
}

/// Gives paused agents another try after their cooldown. It lifts pauses made by a rule, by
/// the watchdogs, by a parked session or by the overseer, but never an owner hold, a restart
/// marker or a worker evacuation hold. A successful retry also leaves a short hint in the agent's
/// inbox so it changes approach instead of repeating the loop that paused it.
pub(super) async fn retry_paused(ctx: &RunCtx, control: &Arc<dyn AgentControl>, retry: &mut AutoRetry) {
    if run_paused(ctx).await || is_done(ctx).await {
        return;
    }
    let agents = match ctx.store.agents(ctx.run_id).await {
        Ok(agents) => agents,
        Err(e) => {
            tracing::warn!(error = %e, "listing agents for automatic retries failed");
            return;
        }
    };
    let (now, now_inst) = (now_ms(), tokio::time::Instant::now());
    for agent in &agents {
        if agent.state != AgentState::Paused {
            // Once an agent has stayed healthy past the reset window, its next pause starts
            // the backoff from the shortest wait again.
            retry.paused_since.remove(&agent.id);
            if retry.resumed.get(&agent.id).is_some_and(|t| now_inst.duration_since(*t) >= AUTO_RETRY_RESET) {
                retry.resumed.remove(&agent.id);
                retry.attempts.remove(&agent.id);
            }
            continue;
        }
        if !auto_retry_eligible(&agent.paused_reason) {
            continue;
        }
        let seen = *retry.paused_since.entry(agent.id.clone()).or_insert(now_inst);
        let paused_for = match agent.paused_at() {
            Some(at) => Duration::from_millis(u64::try_from(now.saturating_sub(at)).unwrap_or(0)),
            None => now_inst.duration_since(seen),
        };
        if paused_for < retry.wait(&agent.id, &agent.paused_reason) {
            continue;
        }
        match control.resume(&agent.id).await {
            Ok(()) => {
                retry.paused_since.remove(&agent.id);
                let attempts = retry.attempts.entry(agent.id.clone()).or_insert(0);
                *attempts = attempts.saturating_add(1);
                retry.resumed.insert(agent.id.clone(), now_inst);
                let reason = agent.paused_reason.trim().trim_end_matches('.');
                let hint = match reason.strip_prefix(PAUSED_BY) {
                    Some(reason) => format!(
                        "The overseer had paused you:{reason}. Its pause is over. Main moved on meanwhile, so bring it into your branch first; then go on with your task."
                    ),
                    None => format!(
                        "Automatic retry: you were paused because {reason}. Try a different approach now; if something outside your control blocks you, record the blocker and finish instead of repeating the same steps."
                    ),
                };
                control.message(&agent.id, &hint).await;
                tracing::info!(agent = %agent.id, attempts = *attempts, reason = %agent.paused_reason, "a paused agent got another try after its cooldown");
            }
            Err(error) => {
                tracing::info!(agent = %agent.id, %error, "a paused agent could not be resumed yet; it will be tried again");
            }
        }
    }
}

#[cfg(test)]
#[path = "retry_tests.rs"]
mod tests;
