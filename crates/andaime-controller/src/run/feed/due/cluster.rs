//! One cluster at one look: whether work is asked for, a lease made narrower, or only told what holds it up.

use super::memory::{ClusterMemory, DemandKey};
use super::{Action, Look, RESEARCH_FILL_MAX, refill};
use crate::run::flow::{ClusterFlow, GatePressure, is_research_role};

/// Idle agents that make a cluster hungry: one idle agent is a task about to be taken.
const MIN_IDLE: usize = 1;

/// What a look at a cluster finds.
enum Finding {
    /// It is hungry, and this feeds it.
    Hungry(Action),
    /// It gets nothing for now. The action says why, once in each `episode`.
    HeldUp { episode: &'static str, action: Action },
    /// It has what it needs.
    Content,
}

/// One cluster as it stands.
pub(super) struct Cluster<'a> {
    look: &'a Look<'a>,
    name: &'a str,
    flow: &'a ClusterFlow,
    idle: usize,
    research: bool,
}

impl<'a> Cluster<'a> {
    pub(super) fn of(look: &'a Look<'a>, name: &'a str, flow: &'a ClusterFlow) -> Self {
        let idle = usize::try_from(flow.idle).unwrap_or(usize::MAX);
        Self { look, name, flow, idle, research: is_research_role(&flow.role) }
    }

    /// The action due for it now, if any; updates its `memory`.
    pub(super) fn due(&self, memory: &mut ClusterMemory) -> Option<Action> {
        let Look { limits, now, .. } = *self.look;
        let key = DemandKey::of(self.flow);
        memory.bring_up_to_date(key, limits, now);
        match self.finding(memory.fills.len()) {
            Finding::Hungry(action) => {
                memory.episode = None;
                if !memory.may_ask(key, limits, now) {
                    return None;
                }
                memory.asks(key, matches!(action, Action::Fill { .. }), now);
                Some(action)
            }
            Finding::HeldUp { episode, action } => {
                memory.hungry_since = None;
                memory.begins(episode).then_some(action)
            }
            Finding::Content => {
                memory.hungry_since = None;
                memory.episode = None;
                None
            }
        }
    }

    /// What it needs. `asked`: the Fill requests sent for it in the last hour.
    fn finding(&self, asked: usize) -> Finding {
        if self.can_be_unblocked() {
            let holders = self.flow.actionable_holders.iter().map(|h| h.task.clone()).collect();
            return Finding::Hungry(Action::UnblockLease { cluster: self.name.to_owned(), holders });
        }
        match refill(self.look.snapshot, self.flow) {
            Some(wanted) => self.fill(wanted, asked),
            None => self.standstill(),
        }
    }

    /// Whether it has idle agents and ready work, none of which can start.
    fn starts_nothing(&self) -> bool {
        self.idle >= MIN_IDLE && self.flow.ready > 0 && self.flow.runnable == 0
    }

    /// Whether only leases of running tasks keep its ready work from its idle agents, which a planner can
    /// narrow or release.
    fn can_be_unblocked(&self) -> bool {
        let c = self.flow;
        self.starts_nothing()
            && c.deferred_gate == 0
            && c.blocked_lease > 0
            && !c.actionable_holders.is_empty()
            && c.blocked_gate == 0
            && c.blocked_paused == 0
    }

