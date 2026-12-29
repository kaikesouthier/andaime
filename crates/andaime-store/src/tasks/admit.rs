//! Whether a batch of new tasks fits what is already open.

use super::add::TaskProblem;
use super::lease::lease_text;
use super::{NewTask, TASK_COLS, TaskRow, task_from_row};
use crate::lease::{Lease, LeasePolicy, hard_conflict};
use crate::query::{query_all, query_value};
use crate::{StoreError, TaskState};
use std::collections::{HashMap, HashSet};

/// Admission limits checked inside the add-tasks write transaction: gate WIP, per-cluster WIP
/// and born-blocked hard leases. Built from the controller's flow limits so concurrent planners
/// cannot race past a cap.
///
/// The gate admission rule is marginal: a batch with no newly-ready build tasks (`new_gate ==
/// 0`, e.g. research-only, waiting-only or dependency-waiting work) is never refused by the
/// gate cap; replaced tasks are excluded from the existing count and credit their freed slot
/// (including a paused task, so 1-for-1 replacement of a paused task is net-zero). A batch that
/// replaces tasks uses the bounded repair lane (`normal cap + repair_headroom`) when it adds
/// more ready work than it frees.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdmissionPolicy {
    pub gate_wip_limit: u32,
    pub ready_headroom: u32,
    /// Extra WIP allowed for a batch that replaces tasks (split/reissue/repair) when it adds
    /// more ready work than the replaced tasks freed; 0 disables the extra lane.
    pub repair_headroom: u32,
    pub cluster_wip_per_agent: u32,
    /// `(cluster id, configured agents)` of the run's clusters.
    pub cluster_agents: Vec<(String, u32)>,
    pub lease_policy: LeasePolicy,
    pub reject_born_blocked: bool,
}

/// Checks the flow/WIP and born-blocked lease admission rules for a batch inside its write
/// transaction. Returns the refusal, or `None` when the batch may be inserted.
///
/// The gate and cluster caps are delta-aware: the replaced tasks are excluded from the existing
/// counts and credit their freed WIP (including a paused replaced task, so replacing paused work
/// 1-for-1 is net-zero); batches that add no ready work (`new_gate == 0`) are never refused by a
/// full gate; replacement batches may use the bounded repair lane up to `cap + repair_headroom`;
/// and a batch that does not worsen an already-over-cap graph (`delta <= 0`) is admitted.
pub(super) fn admit_batch(
    c: &rusqlite::Connection,
    run_id: i64,
    tasks: &[NewTask],
    ids: &[String],
    resolved: &[Vec<String>],
    replaces: &[String],
    adm: &AdmissionPolicy,
) -> Result<Option<TaskProblem>, StoreError> {
    let rows: Vec<TaskRow> = query_all(
        c,
        &format!("SELECT {TASK_COLS} FROM tasks WHERE run_id = ?1 ORDER BY seq"),
        [run_id],
        task_from_row,
        ("prepare tasks for admission", "list tasks for admission"),
    )?;
    let paused = paused_agents(c, run_id)?;
    let targets: HashSet<&str> = replaces.iter().map(String::as_str).collect();
    let (replaced, kept): (Vec<&TaskRow>, Vec<&TaskRow>) = rows.iter().partition(|r| targets.contains(r.id.as_str()));
    let active = kept.into_iter().filter(|r| !matches!(r.state, TaskState::Merged | TaskState::Replaced)).collect();
    let batch = Arrival { tasks, ready: will_be_ready(&rows, ids, resolved), replaced, active, adm };
    if let Some(problem) = batch.gate_is_full(c, run_id)? {
        return Ok(Some(problem));
    }
    Ok(batch.a_cluster_is_full().or_else(|| batch.starts_blocked(&paused)))
}

fn paused_agents(c: &rusqlite::Connection, run_id: i64) -> Result<HashSet<String>, StoreError> {
    let ids: Vec<String> = query_all(
        c,
        "SELECT id FROM agents WHERE run_id = ?1 AND state IN ('paused', 'stopped')",
        [run_id],
        |r| r.get(0),
        ("prepare paused agents for admission", "list paused agents for admission"),
    )?;
    Ok(ids.into_iter().collect())
}

