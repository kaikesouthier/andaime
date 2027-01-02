//! Why a task that is ready goes to nobody: a lease, no free agent, no worker, or its owner.

use super::assign::{at_work, given_up_on_owner, initial_gate_wip, position_for, priority_of, takes};
use crate::run::first::urgency;
use crate::run::flow::{FlowLimits, gate_bound};
use crate::run::lease::{BlockerRef, Occupancy};
use andaime_store::{AgentRow, AgentState, LeasePolicy, TaskRow, TaskState};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

/// Why a task in the ready queue cannot be dispatched now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Blocker {
    /// Its file lease overlaps a task that holds the lease now (running, in the gate or sent back).
    Lease {
        /// The task holding the overlapping lease.
        task: String,
        state: TaskState,
        owner: Option<String>,
        /// The holder's lease entries that overlap the ready task's lease; empty means any file.
        leases: Vec<String>,
    },
    /// No idle agent fits the task (there is none for its cluster, or all are busy).
    NoIdleAgent,
    /// An idle agent fits, but its worker is offline or cannot host it.
    WorkerUnavailable { workers: Vec<String> },
    /// The task's owner is paused or stopped.
    PausedOwner { agent: String, state: AgentState },
    /// A live session still works on the task, so it is not handed out again yet.
    Working,
    /// A pending split/reissue holds the task off dispatch until the replacement is accepted.
    RepairPending,
    /// The gate WIP limit defers this build task; it stays ready and holds no lease.
    GateWip { wip: u32, limit: u32 },
}

/// One ready-queue task that cannot be dispatched now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskBlocker {
    pub task: String,
    pub state: TaskState,
    pub priority: String,
    pub blocker: Blocker,
    /// When the task row last changed (usually when it entered the ready queue).
    pub since: i64,
}

/// A task whose lease blocks one or more ready-queue tasks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseHolder {
    pub task: String,
    pub state: TaskState,
    pub owner: Option<String>,
    /// How many ready-queue tasks its lease blocks now.
    pub blocked: usize,
    /// The holder's overlapping lease entries; empty means any file.
    pub leases: Vec<String>,
}

/// A runnable queue task whose writes overlap an active holder's optimistic writes, allowed to
/// run and reconciled by the merge gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RiskBlocker {
    pub task: String,
    pub holder: String,
    pub state: TaskState,
    pub scopes: Vec<String>,
}

/// A compact summary of why tasks in the ready queue cannot run: counts by reason and the
/// lease holders responsible, most-blocking first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockerSummary {
    /// Ready or sent-back tasks in the queue (including ones a live session still works on).
    pub queue: usize,
    /// Tasks that can be given to an idle online agent now.
    pub runnable: usize,
    /// Tasks that cannot run now.
    pub blocked: usize,
    pub lease_blocked: usize,
    pub no_idle_agent: usize,
    pub worker_unavailable: usize,
    pub paused_owner: usize,
    pub working: usize,
    /// Ready tasks held off dispatch for an accepted split/reissue replacement.
    pub repair_pending: usize,
    /// Ready build tasks deferred by the gate WIP limit.
    pub gate_wip: usize,
    /// Per-blocked-task details, in dispatch order (priority, then age).
    pub tasks: Vec<TaskBlocker>,
    /// Lease holders, most ready tasks blocked first, then by task id.
    pub holders: Vec<LeaseHolder>,
    /// Runnable queue tasks that overlap an active holder's optimistic writes (not blocked).
    pub merge_risk: usize,
    pub risks: Vec<RiskBlocker>,
}

impl BlockerSummary {
    /// One compact line of the counts, for logs and tests. The merge-risk suffix appears only
    /// when there is at least one, so legacy output stays byte-identical.
    #[must_use]
    pub fn compact(&self) -> String {
        let mut out = format!(
            "{} of {} ready runnable; blocked {} (lease {}, no idle agent {}, worker unavailable {}, paused owner {}, \
             working {}",
            self.runnable,
            self.queue,
            self.blocked,
            self.lease_blocked,
            self.no_idle_agent,
            self.worker_unavailable,
            self.paused_owner,
            self.working
        );
        if self.merge_risk > 0 {
            let _ = write!(out, ", merge risk {}", self.merge_risk);
        }
        if self.repair_pending > 0 {
            let _ = write!(out, ", repair pending {}", self.repair_pending);
        }
        if self.gate_wip > 0 {
            let _ = write!(out, ", gate wip {}", self.gate_wip);
        }
        out.push(')');
        out
    }
}

