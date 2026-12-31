//! The hints on what would free those who wait.

use super::how_long;
use crate::run::dispatch::{Blocker, BlockerSummary, analyze_blockers_with_limits};
use crate::run::flow::{FlowLimits, gate_is_full};
use crate::run::helpers::helper_summary;
use crate::run::overseer::digest::gate::GateQueue;
use crate::run::overseer::digest::is_overseer;
use crate::run::plan::quote;
use andaime_agent::SchedulerSnapshot;
use andaime_store::{AgentRow, AgentState, HelperTotals, LeasePolicy, TaskRow};
use std::collections::HashSet;
use std::fmt::Write as _;

/// Most items the unblocker hints section lists.
const HINTS_LISTED: usize = 10;
/// A ready task blocked for at least this long is reported as long-blocked.
pub(super) const BLOCKED_FOR_MS: i64 = 10 * 60_000;
/// Most lease entries shown for one holder in the unblocker hints.
const HOLDER_LEASES_SHOWN: usize = 5;

/// What the hints are made of.
pub(in crate::run::overseer::digest) struct Hints<'a> {
    pub(in crate::run::overseer::digest) agents: &'a [AgentRow],
    /// The run's open tasks.
    pub(in crate::run::overseer::digest) tasks: &'a [TaskRow],
    pub(in crate::run::overseer::digest) helpers: HelperTotals,
    /// The tasks that a live session works on.
    pub(in crate::run::overseer::digest) working: &'a HashSet<String>,
    pub(in crate::run::overseer::digest) pools: Vec<SchedulerSnapshot>,
    /// The workers that take work now.
    pub(in crate::run::overseer::digest) online: &'a HashSet<String>,
    pub(in crate::run::overseer::digest) gate: &'a GateQueue,
    pub(in crate::run::overseer::digest) now: i64,
    pub(in crate::run::overseer::digest) policy: LeasePolicy,
    pub(in crate::run::overseer::digest) limits: &'a FlowLimits,
}

/// One line that names `items`, only the first of them when there are many.
fn list(what: &str, between: &str, items: &[String]) -> String {
    if items.is_empty() {
        return format!("- {what}: none.\n");
    }
    let mut line = format!("- {what}: {}", items.get(..HINTS_LISTED).unwrap_or(items).join(between));
    if items.len() > HINTS_LISTED {
        let _ = write!(line, "{between}and {} more", items.len() - HINTS_LISTED);
    }
    line + ".\n"
}

/// [`list`], and no line at all when there is nothing to name.
fn list_any(what: &str, between: &str, items: &[String]) -> String {
    if items.is_empty() { String::new() } else { list(what, between, items) }
}

/// Lease entries to show in one hint, bounded and quoted as data.
fn holder_leases(leases: &[String]) -> String {
    if leases.is_empty() {
        return "any file".into();
    }
    let out: Vec<String> = leases.iter().take(HOLDER_LEASES_SHOWN).map(|l| quote(l, 80)).collect();
    let mut text = out.join(", ");
    if leases.len() > HOLDER_LEASES_SHOWN {
        let _ = write!(text, ", and {} more", leases.len() - HOLDER_LEASES_SHOWN);
    }
    text
}