/// For each task of the batch, whether it starts ready. A new task is inserted `waiting` and only
/// becomes `ready` when all its dependencies are already merged; dependencies inside the batch keep it
/// waiting.
fn will_be_ready(rows: &[TaskRow], ids: &[String], resolved: &[Vec<String>]) -> Vec<bool> {
    let state_by_id: HashMap<&str, TaskState> = rows.iter().map(|r| (r.id.as_str(), r.state)).collect();
    let batch_ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let is_merged =
        |dep: &String| !batch_ids.contains(dep.as_str()) && state_by_id.get(dep.as_str()) == Some(&TaskState::Merged);
    resolved.iter().map(|deps| deps.iter().all(is_merged)).collect()
}

/// A batch of new tasks as it meets those that the run has.
struct Arrival<'a> {
    tasks: &'a [NewTask],
    /// For each of `tasks`, whether it starts ready.
    ready: Vec<bool>,
    /// The tasks that the batch replaces.
    replaced: Vec<&'a TaskRow>,
    /// The other tasks that are not closed.
    active: Vec<&'a TaskRow>,
    adm: &'a AdmissionPolicy,
}

impl<'a> Arrival<'a> {
    /// The new tasks that start ready.
    fn starting(&self) -> impl Iterator<Item = &'a NewTask> {
        self.tasks.iter().zip(&self.ready).filter(|(_, ready)| **ready).map(|(task, _)| task)
    }

    /// Counts the tasks whose kind and cluster `matter` against `cap`, or against the cap with the
    /// repair lane when the batch replaces one of them.
    fn wip(&self, cap: u32, matter: impl Fn(&str, &str) -> bool) -> Wip {
        let row_matters = |r: &&&TaskRow| matter(&r.kind, &r.cluster);
        let repairs = self.replaced.iter().any(|r| row_matters(&r));
        Wip {
            existing: self.active.iter().filter(row_matters).filter(|r| takes_a_slot(r.state)).count(),
            added: self.starting().filter(|t| matter(&t.kind, &t.cluster)).count(),
            // A paused target also credits its slot, so replacing a paused task with one ready task
            // is net-zero.
            freed: self
                .replaced
                .iter()
                .filter(row_matters)
                .filter(|r| takes_a_slot(r.state) || r.state == TaskState::Paused)
                .count(),
            cap: if repairs { cap.saturating_add(self.adm.repair_headroom) } else { cap },
        }
    }

    /// Gate WIP admission: build tasks in Ready + Running + Gate + SentBack. Replaced tasks free their
    /// slot; only an actual increase in ready build work can be refused.
    fn gate_is_full(&self, c: &rusqlite::Connection, run_id: i64) -> Result<Option<TaskProblem>, StoreError> {
        let gate_cap = self.adm.gate_wip_limit.saturating_add(self.adm.ready_headroom);
        if gate_cap == 0 {
            return Ok(None);
        }
        let wip = self.wip(gate_cap, |kind, _| kind != "research");
        if !wip.gets_too_much() {
            return Ok(None);
        }
        let queue: i64 = query_value(
            c,
            "SELECT COUNT(*) FROM gate WHERE run_id = ?1 AND state IN ('queued', 'checking')",
            [run_id],
            |r| r.get(0),
            "count the gate queue",
        )?;
        let Wip { existing, added, freed, cap } = wip;
        Ok(Some(TaskProblem::Admission(format!(
            "gate WIP is full: {existing} build task(s) are ready, running, in the gate or sent back (gate queue \
             {queue}), this batch adds {added} ready build task(s) and frees {freed} replaced task(s); the cap is {cap} \
             and {} slot(s) remain. Add fewer ready build tasks (or make them depend on open work so they wait) and \
             call add_tasks again",
            wip.remaining()
        ))))
    }

    /// Per-cluster WIP cap: Ready + Running + Gate + SentBack, all kinds. Added tasks count only when
    /// they become ready; replaced tasks free their slot (paused included) and a repair batch may use
    /// the bounded repair headroom. A batch that adds nothing is never refused.
    fn a_cluster_is_full(&self) -> Option<TaskProblem> {
        let per_agent = self.adm.cluster_wip_per_agent;
        if per_agent == 0 {
            return None;
        }
        let agents = self.adm.cluster_agents.iter().filter(|(_, agents)| *agents > 0);
        let mut caps: Vec<(&str, u32)> =
            agents.map(|(id, agents)| (id.as_str(), agents.saturating_mul(per_agent))).collect();
        caps.sort_unstable();
        caps.into_iter().find_map(|(cluster, cap)| {
            let wip = self.wip(cap, |_, of| of == cluster);
            wip.gets_too_much().then(|| cluster_is_full(cluster, &wip))
        })
    }

    /// Born-blocked rule: a new Ready task must not hard-conflict with a Running/Gate/SentBack holder
    /// (or another ready task in the batch), unless the overlap is optimistic write intent (no hard
    /// scope) or the new task declares a dependency that makes it wait.
    fn starts_blocked(&self, paused: &HashSet<String>) -> Option<TaskProblem> {
        if !self.adm.reject_born_blocked {
            return None;
        }
        let holders = self.holders(paused);
        let mut earlier: Vec<(&NewTask, Lease)> = Vec::new();
        for task in self.starting() {
            let lease = Lease::of_data(&task.data, &task.kind, self.adm.lease_policy);
            if lease.hard.is_empty() {
                continue;
            }
            let holder = holders.iter().find(|(_, held)| hard_conflict(held, &lease));
            if let Some((holder, _)) = holder {
                return Some(blocked_by_holder(task, holder));
            }
            let other = earlier.iter().find(|(_, held)| hard_conflict(held, &lease));
            if let Some((other, _)) = other {
                return Some(blocked_by_batch(task, other));
            }
            earlier.push((task, lease));
        }
        None
    }

    /// Who holds files now, with what. A running task whose agent is paused holds nobody up.
    fn holders(&self, paused: &HashSet<String>) -> Vec<(&'a TaskRow, Lease)> {
        let is_paused = |r: &TaskRow| r.owner.as_deref().is_some_and(|owner| paused.contains(owner));
        self.active
            .iter()
            .filter(|r| matches!(r.state, TaskState::Running | TaskState::Gate | TaskState::SentBack))
            .filter(|r| r.state != TaskState::Running || !is_paused(r))
            .map(|r| (*r, Lease::of_data(&r.data, &r.kind, self.adm.lease_policy)))
            .filter(|(_, lease)| !lease.read_only)
            .collect()
    }
}

