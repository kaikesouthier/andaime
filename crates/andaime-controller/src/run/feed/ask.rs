//! The requests to the plan master, and what the activity list says of them.

use super::due::Action;
use crate::run::flow::{ClusterFlow, is_research_role};
use andaime_store::{Level, NewEvent};

/// How the title of a request for work that goes to the gate starts: health counts them there.
pub(crate) const ASKED_FOR_BUILDS: &str = "The feeder asked for more";

/// The request the plan master gets for a cluster with more idle agents than work for them.
pub(super) fn request(name: &str, c: &ClusterFlow, ask: usize) -> String {
    let work = if is_research_role(&c.role) {
        "the research the builders and the owner need next: research that unblocks an open build \
         task, answers an owner decision or question, or closes a stated requirement or goal gap. \
         Every research task must say what it is for (an open task, an owner question or \
         decision, or an uncovered requirement) and the artifact it produces. Do not add tasks \
         that only repeat, review or polish existing work unless a specific consumer needs it"
    } else {
        "the next pieces of the goal that do not wait on the open chain of tasks, preferring tasks \
         that unblock open work or reduce risk"
    };
    format!(
        "The {name} cluster has {idle} idle {role} agents and {supply} task(s) ready for them or soon to be \
         ({running} running, {gate} in the gate, {sent_back} sent back, {waiting} waiting on others). \
         Add up to {ask} new tasks for the {name} cluster only if genuinely needed; if none are needed, \
         finish without adding tasks and say why. Each new task must be one agent's work and \
         independent of unmerged tasks, so it can start now: {work}. Do not repeat a merged or open task.",
        idle = c.idle,
        supply = c.pending_agent_work,
        role = c.role,
        running = c.running,
        gate = c.gate,
        sent_back = c.sent_back,
        waiting = c.waiting,
    )
}

/// The request the plan master gets when a cluster's ready tasks are blocked by running leases.
pub(super) fn unblock_request(name: &str, c: &ClusterFlow, holders: &[String]) -> String {
    let listed: Vec<String> = c
        .actionable_holders
        .iter()
        .filter(|h| holders.iter().any(|id| id == &h.task))
        .map(|h| {
            format!(
                "{} ({}, owner {}, lease_rev {}{})",
                h.task,
                h.state,
                h.owner.as_deref().unwrap_or("none"),
                h.lease_rev,
                if h.scopes.is_empty() { String::new() } else { format!(", overlaps {}", h.scopes.join(", ")) }
            )
        })
        .collect();
    format!(
        "The {name} cluster has {idle} idle {role} agents and {blocked} ready task(s) that cannot \
         start: lease overlap with running work: {lease}; gate or sent-back work: {gate}; paused \
         work: {paused}. Do not add new tasks for this cluster. Instead, unblock, consolidate or \
         narrow existing tasks: release, merge, split or rebase the blocker, or narrow overlapping \
         leases so ready work can run. Actionable running lease holders (narrow or release their \
         lease with its lease_rev): {listed}. Do not duplicate existing tasks; if nothing can be \
         unblocked, finish without adding tasks and say why.",
        idle = c.idle,
        role = c.role,
        blocked = c.blocked,
        lease = c.blocked_lease,
        gate = c.blocked_gate,
        paused = c.blocked_paused,
        listed = if listed.is_empty() { "none".to_owned() } else { listed.join("; ") },
    )
}

/// The event logged when the feeder asks for new tasks.
pub(super) fn feed_event(planner: String, name: &str, c: &ClusterFlow, ask: usize) -> NewEvent {
    NewEvent {
        level: Level::Note,
        kind: "plan",
        subject: planner,
        title: if is_research_role(&c.role) {
            format!("The feeder asked {name} to look into more")
        } else {
            format!("{ASKED_FOR_BUILDS} {name} work")
        },
        detail: format!(
            "{} idle agents, {} task(s) ready for them or soon to be: asked for up to {ask} tasks ({} running, {} in \
             the gate).",
            c.idle, c.pending_agent_work, c.running, c.gate
        ),
        link: "tasks",
    }
}

/// The event logged when the feeder asks to unblock blocked ready tasks.
pub(super) fn unblock_event(planner: String, name: &str, c: &ClusterFlow, holders: &[String]) -> NewEvent {
    NewEvent {
        level: Level::Note,
        kind: "plan",
        subject: planner,
        title: format!("The feeder asked to unblock {name} work"),
        detail: format!(
            "{} idle agents, {} ready tasks blocked (lease overlap: {}, gate/sent-back: {}, paused: {}): asked to \
             narrow or release running lease holder(s) {} instead of adding new ones.",
            c.idle,
            c.blocked,
            c.blocked_lease,
            c.blocked_gate,
            c.blocked_paused,
            holders.join(", ")
        ),
        link: "tasks",
    }
}

/// The event logged once per throttle episode.
pub(super) fn throttle_event(planner: String, name: &str, reason: &str) -> NewEvent {
    NewEvent {
        level: Level::Note,
        kind: "plan",
        subject: planner,
        title: format!("Planning paused for {name}"),
        detail: reason.to_owned(),
        link: "tasks",
    }
}

/// The event logged once per escalation episode (blocked work a planner cannot fix).
pub(super) fn escalate_event(name: &str, kind: &str, c: &ClusterFlow) -> NewEvent {
    let what = match kind {
        "gate_blocked" => "ready tasks blocked by gate or sent-back holders",
        "paused_blocked" => "ready tasks blocked by paused work",
        "holder_unactionable" => "ready tasks blocked by a non-running lease holder",
        _ => "ready tasks blocked without an actionable planner step",
    };
    NewEvent {
        level: Level::Warn,
        kind: "plan",
        subject: name.to_owned(),
        title: format!("The {name} cluster is stalled: {what}"),
        detail: format!(
            "{} idle agent(s), {} ready task(s) cannot start (lease overlap: {}, gate/sent-back: {}, paused: {}). \
             No planner request is sent: an unblock needs the owner, the overseer or the gate to drain first.",
            c.idle, c.ready, c.blocked_lease, c.blocked_gate, c.blocked_paused
        ),
        link: "tasks",
    }
}

/// What is left to do in a project with outcomes: there, what does not work asks for work and not
/// who is idle, so only the work that is there already is helped along.
pub(super) fn for_what_is_there(mut actions: Vec<Action>) -> Vec<Action> {
    actions.retain(|a| !matches!(a, Action::Fill { .. } | Action::Throttled { .. }));
    actions
}

#[cfg(test)]
#[path = "ask_tests.rs"]
mod tests;