    /// Why its idle agents have nothing to do though no new work is wanted, if that is so.
    fn standstill(&self) -> Finding {
        let c = self.flow;
        // An idle cluster whose ready work is deferred by the gate's own WIP cap: throttle.
        let deferred_only = self.starts_nothing()
            && c.deferred_gate > 0
            && c.blocked == 0
            && c.blocked_lease == 0
            && c.blocked_gate == 0
            && c.blocked_paused == 0;
        let blocked_idle = self.starts_nothing() && c.deferred_gate == 0;
        let has_open = c.ready > 0 || c.running > 0 || c.gate > 0 || c.sent_back > 0 || c.waiting > 0 || c.paused > 0;
        if deferred_only && !self.research {
            self.gate_is_full()
        } else if blocked_idle && c.blocked_gate > 0 && c.blocked_lease == 0 && c.blocked_paused == 0 {
            self.escalate("escalate:gate_blocked", "gate_blocked")
        } else if blocked_idle && c.blocked_paused > 0 && c.blocked_lease == 0 && c.blocked_gate == 0 {
            self.escalate("escalate:paused_blocked", "paused_blocked")
        } else if blocked_idle
            && c.blocked_lease > 0
            && c.actionable_holders.is_empty()
            && c.blocked_gate == 0
            && c.blocked_paused == 0
        {
            self.escalate("escalate:holder_unactionable", "holder_unactionable")
        } else if self.idle >= MIN_IDLE
            && has_open
            && c.runnable == 0
            && !self.research
            && self.look.snapshot.gate.saturated
        {
            // The cluster's own work is in the gate (or sent back/waiting behind it) and the
            // gate is saturated: planning is paused, one note per episode.
            self.gate_is_full()
        } else {
            Finding::Content
        }
    }

    /// Asks for `wanted` new tasks, or as many as there is room for, unless something speaks against new work.
    fn fill(&self, wanted: usize, asked: usize) -> Finding {
        let (c, limits, gate) = (self.flow, self.look.limits, &self.look.snapshot.gate);
        // Gate saturation suppresses Fill requests for builder clusters (research work never
        // enters the gate and is exempt), but not a lease Unblock: narrowing a running holder's
        // lease adds no gate work.
        if !self.research && (gate.saturated || gate.wip_headroom == 0) {
            return self.gate_is_full();
        }
        if c.wip_headroom == 0 {
            let (name, idle) = (self.name, self.idle);
            let reason = format!("cluster WIP at cap {}/{} for `{name}`; {idle} agent(s) idle", c.wip, c.wip_limit);
            return self.throttle("throttle:cluster_wip", reason);
        }
        if self.look.masters_moved {
            let reason = "control provider capped: masters run on the worker model";
            return self.throttle("throttle:masters", reason.to_owned());
        }
        if limits.plan_fill_requests_per_hour == 0 {
            let reason = "feeder fills are disabled (plan_fill_requests_per_hour = 0)";
            return self.throttle("throttle:fills_disabled", reason.to_owned());
        }
        if u32::try_from(asked).unwrap_or(u32::MAX) >= limits.plan_fill_requests_per_hour {
            return self.throttle("throttle:budget", format!("fill request budget spent: {asked} in the last hour"));
        }
        let ask = wanted.min(if self.research { RESEARCH_FILL_MAX } else { limits.plan_fill_max_tasks });
        if ask == 0 {
            return self.throttle("throttle:headroom", "no gate or cluster WIP headroom for new work".to_owned());
        }
        let non_improve = limits.plan_fill_non_improve.min(ask);
        Finding::Hungry(Action::Fill { cluster: self.name.to_owned(), ask, non_improve })
    }

    fn gate_is_full(&self) -> Finding {
        self.throttle("throttle:gate", gate_detail(&self.look.snapshot.gate, self.idle))
    }

    fn throttle(&self, episode: &'static str, reason: String) -> Finding {
        Finding::HeldUp { episode, action: Action::Throttled { cluster: self.name.to_owned(), reason } }
    }

    fn escalate(&self, episode: &'static str, kind: &'static str) -> Finding {
        Finding::HeldUp { episode, action: Action::Escalate { cluster: self.name.to_owned(), kind } }
    }
}

fn gate_detail(gate: &GatePressure, idle: usize) -> String {
    let oldest_s = gate.oldest_wait_ms / 1_000;
    let eta_s = gate.eta_ms / 1_000;
    format!(
        "gate queue {}/{} ({} queued, {} checking), gate WIP {}/{}, oldest wait {}s, ETA {}s; {idle} agent(s) idle",
        gate.queue, gate.queue_limit, gate.queued, gate.checking, gate.wip, gate.wip_limit, oldest_s, eta_s
    )
}