fn takes_a_slot(state: TaskState) -> bool {
    matches!(state, TaskState::Ready | TaskState::Running | TaskState::Gate | TaskState::SentBack)
}

/// The work under one cap: what is there, and what a batch adds and frees.
struct Wip {
    existing: usize,
    added: usize,
    freed: usize,
    cap: u32,
}

impl Wip {
    /// Whether the batch adds more than it frees, and that is over the cap.
    fn gets_too_much(&self) -> bool {
        self.added > self.freed
            && self.existing.saturating_add(self.added) > usize::try_from(self.cap).unwrap_or(usize::MAX)
    }

    fn remaining(&self) -> u32 {
        let after = self.existing.saturating_add(self.added).saturating_sub(self.freed);
        self.cap.saturating_sub(u32::try_from(after).unwrap_or(u32::MAX))
    }
}

fn cluster_is_full(cluster: &str, wip: &Wip) -> TaskProblem {
    let Wip { existing, added, freed, cap } = wip;
    TaskProblem::Admission(format!(
        "cluster `{cluster}` is at its WIP cap: {existing} task(s) are ready, running, in the gate or sent back, this \
         batch adds {added} and frees {freed} replaced task(s); the cap is {cap} and {} slot(s) remain. Add fewer tasks \
         for `{cluster}` or make them wait on open work",
        wip.remaining()
    ))
}

/// How a refusal names a new task, which has no id yet.
fn label(task: &NewTask) -> String {
    let (key, title) = (task.key.trim(), task.title.trim());
    if key.is_empty() { title.to_owned() } else { format!("{key} ({title})") }
}

fn blocked_by_holder(task: &NewTask, holder: &TaskRow) -> TaskProblem {
    TaskProblem::Admission(format!(
        "task {:?} would start lease-blocked by {} ({}, cluster `{}`, lease {}); add a dependency on {} so it waits, or \
         narrow `files` ({}) to disjoint paths",
        label(task),
        holder.id,
        holder.state,
        holder.cluster,
        lease_text(&holder.kind, &holder.data),
        holder.id,
        lease_text(&task.kind, &task.data)
    ))
}

fn blocked_by_batch(task: &NewTask, other: &NewTask) -> TaskProblem {
    TaskProblem::Admission(format!(
        "task {:?} would start lease-blocked by task {:?} in the same batch (lease {}); add a dependency on it so it \
         waits, or make `files` disjoint",
        label(task),
        label(other),
        lease_text(&other.kind, &other.data)
    ))
}

#[cfg(test)]
#[path = "admit_tests.rs"]
mod tests;
