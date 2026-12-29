//! What is wrong with the run as a whole, told once when it begins and once when it is over.

use crate::overview::{
    HEALTH_AGENT, HEALTH_CLEARED_PREFIX, HEALTH_EVENT_KIND, HealthIssue, IssueSeverity, RunHealth, health_now,
};
use crate::run::flow::{FlowLimits, gate_is_full, says_agents_idle};
use crate::run::{RunCtx, RunEvent};
use andaime_store::{Level, NewEvent, now_ms};
use std::collections::{BTreeMap, HashSet};

/// Runs the periodic run-level health check and records episode events.
pub(super) async fn check_run_health(ctx: &RunCtx, active: &mut BTreeMap<String, IssueSeverity>) {
    match health_now(ctx, now_ms()).await {
        Ok(health) => {
            record_health_episodes(ctx, active, &health).await;
        }
        Err(e) => tracing::warn!(error = %e, "the run-level health check failed"),
    }
}

/// What one health assessment changes in the episode memory: issues to announce (new or worse),
/// and the ids that cleared.
fn episode_changes<'a>(
    active: &BTreeMap<String, IssueSeverity>,
    health: &'a RunHealth,
) -> (Vec<&'a HealthIssue>, Vec<String>) {
    let enters: Vec<&HealthIssue> =
        health.issues.iter().filter(|i| active.get(&i.id).copied() != Some(i.severity)).collect();
    let current: HashSet<&str> = health.issues.iter().map(|i| i.id.as_str()).collect();
    let clears: Vec<String> = active.keys().filter(|id| !current.contains(id.as_str())).cloned().collect();
    (enters, clears)
}

fn health_event_level(severity: IssueSeverity) -> Level {
    match severity {
        IssueSeverity::Bad => Level::Bad,
        IssueSeverity::Warn => Level::Warn,
        IssueSeverity::Constrained => Level::Note,
    }
}

/// Whether the gate takes no new build work now.
async fn gate_full(ctx: &RunCtx, health: &RunHealth) -> bool {
    let in_gate = health.gate.queued.saturating_add(health.gate.checking) as usize;
    match ctx.store.open_tasks(ctx.run_id).await {
        Ok(tasks) => gate_is_full(&tasks, in_gate, &FlowLimits::for_settings(&ctx.settings)),
        Err(e) => {
            tracing::warn!(error = %e, "could not read whether the gate is full");
            false
        }
    }
}

/// Records one health event per episode: an enter event (and an escalation for warning or worse)
/// when an issue appears or worsens, and a clear event when it goes away. Returns the entered and
/// cleared ids.
async fn record_health_episodes(
    ctx: &RunCtx,
    active: &mut BTreeMap<String, IssueSeverity>,
    health: &RunHealth,
) -> (Vec<String>, Vec<String>) {
    let (enters, clears) = episode_changes(active, health);
    let mut entered = Vec::with_capacity(enters.len());
    for issue in enters {
        let remediation = issue.remediation_line().map(|line| format!(" ({line})")).unwrap_or_default();
        let event = NewEvent {
            level: health_event_level(issue.severity),
            kind: HEALTH_EVENT_KIND,
            subject: issue.id.clone(),
            title: format!("Health: {}", issue.title),
            detail: format!("{} [{}] cause: {}{remediation}", issue.detail, issue.evidence.join(" "), issue.cause),
            link: "overview",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, issue = %issue.id, "recording a health event failed");
        }
        // Agents that wait for a full gate are no fault the overseer could mend: only the panel says so.
        let by_design = says_agents_idle(&issue.id) && gate_full(ctx, health).await;
        if issue.severity >= IssueSeverity::Warn && !by_design {
            let remediation = issue.remediation_line().map(|line| format!(" ({line})")).unwrap_or_default();
            ctx.emit(RunEvent::Escalation {
                agent: HEALTH_AGENT.into(),
                reason: format!(
                    "[{}] {}: {} (cause: {}){remediation}",
                    issue.severity.as_str(),
                    issue.title,
                    issue.detail,
                    issue.cause
                ),
            });
        }
        tracing::info!(issue = %issue.id, severity = issue.severity.as_str(), "health issue entered: {}", issue.title);
        active.insert(issue.id.clone(), issue.severity);
        entered.push(issue.id.clone());
    }
    for id in &clears {
        let event = NewEvent {
            level: Level::Note,
            kind: HEALTH_EVENT_KIND,
            subject: id.clone(),
            title: format!("{HEALTH_CLEARED_PREFIX}{id}"),
            detail: "The condition is no longer present.".into(),
            link: "overview",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, issue = %id, "recording a health clear failed");
        }
        tracing::info!(issue = %id, "health issue cleared");
        active.remove(id);
    }
    (entered, clears)
}

#[cfg(test)]
#[path = "health_tests.rs"]
mod tests;
