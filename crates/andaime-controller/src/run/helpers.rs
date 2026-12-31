//! Helper task tracking: which open helper children cannot make progress, the digest line,
//! and the watch tick's escalation of stalled helpers.

use super::done::is_done;
use super::lease::Occupancy;
use super::{RunCtx, RunEvent, run_paused};
use andaime_store::lease::LeasePolicy;
use andaime_store::{AgentRow, AgentState, HelperTotals, Level, NewEvent, TaskRow, TaskState};
use std::collections::{HashMap, HashSet};

/// An open helper child of an open parent that cannot make progress now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HelperStall {
    pub child: String,
    pub parent: String,
    pub state: TaskState,
    pub owner: Option<String>,
    pub why: String,
}

/// The agents of the run that are blocked at a helper barrier: they own a running task with at
/// least one open helper child and so cannot finish it until that child closes.
fn barrier_blocked(tasks: &[TaskRow], agents: &[AgentRow]) -> HashSet<String> {
    let open_children: HashSet<&str> =
        tasks.iter().filter(|t| t.state.is_open()).filter_map(|t| t.data.parent.as_deref()).collect();
    let running_parents: HashSet<&str> = tasks
        .iter()
        .filter(|t| t.state == TaskState::Running && open_children.contains(t.id.as_str()))
        .map(|t| t.id.as_str())
        .collect();
    agents
        .iter()
        .filter(|a| a.task_id.as_deref().is_some_and(|id| running_parents.contains(id)))
        .map(|a| a.id.clone())
        .collect()
}

/// Whether `agent` can take work now: an agent with no worker yet (unplaced) is not ruled out,
/// while one whose known worker is offline, draining or excluded is unavailable.
fn agent_worker_usable(agent: &AgentRow, online: &HashSet<String>) -> bool {
    agent.worker_id.as_deref().is_none_or(|w| online.contains(w))
}

/// Whether some agent of `cluster` other than the parent's owner is non-held, not blocked at a
/// helper barrier, on a usable worker, and so could take the child.
fn has_other_agent(
    cluster: &str,
    parent_owner: Option<&str>,
    agents: &[AgentRow],
    blocked: &HashSet<String>,
    online: &HashSet<String>,
) -> bool {
    agents.iter().any(|a| {
        a.cluster == cluster
            && Some(a.id.as_str()) != parent_owner
            && !matches!(a.state, AgentState::Paused | AgentState::Stopped)
            && !blocked.contains(&a.id)
            && agent_worker_usable(a, online)
    })
}

/// The agents of `cluster` that are not held, not barrier-blocked and not the parent's owner but
/// sit on a worker that is offline, draining or excluded.
fn agents_on_unusable_workers(
    cluster: &str,
    parent_owner: Option<&str>,
    agents: &[AgentRow],
    blocked: &HashSet<String>,
    online: &HashSet<String>,
) -> bool {
    agents.iter().any(|a| {
        a.cluster == cluster
            && Some(a.id.as_str()) != parent_owner
            && !matches!(a.state, AgentState::Paused | AgentState::Stopped)
            && !blocked.contains(&a.id)
            && !agent_worker_usable(a, online)
    })
}

/// Why an open child's recorded owner agent cannot serve it, if any.
fn owner_unavailable(owner: &str, agents: &[AgentRow], online: &HashSet<String>) -> Option<String> {
    match agents.iter().find(|a| a.id == owner) {
        None => Some(format!("its agent {owner} is not in this run")),
        Some(a) if matches!(a.state, AgentState::Paused | AgentState::Stopped) => {
            Some(format!("its agent {owner} is paused/stopped"))
        }
        Some(a) if !agent_worker_usable(a, online) => Some(format!("its agent {owner} is on an unavailable worker")),
        Some(_) => None,
    }
}

/// Pure: open children of open parents that cannot make progress now.
pub(crate) fn stalled_helpers(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    online: &HashSet<String>,
    working: &HashSet<String>,
    policy: LeasePolicy,
) -> Vec<HelperStall> {
    let by_id: HashMap<&str, &TaskRow> = tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    let blocked = barrier_blocked(tasks, agents);
    let occ = Occupancy::of(tasks, agents, working, policy);
    let mut out = Vec::new();
    for child in tasks {
        if !child.state.is_open() {
            continue;
        }
        let Some(parent_id) = child.data.parent.as_deref() else { continue };
        let Some(parent) = by_id.get(parent_id) else { continue };
        if !parent.state.is_open() {
            continue;
        }
        let lease_block =
            || occ.conflict(child).map(|holder| format!("its lease is blocked by {} ({})", holder.id, holder.state));
        let no_agent = || {
            if agents_on_unusable_workers(&child.cluster, parent.owner.as_deref(), agents, &blocked, online) {
                Some(format!(
                    "no other agent of cluster `{}` is available (its worker is unavailable: offline, draining or \
                     excluded)",
                    child.cluster
                ))
            } else {
                Some(format!("no other agent of cluster `{}` is available", child.cluster))
            }
        };
        let why = match child.state {
            TaskState::Paused => Some("paused (held by the gate or the overseer)".to_owned()),
            TaskState::Running => match child.owner.as_deref() {
                None => Some("it has no owner agent".to_owned()),
                Some(owner) => owner_unavailable(owner, agents, online),
            },
            TaskState::SentBack if child.owner.is_some() => {
                let owner = child.owner.as_deref().unwrap_or_default();
                owner_unavailable(owner, agents, online).or_else(lease_block)
            }
            TaskState::Ready | TaskState::SentBack => lease_block().or_else(|| {
                if has_other_agent(&child.cluster, parent.owner.as_deref(), agents, &blocked, online) {
                    None
                } else {
                    no_agent()
                }
            }),
            _ => None,
        };
        if let Some(why) = why {
            out.push(HelperStall {
                child: child.id.clone(),
                parent: parent_id.to_owned(),
                state: child.state,
                owner: child.owner.clone(),
                why,
            });
        }
    }
    out
}