fn record_blocker(summary: &mut BlockerSummary, task: &TaskRow, blocker: Blocker) {
    match &blocker {
        Blocker::Lease { .. } => summary.lease_blocked += 1,
        Blocker::NoIdleAgent => summary.no_idle_agent += 1,
        Blocker::WorkerUnavailable { .. } => summary.worker_unavailable += 1,
        Blocker::PausedOwner { .. } => summary.paused_owner += 1,
        Blocker::Working => summary.working += 1,
        Blocker::RepairPending => summary.repair_pending += 1,
        Blocker::GateWip { .. } => summary.gate_wip += 1,
    }
    summary.blocked += 1;
    summary.tasks.push(TaskBlocker {
        task: task.id.clone(),
        state: task.state,
        priority: task.priority.clone(),
        blocker,
        since: task.updated_at,
    });
}

/// Classifies every task in the ready queue (ready or sent back) that cannot be dispatched
/// now, mirroring [`assign`] through the shared occupancy oracle: a task is runnable when it
/// has no hard-conflicting held lease, its owner is not paused or stopped, and an idle online
/// agent fits it. Ready tasks competing for fewer idle agents are counted as `NoIdleAgent` in
/// dispatch order. Runnable tasks that overlap an active holder's optimistic writes are
/// recorded as merge risk, never as blocked. Pure and deterministic: tasks keep queue order;
/// holders are sorted by blocked count, then task id.
#[must_use]
pub fn analyze_blockers(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    online: &HashSet<String>,
    busy: &HashSet<String>,
    working: &HashSet<String>,
    policy: LeasePolicy,
) -> BlockerSummary {
    analyze_blockers_with_limits(tasks, agents, online, busy, working, policy, &FlowLimits::default())
}

/// [`analyze_blockers`] with explicit flow limits: gate-bound build tasks past the gate WIP cap
/// are reported as [`Blocker::GateWip`] deferrals instead of consuming an idle agent.
#[must_use]
pub fn analyze_blockers_with_limits(
    tasks: &[TaskRow],
    agents: &[AgentRow],
    online: &HashSet<String>,
    busy: &HashSet<String>,
    working: &HashSet<String>,
    policy: LeasePolicy,
    limits: &FlowLimits,
) -> BlockerSummary {
    let mut queue: Vec<&TaskRow> =
        tasks.iter().filter(|t| matches!(t.state, TaskState::Ready | TaskState::SentBack)).collect();
    queue.sort_by_key(|t| (Reverse(urgency(t)), priority_of(&t.priority), t.seq));
    let mut summary = BlockerSummary { queue: queue.len(), ..BlockerSummary::default() };
    let (idle_online, idle_offline) = idle(agents, online, busy);
    let mut look = Look {
        agents,
        working,
        occ: Occupancy::of(tasks, agents, working, policy),
        idle_online,
        idle_offline,
        elsewhere: at_work(tasks),
        limits,
        gate_wip: initial_gate_wip(tasks),
        now: andaime_store::now_ms(),
        holders: BTreeMap::new(),
    };
    for task in queue {
        if let Some(blocker) = look.blocker(task) {
            record_blocker(&mut summary, task, blocker);
        } else {
            summary.runnable += 1;
            record_risks(&mut summary, task, look.occ.merge_risks(task));
        }
    }
    summary.holders = most_blocking_first(look.holders);
    summary
}

/// The agents that are free: those on a worker that is online, and the others.
fn idle<'a>(
    agents: &'a [AgentRow],
    online: &HashSet<String>,
    busy: &HashSet<String>,
) -> (Vec<&'a AgentRow>, Vec<&'a AgentRow>) {
    let free = agents.iter().filter(|a| a.state == AgentState::Idle && a.task_id.is_none() && !busy.contains(&a.id));
    free.partition(|a| a.worker_id.as_ref().is_some_and(|w| online.contains(w)))
}

/// The queue as it is looked through: whoever can go on takes an idle agent, and those after it have the rest.
struct Look<'a> {
    agents: &'a [AgentRow],
    /// The tasks that a live session works on.
    working: &'a HashSet<String>,
    occ: Occupancy<'a>,
    idle_online: Vec<&'a AgentRow>,
    idle_offline: Vec<&'a AgentRow>,
    /// The agents at work on a task.
    elsewhere: HashSet<&'a str>,
    limits: &'a FlowLimits,
    gate_wip: u32,
    now: i64,
    holders: BTreeMap<String, LeaseHolder>,
}

