//! Which task goes to which agent, from what the run looks like now.

use super::OWNER_WAIT_MS;
use crate::run::first::urgency;
use crate::run::flow::{FlowLimits, gate_bound};
use crate::run::lease::Occupancy;
use andaime_agent::Priority;
use andaime_store::{AgentRow, AgentState, LeasePolicy, TaskRow, TaskState};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

/// A task's priority by its name: `control`, `path`, `normal` (the default), `improve`.
#[must_use]
pub fn priority_of(name: &str) -> Priority {
    match name.trim().to_ascii_lowercase().as_str() {
        "control" | "p0" => Priority::Control,
        "path" | "critical" | "high" | "p1" => Priority::Path,
        "improve" | "low" | "p3" => Priority::Improve,
        _ => Priority::Normal,
    }
}

/// The agents at work on a task they run now.
pub(super) fn at_work(tasks: &[TaskRow]) -> HashSet<&str> {
    tasks.iter().filter(|t| t.state == TaskState::Running).filter_map(|t| t.owner.as_deref()).collect()
}

/// Whether sent-back work no longer waits for its owner, which is paused, stopped, gone or busy
/// with another task: any agent of the cluster may take it then, from the pushed branch. Work on
/// the path, which other work waits for, does not wait at all for an owner in `elsewhere`, the
/// agents at work on another task: that takes many times [`OWNER_WAIT_MS`].
pub(super) fn given_up_on_owner(task: &TaskRow, now: i64, elsewhere: &HashSet<&str>) -> bool {
    let busy = || task.owner.as_deref().is_some_and(|owner| elsewhere.contains(owner));
    task.state == TaskState::SentBack
        && (now.saturating_sub(task.updated_at) >= OWNER_WAIT_MS
            || (priority_of(&task.priority) <= Priority::Path && busy()))
}

/// Whether `agent` may take `task`. Sent-back work goes on with the agent that has it in its
/// checkout and its conversation, as long as that agent may take it (same cluster, not in
/// `not_by`); otherwise it waits for an agent of the cluster once the owner does not come for it.
pub(super) fn takes(agent: &AgentRow, task: &TaskRow, now: i64, elsewhere: &HashSet<&str>) -> bool {
    let may = agent.cluster == task.cluster && !task.data.not_by.contains(&agent.id);
    match task.owner.as_deref() {
        Some(owner) if task.state == TaskState::SentBack => {
            may && (agent.id == owner || given_up_on_owner(task, now, elsewhere))
        }
        _ => may,
    }
}

/// The idle agent to give `task` to: the owner of sent-back work when it is idle, else the first
/// that may take it, those last who already worked on it when it was held.
pub(super) fn position_for(idle: &[&AgentRow], task: &TaskRow, now: i64, elsewhere: &HashSet<&str>) -> Option<usize> {
    let owner = (task.state == TaskState::SentBack).then_some(task.owner.as_deref()).flatten();
    let first = |known: bool| {
        idle.iter().position(|a| task.data.worked_by.contains(&a.id) == known && takes(a, task, now, elsewhere))
    };
    idle.iter()
        .position(|a| owner == Some(a.id.as_str()) && takes(a, task, now, elsewhere))
        .or_else(|| first(false))
        .or_else(|| first(true))
}

/// Puts the idle agents of `agents` on the least busy workers first, since [`assign`] gives a task
/// to the first that may take it. What keeps a worker busy is the agents at work on it, for its
/// `slots`; each idle one counts as if those before it on the same worker had been given work.
/// Those on a worker in `short`, whose disk is nearly full, come last.
pub(super) fn least_busy_first(agents: &mut [AgentRow], slots: &HashMap<String, u32>, short: &HashSet<String>) {
    const SCALE: u64 = 1_000_000;
    let mut busy: HashMap<String, u64> = HashMap::new();
    for worker in agents.iter().filter(|a| a.task_id.is_some()).filter_map(|a| a.worker_id.as_ref()) {
        *busy.entry(worker.clone()).or_default() += 1;
    }
    let mut keyed: HashMap<String, (bool, u64)> = HashMap::new();
    for a in agents.iter().filter(|a| a.state == AgentState::Idle && a.task_id.is_none()) {
        let Some(worker) = &a.worker_id else { continue };
        let n = busy.entry(worker.clone()).or_default();
        let pressure = *n * SCALE / u64::from(slots.get(worker).copied().unwrap_or(1).max(1));
        keyed.insert(a.id.clone(), (short.contains(worker), pressure));
        *n += 1;
    }
    agents.sort_by_key(|a| keyed.get(&a.id).copied().unwrap_or_default());
}