/// Digest line for the run's helper tasks; empty when the run has no helper tasks. `tasks` are the
/// run's open tasks; `helpers` counts every helper row the run ever had and the deepest of them.
pub(crate) fn helper_summary(
    tasks: &[TaskRow],
    helpers: HelperTotals,
    agents: &[AgentRow],
    online: &HashSet<String>,
    working: &HashSet<String>,
    policy: LeasePolicy,
) -> String {
    if helpers.total == 0 {
        return String::new();
    }
    let open_helpers: Vec<&TaskRow> = tasks.iter().filter(|t| t.data.parent.is_some()).collect();
    let total = helpers.total;
    let open = open_helpers.len();
    let max_depth = helpers.max_depth;
    let open_parents: HashSet<&str> = open_helpers.iter().filter_map(|t| t.data.parent.as_deref()).collect();
    let parents: Vec<&TaskRow> =
        tasks.iter().filter(|t| t.state == TaskState::Running && open_parents.contains(t.id.as_str())).collect();
    let ids = if parents.is_empty() {
        "none".to_owned()
    } else {
        parents.iter().map(|t| t.id.as_str()).collect::<Vec<_>>().join(", ")
    };
    let stalled = stalled_helpers(tasks, agents, online, working, policy).len();
    format!(
        "- Helper tasks: {open} open of {total} ({max_depth} depth); parents waiting at finish: {} ({ids}); paused or \
         held helpers: {stalled}.",
        parents.len()
    )
}

/// The watch tick's stalled-helper escalation: one escalation per child signature; a standing
/// stall does not repeat every minute, while a changed owner/state or a new episode escalates
/// again.
pub(crate) async fn escalate_stalled_helpers(ctx: &RunCtx, marks: &mut HashMap<String, String>) {
    if run_paused(ctx).await || is_done(ctx).await {
        return;
    }
    let tasks = match ctx.store.open_tasks(ctx.run_id).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "listing open tasks for stalled helper escalation failed");
            return;
        }
    };
    let agents = match ctx.store.agents(ctx.run_id).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(error = %e, "listing agents for stalled helper escalation failed");
            return;
        }
    };
    let online: HashSet<String> = ctx
        .hub
        .live_workers()
        .into_iter()
        .filter(|w| !w.draining && !ctx.settings.exclude_workers.contains(&w.id))
        .map(|w| w.id)
        .collect();
    let working = HashSet::new();
    let stalls = stalled_helpers(&tasks, &agents, &online, &working, ctx.settings.lease_policy);
    let parents: HashMap<&str, &TaskRow> = tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    let mut current = HashMap::new();
    for stall in &stalls {
        let owner_state =
            stall.owner.as_deref().and_then(|owner| agents.iter().find(|a| a.id == owner).map(|a| a.state));
        let signature = format!("{}:{:?}:{}", stall.state, owner_state, stall.why);
        current.insert(stall.child.clone(), signature.clone());
        if marks.get(&stall.child) == Some(&signature) {
            continue;
        }
        marks.insert(stall.child.clone(), signature);
        let parent_owner = parents.get(stall.parent.as_str()).and_then(|p| p.owner.clone());
        let reason = format!(
            "helper {} of {} is {}: {}; {} cannot finish until {} merges or is replaced",
            stall.child, stall.parent, stall.state, stall.why, stall.parent, stall.child
        );
        tracing::warn!(
            helper = %stall.child,
            parent = %stall.parent,
            state = %stall.state,
            why = %stall.why,
            "stalled helper task"
        );
        ctx.emit(RunEvent::Escalation {
            agent: parent_owner.unwrap_or_else(|| "helper".into()),
            reason: reason.clone(),
        });
        let event = NewEvent {
            level: Level::Warn,
            kind: "watch",
            subject: stall.child.clone(),
            title: format!("Helper {} of {} is stalled", stall.child, stall.parent),
            detail: reason,
            link: "tasks",
        };
        if let Err(e) = ctx.store.add_event(event).await {
            tracing::warn!(error = %e, "recording a stalled helper escalation failed");
        }
    }
    marks.retain(|child, _| current.contains_key(child));
}

#[cfg(test)]
#[path = "helpers_tests.rs"]
mod tests;