impl Hints<'_> {
    /// The `## Unblocker hints` lines: idle agents holding a task, blockers of the ready queue,
    /// lease holders, runnable-vs-idle counts, the gate queue and its rounds, tasks blocked for
    /// long, provider scheduler queues and paused/stopped agent counts.
    pub(in crate::run::overseer::digest) fn lines(&self) -> String {
        let Self { agents, tasks, working, online, policy, limits, .. } = *self;
        let summary = analyze_blockers_with_limits(tasks, agents, online, &HashSet::new(), working, policy, limits);
        [
            self.idle_with_a_task(),
            blocked_by_leases(&summary),
            holders(&summary),
            overlaps(&summary),
            self.ready_queue(&summary),
            self.full_gate(),
            self.held_for_a_plan(),
            self.helpers(),
            self.gate_queue(),
            self.long_blocked(&summary),
            self.provider_queues(),
            self.at_a_halt(),
        ]
        .concat()
    }

    /// The agents that do the run's work.
    fn hands(&self) -> impl Iterator<Item = &AgentRow> {
        self.agents.iter().filter(|a| !is_overseer(a))
    }

    fn idle_with_a_task(&self) -> String {
        let idle = self.hands().filter(|a| a.state == AgentState::Idle);
        let idle: Vec<String> =
            idle.filter_map(|a| a.task_id.as_ref().map(|task| format!("{} on {task}", a.id))).collect();
        list("Idle agents holding a task", "; ", &idle)
    }

    fn ready_queue(&self, summary: &BlockerSummary) -> String {
        let placed = |a: &AgentRow| a.worker_id.as_ref().is_some_and(|w| self.online.contains(w));
        let free = |a: &&AgentRow| a.state == AgentState::Idle && a.task_id.is_none() && placed(a);
        let idle_online = self.hands().filter(free).count();
        let mut more = String::new();
        for (reason, n) in [
            ("gate limit", summary.gate_wip),
            ("held for a plan", summary.repair_pending),
            ("merge risk", summary.merge_risk),
        ] {
            if n > 0 {
                let _ = write!(more, ", {reason} {n}");
            }
        }
        format!(
            "- Ready queue: {} ready, {} runnable, {} blocked; reasons: lease {}, no idle agent {}, worker unavailable {}, \
             paused owner {}, working {}{more}; idle agents online {idle_online}.\n",
            summary.queue,
            summary.runnable,
            summary.blocked,
            summary.lease_blocked,
            summary.no_idle_agent,
            summary.worker_unavailable,
            summary.paused_owner,
            summary.working,
        )
    }

    fn full_gate(&self) -> String {
        if !gate_is_full(self.tasks, self.gate.waiting(), self.limits) {
            return String::new();
        }
        "- The gate is full, so builders wait for it to drain: idle builders are normal now, and more tasks do not \
         help them.\n"
            .to_owned()
    }

    fn held_for_a_plan(&self) -> String {
        let held = self.tasks.iter().filter(|t| t.state.is_open() && t.data.repair_pending);
        let held: Vec<String> = held.map(|t| t.id.clone()).collect();
        list_any("Held while a planner replaces or repairs them", ", ", &held)
    }

    fn helpers(&self) -> String {
        let line = helper_summary(self.tasks, self.helpers, self.agents, self.online, self.working, self.policy);
        if line.is_empty() { line } else { line + "\n" }
    }

    fn gate_queue(&self) -> String {
        let gate = self.gate;
        if gate.waiting() == 0 {
            return format!("- Gate queue: empty (max rounds {}).\n", gate.max_rounds);
        }
        format!(
            "- Gate queue: {} queued, {} checking; oldest wait {} ({}); max rounds {}.\n",
            gate.queued,
            gate.checking,
            how_long(gate.oldest_wait_ms),
            gate.oldest_task.as_deref().unwrap_or("?"),
            gate.max_rounds,
        )
    }

    fn long_blocked(&self, summary: &BlockerSummary) -> String {
        let ages = summary.tasks.iter().map(|b| self.now.saturating_sub(b.since));
        let over: Vec<u64> =
            ages.filter(|age| *age >= BLOCKED_FOR_MS).map(|age| u64::try_from(age).unwrap_or(0)).collect();
        match over.iter().max() {
            None => "- Ready tasks blocked over 10m: none.\n".to_owned(),
            Some(oldest) => {
                format!("- Ready tasks blocked over 10m: {} (oldest {}).\n", over.len(), how_long(*oldest))
            }
        }
    }

    fn provider_queues(&self) -> String {
        if self.pools.is_empty() {
            return "- Provider queues: none.\n".to_owned();
        }
        let mut pools: Vec<&SchedulerSnapshot> = self.pools.iter().collect();
        pools.sort_by(|a, b| a.pool.cmp(&b.pool));
        let mut d = String::new();
        for p in pools.iter().take(HINTS_LISTED) {
            let longest = p.waiting.iter().map(|w| w.waited_ms).max().unwrap_or(0);
            let _ = writeln!(
                d,
                "- Provider pool `{}`: {}/{} streams in use, {} waiting, longest wait {}",
                p.pool,
                p.in_use,
                p.total,
                p.waiting.len(),
                how_long(longest),
            );
        }
        if pools.len() > HINTS_LISTED {
            let _ = writeln!(d, "- ... and {} more provider pools", pools.len() - HINTS_LISTED);
        }
        d
    }

    fn at_a_halt(&self) -> String {
        let count = |state| self.hands().filter(|a| a.state == state).count();
        format!("- Paused agents: {}; stopped: {}.\n", count(AgentState::Paused), count(AgentState::Stopped))
    }
}

fn blocked_by_leases(summary: &BlockerSummary) -> String {
    let waits = summary.tasks.iter().filter_map(|b| match &b.blocker {
        Blocker::Lease { task, .. } => Some(format!("{} waits on {task}'s lease", b.task)),
        _ => None,
    });
    list("Ready tasks blocked by a file lease", "; ", &waits.collect::<Vec<_>>())
}

fn holders(summary: &BlockerSummary) -> String {
    let holders = summary
        .holders
        .iter()
        .map(|h| format!("{} [{}] blocks {} on {}", h.task, h.state, h.blocked, holder_leases(&h.leases)));
    list("Lease holders blocking ready work", "; ", &holders.collect::<Vec<_>>())
}

fn overlaps(summary: &BlockerSummary) -> String {
    let risks =
        summary.risks.iter().map(|r| format!("{} overlaps {} on {}", r.task, r.holder, holder_leases(&r.scopes)));
    list_any("Optimistic overlap (merge risk, not a block)", "; ", &risks.collect::<Vec<_>>())
}