/// Build tasks already in `Running`, `Gate` or `SentBack`: the gate WIP dispatched work adds to.
#[must_use]
pub fn initial_gate_wip(tasks: &[TaskRow]) -> u32 {
    u32::try_from(
        tasks
            .iter()
            .filter(|t| gate_bound(t) && matches!(t.state, TaskState::Running | TaskState::Gate | TaskState::SentBack))
            .count(),
    )
    .unwrap_or(u32::MAX)
}

/// One task given to one agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pick {
    pub task: String,
    pub agent: String,
    pub worker: String,
}

/// The tasks to hand out now, in order. `online` are the workers that take work; `busy` the
/// agents that run a session, and `working` the tasks those sessions are on: whatever its row
/// says, a task a session still works on is not handed out again, and holds its lease, until
/// that session has ended. What is [urgent](crate::run::first::urgent) goes first. Under the optimistic policy, a task that
/// overlaps an active writer goes after equal-priority tasks that do not.
#[must_use]
pub fn assign(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    online: &HashSet<String>,
    busy: &HashSet<String>,
    working: &HashSet<String>,
    policy: LeasePolicy,
) -> Vec<Pick> {
    assign_with_limits(tasks, agents, online, busy, working, policy, &FlowLimits::default())
}

/// [`assign`] with explicit flow limits: no new Ready build task is started once the gate WIP
/// (`Running + Gate + SentBack` build tasks) reaches the limit. Sent-back work already counts in
/// the WIP and research tasks are exempt; both may still be dispatched. What is urgent does not wait behind
/// that work, and what a goal waits for has some room of its own ([`FlowLimits::wip_limit_for`]).
#[must_use]
pub fn assign_with_limits(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    online: &HashSet<String>,
    busy: &HashSet<String>,
    working: &HashSet<String>,
    policy: LeasePolicy,
    limits: &FlowLimits,
) -> Vec<Pick> {
    let mut occ = Occupancy::of(tasks, agents, working, policy);
    let mut idle: Vec<&AgentRow> = agents
        .iter()
        .filter(|a| a.state == AgentState::Idle && a.task_id.is_none() && !busy.contains(&a.id))
        .filter(|a| a.worker_id.as_ref().is_some_and(|w| online.contains(w)))
        .collect();
    let mut queue: Vec<&TaskRow> = tasks
        .iter()
        .filter(|t| {
            matches!(t.state, TaskState::Ready | TaskState::SentBack)
                && !working.contains(&t.id)
                && !t.data.repair_pending
        })
        .collect();
    let overlap_now = |t: &TaskRow| policy == LeasePolicy::Optimistic && !occ.merge_risks(t).is_empty();
    // Cached: what a task overlaps takes a look at every other open task.
    queue.sort_by_cached_key(|t| (Reverse(urgency(t)), priority_of(&t.priority), overlap_now(t), t.seq));
    let mut gate_wip = initial_gate_wip(tasks);
    let now = andaime_store::now_ms();
    let elsewhere = at_work(tasks);
    let mut picks = Vec::new();
    for task in queue {
        if idle.is_empty() {
            break;
        }
        if occ.conflict(task).is_some() {
            continue;
        }
        let adds_wip = task.state == TaskState::Ready && gate_bound(task);
        if adds_wip && gate_wip >= limits.wip_limit_for(task) {
            continue;
        }
        let Some(at) = position_for(&idle, task, now, &elsewhere) else { continue };
        let agent = idle.remove(at);
        let Some(worker) = agent.worker_id.clone() else { continue };
        occ.hold(task);
        if adds_wip {
            gate_wip = gate_wip.saturating_add(1);
        }
        picks.push(Pick { task: task.id.clone(), agent: agent.id.clone(), worker });
    }
    picks
}

#[cfg(test)]
#[path = "assign_tests.rs"]
mod tests;