impl Look<'_> {
    /// Why `task` cannot be dispatched now. `None` once it has its agent.
    fn blocker(&mut self, task: &TaskRow) -> Option<Blocker> {
        // Keep the legacy precedence: a live session, then a paused owner, then hard leases.
        if self.working.contains(&task.id) {
            return Some(Blocker::Working);
        }
        if task.data.repair_pending {
            return Some(Blocker::RepairPending);
        }
        if let Some(blocker) = self.paused_owner(task).or_else(|| self.held_lease(task)) {
            return Some(blocker);
        }
        // A new Ready build task past the gate WIP cap is deferred before consuming an agent:
        // SentBack work already counts in the gate WIP and may always go back to its owner.
        let adds_wip = task.state == TaskState::Ready && gate_bound(task);
        let limit = self.limits.wip_limit_for(task);
        if adds_wip && self.gate_wip >= limit {
            return Some(Blocker::GateWip { wip: self.gate_wip, limit });
        }
        let Some(at) = position_for(&self.idle_online, task, self.now, &self.elsewhere) else {
            return Some(self.nobody_fits(task));
        };
        self.idle_online.remove(at);
        if adds_wip {
            self.gate_wip = self.gate_wip.saturating_add(1);
        }
        None
    }

    /// The owner that `task` still waits for, if it is paused or stopped.
    fn paused_owner(&self, task: &TaskRow) -> Option<Blocker> {
        let owner = task.owner.as_deref()?;
        if given_up_on_owner(task, self.now, &self.elsewhere) {
            return None;
        }
        let agent = self.agents.iter().find(|a| a.id == owner)?;
        matches!(agent.state, AgentState::Paused | AgentState::Stopped)
            .then(|| Blocker::PausedOwner { agent: agent.id.clone(), state: agent.state })
    }

    /// The first task that holds a lease `task` needs. All of them are counted as holders.
    fn held_lease(&mut self, task: &TaskRow) -> Option<Blocker> {
        let hard = self.occ.blockers(task);
        for blocker in &hard {
            let entry = self.holders.entry(blocker.holder.id.clone()).or_insert_with(|| LeaseHolder {
                task: blocker.holder.id.clone(),
                state: blocker.holder.state,
                owner: blocker.holder.owner.clone(),
                blocked: 0,
                leases: Vec::new(),
            });
            entry.blocked += 1;
            for lease in &blocker.scopes {
                if !entry.leases.contains(lease) {
                    entry.leases.push(lease.clone());
                }
            }
        }
        let first = hard.into_iter().next()?;
        Some(Blocker::Lease {
            task: first.holder.id.clone(),
            state: first.holder.state,
            owner: first.holder.owner.clone(),
            leases: first.scopes,
        })
    }

    /// Whether an agent that fits `task` would be free if its worker were there.
    fn nobody_fits(&self, task: &TaskRow) -> Blocker {
        let offline = self.idle_offline.iter().copied();
        let fitting: Vec<&AgentRow> = offline.filter(|a| takes(a, task, self.now, &self.elsewhere)).collect();
        if fitting.is_empty() {
            return Blocker::NoIdleAgent;
        }
        let mut workers: Vec<String> = fitting.into_iter().filter_map(|a| a.worker_id.clone()).collect();
        workers.sort();
        workers.dedup();
        Blocker::WorkerUnavailable { workers }
    }
}

/// Counts a task that can go on although others write where it does.
fn record_risks(summary: &mut BlockerSummary, task: &TaskRow, risks: Vec<BlockerRef<'_>>) {
    if risks.is_empty() {
        return;
    }
    summary.merge_risk += 1;
    summary.risks.extend(risks.into_iter().map(|risk| RiskBlocker {
        task: task.id.clone(),
        holder: risk.holder.id.clone(),
        state: risk.holder.state,
        scopes: risk.scopes,
    }));
}

fn most_blocking_first(holders: BTreeMap<String, LeaseHolder>) -> Vec<LeaseHolder> {
    let mut holders: Vec<LeaseHolder> = holders.into_values().collect();
    for holder in &mut holders {
        holder.leases.sort();
        holder.leases.dedup();
    }
    holders.sort_by(|a, b| b.blocked.cmp(&a.blocked).then_with(|| a.task.cmp(&b.task)));
    holders
}

#[cfg(test)]
#[path = "blockers_tests.rs"]
mod tests;
