//! The feeder: asks the plan master for more work when a cluster's idle agents outnumber the work
//! that waits for them, or asks it to narrow/release a running task's lease when every ready task
//! is blocked by one — so no agent waits for the overseer's next review or for tomorrow.
//!
//! Rules only: the feeder calls no model. Every ten seconds it builds the shared
//! [`FlowSnapshot`](super::flow::FlowSnapshot) from the same occupancy oracle dispatch, the gate
//! and the pool use. A cluster is fed when what is ready for its idle agents, or soon will be,
//! falls under half of what they could take: the idle agents, as far as the cluster's WIP cap and,
//! for builders, the gate leave room for new work ([`refill`]). It is asked for the difference, a
//! builder cluster for at most the per-request maximum. Research goes past the gate, so its ask
//! follows the idle researchers up to [`RESEARCH_FILL_MAX`]. Nothing is asked while the gate is
//! saturated (builders), the control provider has moved the masters to the worker model, or the
//! cluster's Fill budget is spent.
//!
//! A lease-blocked cluster gets an `Unblock` request only when at least one hard blocker is a
//! `Running` holder (which `narrow_lease`/`release_lease` can act on); gate/sent-back holders,
//! paused holders and unactionable blockers produce one escalation event instead of repeated
//! planner sessions. Gate saturation or a WIP cap produces one `Planning paused` note per
//! episode and clears when the state changes.
//!
//! Cooldown and no-op backoff are keyed per cluster on its own progress (merged tasks, in-flight
//! gate/running/sent-back work, holder lease revisions), never on global task additions, so a
//! planner answering a request does not reset every cluster's backoff. The control cluster is
//! never fed; neither is a run with no tasks yet or one whose planner the owner holds.

use super::flow::{ClusterFlow, FlowLimits, FlowSnapshot, GatePressure, configured_clusters, is_research_role};
use super::plan::{PlanAsk, PlanRequest, held};
use super::prove::steers;
use super::supervisor::Supervisor;
use super::{RunCtx, RunEvent, run_paused, wait_while_paused};
use andaime_store::{Level, NewEvent, RecoveryAction, now_ms};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

/// How often the feeder looks.
const EVERY: Duration = Duration::from_secs(10);
/// Idle agents that make a cluster hungry: one idle agent is a task about to be taken.
const MIN_IDLE: usize = 1;
/// How long a cluster stays hungry before the feeder asks.
const HUNGRY_FOR_MS: i64 = 30_000;
/// The rolling window of a cluster's Fill request budget: one hour.
const HOUR_MS: i64 = 3_600_000;
/// Most gate rows read to compute gate pressure.
const GATE_ROWS: u32 = 200;
/// How the title of a request for work that goes to the gate starts: health counts them there.
pub(crate) const ASKED_FOR_BUILDS: &str = "The feeder asked for more";
/// Most research tasks one request asks for: as many as one planner session plans well.
const RESEARCH_FILL_MAX: usize = 24;

/// The run's cluster-local progress, used to tell a productive ask from a no-op one and to reset
/// the no-op backoff when the cluster actually makes progress. New tasks added to the cluster do
/// not change it until they start, enter the gate, merge or the holder leases change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DemandKey {
    merged: usize,
    in_flight: usize,
    lease_rev: u64,
}

impl DemandKey {
    fn of(c: &ClusterFlow) -> Self {
        Self {
            merged: usize::try_from(c.merged).unwrap_or(usize::MAX),
            in_flight: usize::try_from(c.running.saturating_add(c.gate).saturating_add(c.sent_back))
                .unwrap_or(usize::MAX),
            lease_rev: c.actionable_holders.iter().map(|h| h.lease_rev).sum(),
        }
    }
}

/// What the feeder remembers about one cluster. `last_action_key` is the cluster's own progress
/// when it was last asked; if it is unchanged when the cooldown ends, the last request produced
/// nothing and the cooldown doubles. `episode` deduplicates throttle and escalation events so
/// one state change emits one note/warn, not one per poll.
#[derive(Clone, Debug)]
struct ClusterMemory {
    hungry_since: Option<i64>,
    last_action_at: Option<i64>,
    cooldown_ms: i64,
    last_action_key: Option<DemandKey>,
    episode: Option<String>,
    /// When its Fill requests of the last rolling hour were sent. Each cluster has its own budget:
    /// a hungry research cluster must not leave the builders without work.
    fills: Vec<i64>,
}

impl ClusterMemory {
    fn new(limits: &FlowLimits) -> Self {
        Self {
            hungry_since: None,
            last_action_at: None,
            cooldown_ms: limits.plan_fill_cooldown_ms.max(1),
            last_action_key: None,
            episode: None,
            fills: Vec::new(),
        }
    }
}

/// Feeder memory, bounded to the clusters that still exist in the run.
#[derive(Clone, Debug, Default)]
struct Memory {
    clusters: HashMap<String, ClusterMemory>,
}

impl Memory {
    /// Undoes the ask marks of one cluster, so a request not queued is retried next round.
    fn forget_action(&mut self, name: &str, fill: bool) {
        if let Some(m) = self.clusters.get_mut(name) {
            m.last_action_at = None;
            m.last_action_key = None;
            if fill {
                m.fills.pop();
            }
        }
    }
}

/// What the feeder asks for, or the episode it records instead of a planner request.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    /// Add up to `ask` tasks (at most `non_improve` of them `path`/`normal`).
    Fill { cluster: String, ask: usize, non_improve: usize },
    /// Ask to narrow/release running lease holders blocking ready work.
    UnblockLease { cluster: String, holders: Vec<String> },
    /// Planning is paused by gate saturation, a WIP cap, a capped provider or the Fill budget.
    Throttled { cluster: String, reason: String },
    /// The cluster's blocked ready work cannot be fixed by a planner (gate/sent-back/paused
    /// holder or unactionable lease holder): escalate instead of asking the planner.
    Escalate { cluster: String, kind: &'static str },
}

fn gate_detail(gate: &GatePressure, idle: usize) -> String {
    let oldest_s = gate.oldest_wait_ms / 1_000;
    let eta_s = gate.eta_ms / 1_000;
    format!(
        "gate queue {}/{} ({} queued, {} checking), gate WIP {}/{}, oldest wait {}s, ETA {}s; {idle} agent(s) idle",
        gate.queue, gate.queue_limit, gate.queued, gate.checking, gate.wip, gate.wip_limit, oldest_s, eta_s
    )
}

/// How many new tasks a cluster's idle agents could take now beside the work that waits for them,
/// or `None` while that work is enough. It is enough from half of what they could take on: a plan
/// costs a planner session, so it is asked for several tasks at once, not for one at a time.
fn refill(snapshot: &FlowSnapshot, c: &ClusterFlow) -> Option<usize> {
    if c.idle == 0 {
        return None;
    }
    let supply = c.pending_agent_work;
    // What is ready, or soon will be, takes its room before anything new.
    let mut room = c.wip_headroom.saturating_sub(c.waiting_soon);
    if !is_research_role(&c.role) {
        let builders = snapshot.clusters.values().filter(|c| !is_research_role(&c.role));
        let taken = builders.fold(0u32, |n, c| n.saturating_add(c.ready).saturating_add(c.waiting_soon));
        room = room.min(snapshot.gate.wip_headroom.saturating_sub(taken));
    }
    let could_take = c.idle.min(supply.saturating_add(room));
    if supply > 0 && supply.saturating_mul(2) >= could_take {
        return None;
    }
    Some(usize::try_from(could_take.saturating_sub(supply)).unwrap_or(usize::MAX))
}

/// The actions due at `now`; updates `memory`.
///
/// Returned actions are already deduplicated per episode: a throttle or escalation only appears on
/// the transition into that state, while Fill and UnblockLease follow the per-cluster hunger
/// timer, cooldown and backoff.
fn due(
    snapshot: &FlowSnapshot,
    limits: &FlowLimits,
    masters_moved: bool,
    memory: &mut Memory,
    now: i64,
) -> Vec<Action> {
    memory.clusters.retain(|name, _| snapshot.clusters.contains_key(name));
    let base = limits.plan_fill_cooldown_ms.max(1);
    let max_cd = limits.plan_fill_max_cooldown_ms.max(base);
    let mut out = Vec::new();
    for (name, c) in &snapshot.clusters {
        let mem = memory.clusters.entry(name.clone()).or_insert_with(|| ClusterMemory::new(limits));
        mem.fills.retain(|at| now.saturating_sub(*at) < HOUR_MS);
        let key = DemandKey::of(c);
        // Cluster-local progress resets the no-op backoff; global task additions never do.
        if mem.last_action_key.is_some_and(|k| k != key) {
            mem.cooldown_ms = base;
        }
        let idle = usize::try_from(c.idle).unwrap_or(usize::MAX);
        let research = is_research_role(&c.role);
        let has_open = c.ready > 0 || c.running > 0 || c.gate > 0 || c.sent_back > 0 || c.waiting > 0 || c.paused > 0;
        let wanted = refill(snapshot, c);
        let unblock_eligible = idle >= MIN_IDLE
            && c.ready > 0
            && c.runnable == 0
            && c.deferred_gate == 0
            && c.blocked_lease > 0
            && !c.actionable_holders.is_empty()
            && c.blocked_gate == 0
            && c.blocked_paused == 0;

        if wanted.is_none() && !unblock_eligible {
            mem.hungry_since = None;
            // An idle cluster whose ready work is deferred by the gate's own WIP cap: throttle.
            let deferred_only = idle >= MIN_IDLE
                && c.ready > 0
                && c.runnable == 0
                && c.deferred_gate > 0
                && c.blocked == 0
                && c.blocked_lease == 0
                && c.blocked_gate == 0
                && c.blocked_paused == 0;
            let blocked_idle = idle >= MIN_IDLE && c.ready > 0 && c.runnable == 0 && c.deferred_gate == 0;
            let episode: Option<(&str, &'static str)> = if deferred_only && !research {
                Some(("throttle:gate", "gate_saturated"))
            } else if blocked_idle && c.blocked_gate > 0 && c.blocked_lease == 0 && c.blocked_paused == 0 {
                Some(("escalate:gate_blocked", "gate_blocked"))
            } else if blocked_idle && c.blocked_paused > 0 && c.blocked_lease == 0 && c.blocked_gate == 0 {
                Some(("escalate:paused_blocked", "paused_blocked"))
            } else if blocked_idle
                && c.blocked_lease > 0
                && c.actionable_holders.is_empty()
                && c.blocked_gate == 0
                && c.blocked_paused == 0
            {
                Some(("escalate:holder_unactionable", "holder_unactionable"))
            } else if idle >= MIN_IDLE && has_open && c.runnable == 0 && !research && snapshot.gate.saturated {
                // The cluster's own work is in the gate (or sent back/waiting behind it) and the
                // gate is saturated: planning is paused, one note per episode.
                Some(("throttle:gate", "gate_saturated"))
            } else {
                None
            };
            match episode {
                Some((episode_key, "gate_saturated")) => {
                    if mem.episode.as_deref() != Some(episode_key) {
                        mem.episode = Some(episode_key.to_owned());
                        out.push(Action::Throttled {
                            cluster: name.clone(),
                            reason: gate_detail(&snapshot.gate, idle),
                        });
                    }
                }
                Some((episode_key, kind)) => {
                    if mem.episode.as_deref() != Some(episode_key) {
                        mem.episode = Some(episode_key.to_owned());
                        out.push(Action::Escalate { cluster: name.clone(), kind });
                    }
                }
                None => mem.episode = None,
            }
            continue;
        }

        // Gate saturation suppresses Fill requests for builder clusters (research work never
        // enters the gate and is exempt), but not a lease Unblock: narrowing a running holder's
        // lease adds no gate work.
        if !unblock_eligible && !research && (snapshot.gate.saturated || snapshot.gate.wip_headroom == 0) {
            mem.hungry_since = None;
            let episode_key = "throttle:gate";
            if mem.episode.as_deref() != Some(episode_key) {
                mem.episode = Some(episode_key.to_owned());
                out.push(Action::Throttled { cluster: name.clone(), reason: gate_detail(&snapshot.gate, idle) });
            }
            continue;
        }
        if !unblock_eligible && c.wip_headroom == 0 {
            mem.hungry_since = None;
            let episode_key = "throttle:cluster_wip";
            if mem.episode.as_deref() != Some(episode_key) {
                mem.episode = Some(episode_key.to_owned());
                out.push(Action::Throttled {
                    cluster: name.clone(),
                    reason: format!("cluster WIP at cap {}/{} for `{name}`; {idle} agent(s) idle", c.wip, c.wip_limit),
                });
            }
            continue;
        }

        let mut ask = 0usize;
        let mut non_improve = 0usize;
        if let Some(wanted) = wanted.filter(|_| !unblock_eligible) {
            let throttle = if masters_moved {
                Some(("throttle:masters", "control provider capped: masters run on the worker model".to_owned()))
            } else if limits.plan_fill_requests_per_hour == 0 {
                Some((
                    "throttle:fills_disabled",
                    "feeder fills are disabled (plan_fill_requests_per_hour = 0)".to_owned(),
                ))
            } else if u32::try_from(mem.fills.len()).unwrap_or(u32::MAX) >= limits.plan_fill_requests_per_hour {
                Some(("throttle:budget", format!("fill request budget spent: {} in the last hour", mem.fills.len())))
            } else {
                ask = wanted.min(if research { RESEARCH_FILL_MAX } else { limits.plan_fill_max_tasks });
                if ask == 0 {
                    Some(("throttle:headroom", "no gate or cluster WIP headroom for new work".to_owned()))
                } else {
                    non_improve = limits.plan_fill_non_improve.min(ask);
                    None
                }
            };
            if let Some((episode_key, reason)) = throttle {
                mem.hungry_since = None;
                if mem.episode.as_deref() != Some(episode_key) {
                    mem.episode = Some(episode_key.to_owned());
                    out.push(Action::Throttled { cluster: name.clone(), reason });
                }
                continue;
            }
        }
        mem.episode = None;

        let since = *mem.hungry_since.get_or_insert(now);
        if now.saturating_sub(since) < HUNGRY_FOR_MS {
            continue;
        }
        let cooled = mem.last_action_at.is_none_or(|at| now.saturating_sub(at) >= mem.cooldown_ms);
        if !cooled {
            continue;
        }
        if let Some(last) = mem.last_action_key {
            if last == key {
                mem.cooldown_ms = mem.cooldown_ms.saturating_mul(2).min(max_cd);
                mem.last_action_at = Some(now);
                continue;
            }
            mem.cooldown_ms = base;
        }
        if unblock_eligible {
            let holders: Vec<String> = c.actionable_holders.iter().map(|h| h.task.clone()).collect();
            mem.last_action_at = Some(now);
            mem.last_action_key = Some(key);
            out.push(Action::UnblockLease { cluster: name.clone(), holders });
        } else if ask > 0 {
            mem.last_action_at = Some(now);
            mem.last_action_key = Some(key);
            mem.fills.push(now);
            out.push(Action::Fill { cluster: name.clone(), ask, non_improve });
        }
    }
    out
}

/// The request the plan master gets for a cluster with more idle agents than work for them.
fn request(name: &str, c: &ClusterFlow, ask: usize) -> String {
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
fn unblock_request(name: &str, c: &ClusterFlow, holders: &[String]) -> String {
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
fn feed_event(planner: String, name: &str, c: &ClusterFlow, ask: usize) -> NewEvent {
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
fn unblock_event(planner: String, name: &str, c: &ClusterFlow, holders: &[String]) -> NewEvent {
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
fn throttle_event(planner: String, name: &str, reason: &str) -> NewEvent {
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
fn escalate_event(name: &str, kind: &str, c: &ClusterFlow) -> NewEvent {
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

/// Bounded automatic recovery of paused tasks. Deterministic normalization/requeue actions
/// happen in the store; a packet that needs planning skill is marked repair-pending, so that the
/// next look does not ask again (a paused task is not dispatched either way), and sent as a
/// `Reissue` plan request. Returns `false` when the planner channel is closed.
async fn recover_paused(ctx: &RunCtx, limits: &FlowLimits, replan: &mpsc::Sender<PlanAsk>) -> bool {
    let now = now_ms();
    let actions = match ctx
        .store
        .recover_paused_tasks(ctx.run_id, &limits.recovery_limits(), now, ctx.settings.lease_policy)
        .await
    {
        Ok(actions) => actions,
        Err(e) => {
            tracing::warn!(error = %e, "could not run paused-task recovery");
            return true;
        }
    };
    for action in actions {
        match action {
            RecoveryAction::Normalized { task, from, to } => {
                let event = NewEvent {
                    level: Level::Note,
                    kind: "task",
                    subject: task.clone(),
                    title: format!("{task} was repaired automatically"),
                    detail: format!("Its done-test was normalized from `{from}` to `{to}` and the task was requeued."),
                    link: "tasks",
                };
                if let Err(e) = ctx.store.add_event(event).await {
                    tracing::warn!(error = %e, "recording an automatic task repair failed");
                }
                ctx.emit(RunEvent::Task { id: task });
            }
            RecoveryAction::Reissued { task, class, attempts } => {
                let event = NewEvent {
                    level: Level::Note,
                    kind: "task",
                    subject: task.clone(),
                    title: format!("{task} was requeued automatically"),
                    detail: format!(
                        "A {} failure paused it; it was requeued with its counters reset (automatic attempt {attempts} of \
                         {}).",
                        class.as_str(),
                        limits.max_reissues_per_lineage
                    ),
                    link: "tasks",
                };
                if let Err(e) = ctx.store.add_event(event).await {
                    tracing::warn!(error = %e, "recording an automatic task reissue failed");
                }
                ctx.emit(RunEvent::Task { id: task });
            }
            RecoveryAction::NeedsRepair { task, class, reason } => {
                if held(ctx, &ctx.names.planner(1)).await {
                    continue;
                }
                match ctx.store.set_task_repair_pending(&task, true).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        tracing::warn!(task = %task, error = %e, "could not hold a task for automatic repair");
                        continue;
                    }
                }
                let title = match ctx.store.task(&task).await {
                    Ok(Some(row)) => row.title,
                    _ => String::new(),
                };
                let body = format!(
                    "The feeder needs a repair for paused task {task} ({title}) after a {} failure: {reason}\nUse \
                     `amend_task` to fix its packet in place (done_test/files/deps) or `add_tasks` with \
                     \"replaces\": \"{task}\" to split or replace it. Do not pause it first.",
                    class.as_str()
                );
                let req = PlanRequest::reissue(&[task.as_str()], body);
                match replan.try_send(req.into()) {
                    Ok(()) => {
                        if let Err(e) = ctx.store.count_auto_reissue(&task).await {
                            tracing::warn!(task = %task, error = %e, "could not count an automatic repair request");
                        }
                        let event = NewEvent {
                            level: Level::Note,
                            kind: "plan",
                            subject: ctx.names.planner(1),
                            title: format!("The feeder asked to repair {task}"),
                            detail: format!("{} failure: {reason}", class.as_str()),
                            link: "tasks",
                        };
                        if let Err(e) = ctx.store.add_event(event).await {
                            tracing::warn!(error = %e, "recording an automatic repair request failed");
                        }
                    }
                    Err(TrySendError::Full(_)) => {
                        if let Err(e) = ctx.store.set_task_repair_pending(&task, false).await {
                            tracing::warn!(task = %task, error = %e, "could not release a task's repair marker");
                        }
                    }
                    Err(TrySendError::Closed(_)) => {
                        let _ = ctx.store.set_task_repair_pending(&task, false).await;
                        return false;
                    }
                }
            }
            RecoveryAction::Deferred { .. } => {}
            RecoveryAction::Escalated { task, class, reason } => {
                // The prover gives its own pieces of work up and hands the next one out.
                let own = matches!(ctx.store.task(&task).await, Ok(Some(row)) if row.own_piece() || row.builds_slice());
                let next = if own { "The next piece of work follows it" } else { "Repair, reissue or reassign it" };
                let event = NewEvent {
                    level: if own { Level::Info } else { Level::Warn },
                    kind: "task",
                    subject: task.clone(),
                    title: if own { format!("{task} is given up") } else { format!("Paused task {task} needs repair") },
                    detail: format!("Automatic recovery stopped ({}): {reason}. {next}.", class.as_str()),
                    link: "tasks",
                };
                if let Err(e) = ctx.store.add_event(event).await {
                    tracing::warn!(error = %e, "recording a paused-task escalation failed");
                }
            }
        }
    }
    true
}

/// What is left to do in a project with outcomes: there, what does not work asks for work and not
/// who is idle, so only the work that is there already is helped along.
fn for_what_is_there(mut actions: Vec<Action>) -> Vec<Action> {
    actions.retain(|a| !matches!(a, Action::Fill { .. } | Action::Throttled { .. }));
    actions
}

/// Runs the feeder until shutdown, or until the plan master is gone (a done run).
pub async fn run_feeder(ctx: RunCtx, supervisor: Supervisor, replan: mpsc::Sender<PlanAsk>) {
    let mut memory = Memory::default();
    let mut events = ctx.events.subscribe();
    // Check at once on (re)start: in-memory requests were lost with the previous controller.
    let mut wait = Duration::ZERO;
    let limits = FlowLimits::for_settings(&ctx.settings);
    let configured = configured_clusters(&ctx.settings);
    loop {
        tokio::select! {
            biased;
            () = ctx.shutdown.cancelled() => return,
            () = tokio::time::sleep(wait) => {}
        }
        wait = EVERY;
        // A paused run asks for no work: wait for its resume, or shutdown.
        if !wait_while_paused(&ctx, &mut events).await {
            return;
        }
        // Bounded automatic recovery of paused tasks: normalize/requeue safe faults and ask
        // the planner to repair or replace packets that need a decision. Runs even while the
        // planner is held; the NeedsRepair branch respects the hold and sends nothing then.
        if !recover_paused(&ctx, &limits, &replan).await {
            return;
        }
        if held(&ctx, &ctx.names.planner(1)).await {
            continue;
        }
        let (agents, tasks, merged) = match (
            ctx.store.agents(ctx.run_id).await,
            ctx.store.open_tasks(ctx.run_id).await,
            ctx.store.merged_by_cluster(ctx.run_id).await,
        ) {
            (Ok(a), Ok(t), Ok(m)) => (a, t, m),
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                tracing::warn!(error = %e, "the feeder could not read the run");
                continue;
            }
        };
        // Without any task yet, the first plan is on its way.
        if tasks.is_empty() && ctx.store.task_counts(ctx.run_id).await.is_ok_and(|counts| counts.is_empty()) {
            continue;
        }
        let gate_rows = match ctx.store.gate_rows(ctx.run_id, GATE_ROWS).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, "the feeder could not read the gate rows");
                Vec::new()
            }
        };
        let busy = supervisor.running();
        let working = supervisor.working_on();
        let mut snapshot = FlowSnapshot::snapshot(
            &tasks,
            &agents,
            &working,
            &busy,
            ctx.settings.lease_policy,
            &limits,
            &gate_rows,
            &configured,
            now_ms(),
        );
        snapshot.set_merged(&merged);
        let before = memory.clone();
        let actions = due(&snapshot, &limits, ctx.models.masters_moved(), &mut memory, now_ms());
        // A pause landing while the counts are read still enqueues no plan: undo the ask
        // marks and wait for the resume on the next round.
        if run_paused(&ctx).await {
            memory = before;
            continue;
        }
        let actions = if steers(&ctx).await { for_what_is_there(actions) } else { actions };
        for action in actions {
            match action {
                Action::Fill { cluster, ask, non_improve } => {
                    let Some(c) = snapshot.clusters.get(&cluster) else { continue };
                    let now = now_ms();
                    let event = feed_event(ctx.names.planner(1), &cluster, c, ask);
                    let req = PlanRequest::fill(&cluster, request(&cluster, c, ask), ask, non_improve, &limits, now);
                    match replan.try_send(req.into()) {
                        Ok(()) => {
                            if let Err(e) = ctx.store.add_event(event).await {
                                tracing::warn!(error = %e, "recording a feeder event failed");
                            }
                        }
                        Err(TrySendError::Full(_)) => memory.forget_action(&cluster, true),
                        Err(TrySendError::Closed(_)) => return,
                    }
                }
                Action::UnblockLease { cluster, holders } => {
                    let Some(c) = snapshot.clusters.get(&cluster) else { continue };
                    let event = unblock_event(ctx.names.planner(1), &cluster, c, &holders);
                    let req = PlanRequest::unblock(&cluster, unblock_request(&cluster, c, &holders), &limits, now_ms());
                    match replan.try_send(req.into()) {
                        Ok(()) => {
                            if let Err(e) = ctx.store.add_event(event).await {
                                tracing::warn!(error = %e, "recording a feeder event failed");
                            }
                        }
                        Err(TrySendError::Full(_)) => memory.forget_action(&cluster, false),
                        Err(TrySendError::Closed(_)) => return,
                    }
                }
                Action::Throttled { cluster, reason } => {
                    let event = throttle_event(ctx.names.planner(1), &cluster, &reason);
                    if let Err(e) = ctx.store.add_event(event).await {
                        tracing::warn!(error = %e, "recording a feeder throttle event failed");
                    }
                }
                Action::Escalate { cluster, kind } => {
                    let Some(c) = snapshot.clusters.get(&cluster) else { continue };
                    let event = escalate_event(&cluster, kind, c);
                    if let Err(e) = ctx.store.add_event(event).await {
                        tracing::warn!(error = %e, "recording a feeder escalation failed");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::flow::FlowClusterConfig;
    use andaime_store::{
        AgentOrigin, AgentRow, AgentState, GateRow, GateState, LeasePolicy, TaskData, TaskRow, TaskState,
    };
    use serde_json::json;
    use std::collections::HashSet;

    const SEC: i64 = 1_000;

    fn config(id: &str, role: &str, agents: u32) -> FlowClusterConfig {
        FlowClusterConfig { id: id.into(), role: role.into(), agents }
    }

    fn agent(id: &str, cluster: &str, role: &str) -> AgentRow {
        AgentRow {
            id: id.into(),
            run_id: 1,
            cluster: cluster.into(),
            role: role.into(),
            state: AgentState::Idle,
            updated_at: 0,
            worker_id: Some("w-1".into()),
            task_id: None,
            doing: String::new(),
            turns: 0,
            session: 0,
            paused_reason: String::new(),
            data: json!({}),
            origin: AgentOrigin::Configured,
        }
    }

    fn idle_agents(cluster: &str, role: &str, n: usize) -> Vec<AgentRow> {
        (1..=n).map(|i| agent(&format!("{role}-{i:02}"), cluster, role)).collect()
    }

    fn task(id: &str, seq: i64, state: TaskState, kind: &str, cluster: &str, files: &[&str]) -> TaskRow {
        TaskRow {
            id: id.into(),
            run_id: 1,
            seq,
            cluster: cluster.into(),
            title: id.into(),
            kind: kind.into(),
            priority: "normal".into(),
            state,
            owner: None,
            updated_at: 0,
            deps: Vec::new(),
            data: TaskData {
                files: files.iter().map(|f| (*f).to_owned()).collect(),
                done_test: if kind == "build" { "true".into() } else { String::new() },
                ..TaskData::default()
            },
        }
    }

    fn snapshot_with(
        tasks: &[TaskRow],
        agents: &[AgentRow],
        configured: &[FlowClusterConfig],
        limits: &FlowLimits,
        working: &HashSet<String>,
        gate_rows: &[GateRow],
    ) -> FlowSnapshot {
        FlowSnapshot::snapshot(
            tasks,
            agents,
            working,
            &HashSet::new(),
            LeasePolicy::Legacy,
            limits,
            gate_rows,
            configured,
            1_000_000,
        )
    }

    fn empty_limits() -> FlowLimits {
        FlowLimits {
            gate_wip_limit: 100,
            plan_fill_cooldown_ms: 300 * SEC,
            plan_fill_max_cooldown_ms: 1800 * SEC,
            ..FlowLimits::default()
        }
    }

    /// One open task used to keep twenty idle agents from being fed at all.
    #[test]
    fn idle_agents_are_fed_when_the_open_work_does_not_reach_them() {
        let limits = empty_limits();
        let agents = idle_agents("build", "builder", 20);
        let configured = [config("build", "builder", 20)];
        for state in [TaskState::Gate, TaskState::SentBack, TaskState::Waiting, TaskState::Running, TaskState::Paused] {
            let tasks = vec![task("T-1", 1, state, "build", "build", &["src/a.rs"])];
            let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
            let mut mem = Memory::default();
            assert!(due(&s, &limits, false, &mut mem, 0).is_empty(), "{state:?}: hungry for thirty seconds first");
            let actions = due(&s, &limits, false, &mut mem, 30 * SEC);
            assert!(matches!(actions.as_slice(), [Action::Fill { ask: 8, .. }]), "{state:?}: {actions:?}");
        }
    }

    #[test]
    fn a_refill_waits_until_the_ready_work_is_under_half_of_what_can_be_taken() {
        let limits = FlowLimits { plan_fill_max_tasks: 64, ..empty_limits() };
        let configured = [config("build", "builder", 20)];
        let ready = |n: i64| -> Vec<TaskRow> {
            (1..=n)
                .map(|i| task(&format!("T-{i}"), i, TaskState::Ready, "build", "build", &[&format!("src/{i}.rs")]))
                .collect()
        };
        let ask = |tasks: &[TaskRow], idle: usize, limits: &FlowLimits| {
            let agents = idle_agents("build", "builder", idle);
            let s = snapshot_with(tasks, &agents, &configured, limits, &HashSet::new(), &[]);
            refill(&s, &s.clusters["build"])
        };
        assert_eq!(ask(&ready(5), 10, &limits), None, "half of the idle agents have work");
        assert_eq!(ask(&ready(4), 10, &limits), Some(6));
        assert_eq!(ask(&ready(1), 1, &limits), None);
        assert_eq!(ask(&[], 1, &limits), Some(1));
        assert_eq!(ask(&ready(1), 0, &limits), None, "nobody is idle");
        // The gate takes six at once: beside the two ready ones there is room for four.
        let gate = FlowLimits { gate_wip_limit: 6, ..limits };
        assert_eq!(ask(&ready(2), 10, &gate), Some(4));
        assert_eq!(ask(&ready(3), 10, &gate), None, "half of what the gate takes is ready");
        assert_eq!(ask(&ready(8), 10, &gate), None);
    }

    #[test]
    fn a_gate_saturated_cluster_with_its_own_work_in_the_gate_logs_one_throttle_and_never_feeds() {
        let limits = empty_limits();
        let tasks = vec![
            task("T-1", 1, TaskState::Gate, "build", "build", &["src/a.rs"]),
            task("T-2", 2, TaskState::Gate, "build", "build", &["src/b.rs"]),
        ];
        let agents = idle_agents("build", "builder", 5);
        let configured = [config("build", "builder", 5)];
        let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
        assert!(s.gate.saturated);
        let mut mem = Memory::default();
        let first = due(&s, &limits, false, &mut mem, 0);
        assert!(
            matches!(first.as_slice(), [Action::Throttled { cluster, reason }] if cluster == "build" && reason.contains("gate queue 2/2")),
            "{first:?}"
        );
        assert!(due(&s, &limits, false, &mut mem, 10 * SEC).is_empty(), "one note per episode");
        assert!(due(&s, &limits, false, &mut mem, 1_000 * SEC).is_empty(), "no Fill while the gate holds the work");
    }

    #[test]
    fn gate_saturation_throttles_once_per_episode_and_clears_when_the_gate_drains() {
        let limits = empty_limits();
        // Two gate tasks fill the default queue limit (2 entries / parallelism 1), saturating the gate.
        let tasks = vec![
            task("T-1", 1, TaskState::Gate, "build", "build", &["src/a.rs"]),
            task("T-2", 2, TaskState::Gate, "build", "build", &["src/b.rs"]),
        ];
        let agents = idle_agents("other", "builder", 2);
        let configured = [config("build", "builder", 2), config("other", "builder", 2)];
        let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
        assert!(s.gate.saturated, "{:?}", s.gate);
        let mut mem = Memory::default();
        let first = due(&s, &limits, false, &mut mem, 0);
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(
            matches!(&first[0], Action::Throttled { cluster, reason } if cluster == "other" && reason.contains("gate queue 2/2")),
            "{first:?}"
        );
        assert!(due(&s, &limits, false, &mut mem, 10 * SEC).is_empty(), "same episode: one event only");
        assert!(due(&s, &limits, false, &mut mem, 500 * SEC).is_empty(), "still cooling/one episode");
        // Drain the gate: the episode clears, and once hungry the empty cluster is fed.
        let empty_tasks: Vec<TaskRow> = Vec::new();
        let s = snapshot_with(&empty_tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
        assert!(!s.gate.saturated);
        assert!(due(&s, &limits, false, &mut mem, 510 * SEC).is_empty(), "hungry clock starts over");
        assert!(due(&s, &limits, false, &mut mem, 530 * SEC).is_empty(), "not thirty seconds yet");
        let fed = due(&s, &limits, false, &mut mem, 541 * SEC);
        assert!(
            matches!(fed.as_slice(), [Action::Fill { cluster, ask, .. }] if cluster == "other" && *ask == 2),
            "{fed:?}"
        );
    }

    #[test]
    fn with_outcomes_nobody_looks_for_work_for_idle_agents() {
        let cluster = || "build".to_owned();
        let all = vec![
            Action::Fill { cluster: cluster(), ask: 8, non_improve: 2 },
            Action::Throttled { cluster: cluster(), reason: String::new() },
            Action::UnblockLease { cluster: cluster(), holders: Vec::new() },
            Action::Escalate { cluster: cluster(), kind: "gate_blocked" },
        ];
        let left = for_what_is_there(all);
        assert!(matches!(left.as_slice(), [Action::UnblockLease { .. }, Action::Escalate { .. }]), "{left:?}");
    }

    #[test]
    fn fill_ask_is_bounded_by_idle_max_tasks_wip_and_gate_headroom_never_twice_idle() {
        let configured = [config("build", "builder", 20)];
        let agents = idle_agents("build", "builder", 20);
        // Wide gate WIP, 20 idle, max 8 -> ask 8.
        let wide = empty_limits();
        let s = snapshot_with(&[], &agents, &configured, &wide, &HashSet::new(), &[]);
        let mut mem = Memory::default();
        assert!(due(&s, &wide, false, &mut mem, 0).is_empty());
        let actions = due(&s, &wide, false, &mut mem, 30 * SEC);
        assert!(
            matches!(actions.as_slice(), [Action::Fill { cluster, ask: 8, non_improve: 2 }] if cluster == "build"),
            "{actions:?}"
        );

        // One idle agent asks for one task, never two.
        let one = idle_agents("build", "builder", 1);
        let s = snapshot_with(&[], &one, &[config("build", "builder", 4)], &wide, &HashSet::new(), &[]);
        let mut mem = Memory::default();
        due(&s, &wide, false, &mut mem, 0);
        let actions = due(&s, &wide, false, &mut mem, 30 * SEC);
        assert!(matches!(actions.as_slice(), [Action::Fill { ask: 1, non_improve: 1, .. }]), "{actions:?}");

        // Cluster WIP cap: 1 configured agent * 2 = 2 -> ask 2.
        let capped = [config("build", "builder", 1)];
        let s = snapshot_with(&[], &agents, &capped, &wide, &HashSet::new(), &[]);
        let mut mem = Memory::default();
        due(&s, &wide, false, &mut mem, 0);
        let actions = due(&s, &wide, false, &mut mem, 30 * SEC);
        assert!(matches!(actions.as_slice(), [Action::Fill { ask: 2, .. }]), "{actions:?}");

        // Gate headroom: default limits (wip limit 3) bound the ask to 3 even with 20 idle.
        let default = FlowLimits::default();
        let s = snapshot_with(&[], &agents, &configured, &default, &HashSet::new(), &[]);
        let mut mem = Memory::default();
        due(&s, &default, false, &mut mem, 0);
        let actions = due(&s, &default, false, &mut mem, 30 * SEC);
        assert!(matches!(actions.as_slice(), [Action::Fill { ask: 3, .. }]), "{actions:?}");
        assert_eq!(s.gate.wip_headroom, 3);

        // Research is not bounded by the build gate's headroom.
        let research_agents = idle_agents("research", "researcher", 20);
        let research_config = [config("research", "researcher", 20)];
        let s = snapshot_with(&[], &research_agents, &research_config, &default, &HashSet::new(), &[]);
        let mut mem = Memory::default();
        due(&s, &default, false, &mut mem, 0);
        let actions = due(&s, &default, false, &mut mem, 30 * SEC);
        assert!(matches!(actions.as_slice(), [Action::Fill { ask: 20, .. }]), "{actions:?}");
        let many = idle_agents("research", "researcher", 60);
        let s = snapshot_with(&[], &many, &[config("research", "researcher", 60)], &default, &HashSet::new(), &[]);
        let mut mem = Memory::default();
        due(&s, &default, false, &mut mem, 0);
        let actions = due(&s, &default, false, &mut mem, 30 * SEC);
        assert!(matches!(actions.as_slice(), [Action::Fill { ask: RESEARCH_FILL_MAX, .. }]), "{actions:?}");
    }

    #[test]
    fn cluster_cooldown_is_not_reset_by_task_adds_elsewhere_or_here_but_progress_resets_it() {
        let limits = empty_limits();
        let configured = [config("research", "researcher", 2), config("build", "builder", 20)];
        let agents = idle_agents("build", "builder", 20);
        let mut mem = Memory::default();
        let s = snapshot_with(&[], &agents, &configured, &limits, &HashSet::new(), &[]);
        assert!(due(&s, &limits, false, &mut mem, 0).is_empty());
        let first = due(&s, &limits, false, &mut mem, 30 * SEC);
        assert!(matches!(first.as_slice(), [Action::Fill { cluster, ask: 8, .. }] if cluster == "build"), "{first:?}");
        assert_eq!(mem.clusters["build"].cooldown_ms, 300 * SEC);

        // Tasks added to another cluster (ready/running) do not touch build's progress key.
        let tasks = vec![
            task("T-1", 1, TaskState::Ready, "build", "research", &["r/a.rs"]),
            task("T-2", 2, TaskState::Running, "build", "research", &["r/b.rs"]),
        ];
        let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
        assert!(due(&s, &limits, false, &mut mem, 120 * SEC).is_empty(), "cooling down");
        assert!(due(&s, &limits, false, &mut mem, 329 * SEC).is_empty(), "still cooling down");

        // After the base cooldown with no build progress: backoff doubles, no ask.
        assert!(due(&s, &limits, false, &mut mem, 330 * SEC).is_empty(), "no-op backoff");
        assert_eq!(mem.clusters["build"].cooldown_ms, 600 * SEC);

        // Build progress (a task merged) resets the backoff to base, and the next ask waits the
        // base cooldown from the last (no-op) ask at 330s.
        let mut tasks = tasks;
        tasks.push(task("T-3", 3, TaskState::Merged, "build", "build", &["src/a.rs"]));
        let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
        assert!(due(&s, &limits, false, &mut mem, 400 * SEC).is_empty(), "backoff reset, still cooling");
        assert_eq!(mem.clusters["build"].cooldown_ms, 300 * SEC);
        assert!(due(&s, &limits, false, &mut mem, 629 * SEC).is_empty(), "base cooldown from the last ask");
        let again = due(&s, &limits, false, &mut mem, 630 * SEC);
        assert!(matches!(again.as_slice(), [Action::Fill { cluster, .. }] if cluster == "build"), "{again:?}");

        // Planner-added ready tasks in the cluster itself do not reset the cooldown either.
        for i in 4..14 {
            tasks.push(task(&format!("T-{i}"), i, TaskState::Ready, "build", "build", &[&format!("src/{i}.rs")]));
        }
        let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
        assert_eq!(mem.clusters["build"].cooldown_ms, 300 * SEC);
        assert!(
            due(&s, &limits, false, &mut mem, 931 * SEC).is_empty(),
            "no Fill while half of the idle agents have ready work"
        );
        assert_eq!(mem.clusters["build"].cooldown_ms, 300 * SEC, "cooldown not reset by a task add");
    }

    #[test]
    fn unblock_is_only_for_actionable_running_holder_leases() {
        let limits = empty_limits();
        let agents = idle_agents("build", "builder", 2);
        let mut holder = task("T-1", 1, TaskState::Running, "build", "build", &["src/**"]);
        holder.owner = Some("builder-01".into());
        let mut holder_mem = agents[0].clone();
        holder_mem.state = AgentState::Tool;
        holder_mem.task_id = Some("T-1".into());
        let blocked = task("T-2", 2, TaskState::Ready, "build", "build", &["src/a.rs"]);
        let configured = [config("build", "builder", 2)];
        let s = snapshot_with(
            &[holder.clone(), blocked.clone()],
            &[holder_mem.clone(), agents[1].clone()],
            &configured,
            &limits,
            &HashSet::new(),
            &[],
        );
        let mut mem = Memory::default();
        assert!(due(&s, &limits, false, &mut mem, 0).is_empty());
        let actions = due(&s, &limits, false, &mut mem, 30 * SEC);
        assert!(
            matches!(actions.as_slice(), [Action::UnblockLease { cluster, holders }] if cluster == "build" && holders == &["T-1".to_owned()]),
            "{actions:?}"
        );
        let req = unblock_request("build", &s.clusters["build"], &["T-1".into()]);
        assert!(req.contains("has 1 idle builder agents and 1 ready task(s) that cannot start"), "{req}");
        assert!(req.contains("lease overlap with running work: 1"), "{req}");
        assert!(req.contains("T-1 (running, owner builder-01, lease_rev 0"), "{req}");
        assert!(req.contains("Do not add new tasks for this cluster"), "{req}");
        assert!(req.contains("unblock, consolidate or narrow existing tasks"), "{req}");
        assert!(req.contains("Do not duplicate existing tasks"), "{req}");

        // Gate/SentBack holders are immutable to the planner: no Unblock, one escalation.
        for state in [TaskState::Gate, TaskState::SentBack] {
            let holder = task("T-1", 1, state, "build", "build", &["src/**"]);
            let s = snapshot_with(&[holder, blocked.clone()], &agents, &configured, &limits, &HashSet::new(), &[]);
            let mut mem = Memory::default();
            let actions = due(&s, &limits, false, &mut mem, 0);
            assert!(
                matches!(actions.as_slice(), [Action::Escalate { cluster, kind: "gate_blocked" }] if cluster == "build"),
                "{state:?}: {actions:?}"
            );
            assert!(due(&s, &limits, false, &mut mem, 10 * SEC).is_empty(), "one escalation per episode");
            assert!(due(&s, &limits, false, &mut mem, 300 * SEC).is_empty(), "never a planner request");
        }

        // A paused holder holding through a live session escalates to the owner instead.
        let mut paused = task("T-1", 1, TaskState::Paused, "build", "build", &["src/**"]);
        paused.owner = Some("builder-01".into());
        let working: HashSet<String> = ["T-1".to_owned()].into_iter().collect();
        let s = snapshot_with(&[paused, blocked.clone()], &agents, &configured, &limits, &working, &[]);
        let mut mem = Memory::default();
        let actions = due(&s, &limits, false, &mut mem, 0);
        assert!(matches!(actions.as_slice(), [Action::Escalate { kind: "paused_blocked", .. }]), "{actions:?}");

        // A lease blocked by a Ready task a live session still works on is not actionable either.
        let working_holder = task("T-1", 1, TaskState::Ready, "build", "build", &["src/**"]);
        let working: HashSet<String> = ["T-1".to_owned()].into_iter().collect();
        let s = snapshot_with(&[working_holder, blocked.clone()], &agents, &configured, &limits, &working, &[]);
        let mut mem = Memory::default();
        let actions = due(&s, &limits, false, &mut mem, 0);
        assert!(matches!(actions.as_slice(), [Action::Escalate { kind: "holder_unactionable", .. }]), "{actions:?}");
    }

    #[test]
    fn masters_moved_gate_headroom_and_fill_budget_throttle_with_one_episode_event() {
        let limits = FlowLimits { plan_fill_requests_per_hour: 2, ..empty_limits() };
        let agents = idle_agents("build", "builder", 20);
        let configured = [config("build", "builder", 20)];
        let s = snapshot_with(&[], &agents, &configured, &limits, &HashSet::new(), &[]);

        let mut mem = Memory::default();
        let actions = due(&s, &limits, true, &mut mem, 0);
        assert!(
            matches!(actions.as_slice(), [Action::Throttled { cluster, reason }] if cluster == "build" && reason.contains("control provider capped")),
            "{actions:?}"
        );
        assert!(due(&s, &limits, true, &mut mem, 10 * SEC).is_empty(), "one episode event");

        // Budget: two Fill requests allowed per rolling hour.
        let mut mem = Memory::default();
        due(&s, &limits, false, &mut mem, 0);
        assert!(matches!(due(&s, &limits, false, &mut mem, 30 * SEC).as_slice(), [Action::Fill { .. }]));
        let reset = |mem: &mut Memory| {
            let m = mem.clusters.get_mut("build").unwrap();
            m.last_action_at = None;
            m.last_action_key = None;
            m.hungry_since = Some(0);
        };
        reset(&mut mem);
        assert!(matches!(due(&s, &limits, false, &mut mem, 40 * SEC).as_slice(), [Action::Fill { .. }]));
        reset(&mut mem);
        let throttled = due(&s, &limits, false, &mut mem, 50 * SEC);
        assert!(
            matches!(throttled.as_slice(), [Action::Throttled { reason, .. }] if reason.contains("budget")),
            "{throttled:?}"
        );
        assert!(due(&s, &limits, false, &mut mem, 60 * SEC).is_empty(), "one event for the budget episode");
        // The window rolls: an hour after the first request the budget returns.
        let later = 30 * SEC + HOUR_MS;
        assert!(due(&s, &limits, false, &mut mem, later).is_empty(), "hungry clock starts again");
        assert!(
            matches!(due(&s, &limits, false, &mut mem, later + 30 * SEC).as_slice(), [Action::Fill { .. }]),
            "budget rolled"
        );
    }

    #[test]
    fn a_cluster_that_spent_its_fill_budget_leaves_the_others_theirs() {
        let limits = FlowLimits { plan_fill_requests_per_hour: 1, ..empty_limits() };
        let mut agents = idle_agents("build", "builder", 4);
        agents.extend(idle_agents("study", "researcher", 4));
        let configured = [config("build", "builder", 4), config("study", "researcher", 4)];
        let s = snapshot_with(&[], &agents, &configured, &limits, &HashSet::new(), &[]);
        let mut mem = Memory::default();
        due(&s, &limits, false, &mut mem, 0);
        let study = mem.clusters.get_mut("study").unwrap();
        study.fills = vec![0];
        study.hungry_since = Some(0);
        let actions = due(&s, &limits, false, &mut mem, 30 * SEC);
        assert!(
            matches!(actions.as_slice(), [Action::Fill { cluster: a, .. }, Action::Throttled { cluster: b, .. }]
                if a == "build" && b == "study"),
            "{actions:?}"
        );
        // A request that was not queued costs nothing.
        mem.forget_action("build", true);
        assert!(mem.clusters["build"].fills.is_empty() && mem.clusters["study"].fills == [0]);
    }

    #[test]
    fn live_idle_excludes_unplaced_and_busy_agents_and_blocked_mix_is_not_hungry() {
        let limits = empty_limits();
        let configured = [config("build", "builder", 2)];
        // Unplaced agent: not live idle, so never fed.
        let mut unplaced = agent("builder-01", "build", "builder");
        unplaced.worker_id = None;
        let s = snapshot_with(&[], &[unplaced], &configured, &limits, &HashSet::new(), &[]);
        assert_eq!(s.clusters["build"].idle, 0);
        let mut mem = Memory::default();
        assert!(due(&s, &limits, false, &mut mem, 30 * SEC).is_empty());

        // A cluster with one runnable task and one lease-blocked task is not hungry.
        let agents = idle_agents("build", "builder", 2);
        let mut holder = task("T-1", 1, TaskState::Running, "build", "build", &["src/a.rs"]);
        holder.owner = Some("builder-01".into());
        let blocked_ready = task("T-2", 2, TaskState::Ready, "build", "build", &["src/a.rs"]);
        let runnable = task("T-3", 3, TaskState::Ready, "build", "build", &["src/b.rs"]);
        let s = snapshot_with(&[holder, blocked_ready, runnable], &agents, &configured, &limits, &HashSet::new(), &[]);
        assert_eq!((s.clusters["build"].runnable, s.clusters["build"].blocked_lease), (1, 1));
        let mut mem = Memory::default();
        assert!(due(&s, &limits, false, &mut mem, 0).is_empty());
        assert!(due(&s, &limits, false, &mut mem, 300 * SEC).is_empty());
    }

    #[test]
    fn the_request_has_no_minimum_and_fits_the_role() {
        let limits = empty_limits();
        let agents = idle_agents("research", "researcher", 20);
        let s = snapshot_with(
            &[],
            &agents,
            &[config("research", "researcher", 20), config("build", "builder", 0)],
            &limits,
            &HashSet::new(),
            &[],
        );
        let c = &s.clusters["research"];
        let r = request("research", c, 8);
        assert!(r.contains("The research cluster has 20 idle researcher agents"), "{r}");
        assert!(r.contains("Add up to 8 new tasks for the research cluster"), "{r}");
        assert!(!r.contains("at least"), "no forced minimum: {r}");
        assert!(r.contains("only if genuinely needed"), "{r}");
        assert!(r.contains("if none are needed, finish without adding tasks and say why"), "{r}");
        assert!(r.contains("must say what it is for"), "{r}");
        assert!(r.contains("an open task"), "{r}");
        assert!(r.contains("Do not add tasks that only repeat"), "{r}");
        let b = request("build", &s.clusters["build"], 4);
        // build cluster has no agent rows here, so only check the role text.
        assert!(b.contains("do not wait on the open chain"), "{b}");
        assert!(!b.contains("at least"), "no forced minimum: {b}");
        let event = feed_event("master-plan".into(), "research", c, 8);
        assert_eq!(event.level, Level::Note);
        assert_eq!(event.title, "The feeder asked research to look into more", "it adds nothing to the gate");
        assert_eq!(
            feed_event("master-plan".into(), "build", &s.clusters["build"], 4).title,
            "The feeder asked for more build work"
        );
        assert!(event.detail.contains("asked for up to 8 tasks"), "{}", event.detail);
        let throttle = throttle_event("master-plan".into(), "research", "gate queue 2/2");
        assert_eq!(throttle.level, Level::Note);
        assert!(throttle.title.starts_with("Planning paused"));
        let esc = escalate_event("research", "gate_blocked", c);
        assert_eq!(esc.level, Level::Warn);
    }

    #[test]
    fn gate_saturation_does_not_suppress_research_fills() {
        let limits = empty_limits();
        // Gate saturated by two build tasks while a researcher cluster is empty with idle agents.
        let tasks = vec![
            task("T-1", 1, TaskState::Gate, "build", "build", &["src/a.rs"]),
            task("T-2", 2, TaskState::Gate, "build", "build", &["src/b.rs"]),
        ];
        let agents = idle_agents("research", "researcher", 4);
        let configured = [config("build", "builder", 2), config("research", "researcher", 4)];
        let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &[]);
        assert!(s.gate.saturated);
        let mut mem = Memory::default();
        assert!(due(&s, &limits, false, &mut mem, 0).is_empty());
        let actions = due(&s, &limits, false, &mut mem, 30 * SEC);
        assert!(
            matches!(actions.as_slice(), [Action::Fill { cluster, ask: 4, .. }] if cluster == "research"),
            "{actions:?}"
        );
    }

    #[test]
    fn a_holder_lease_narrowing_resets_unblock_backoff() {
        let limits = empty_limits();
        let agents = idle_agents("build", "builder", 2);
        let mut holder = task("T-1", 1, TaskState::Running, "build", "build", &["src/**"]);
        holder.owner = Some("builder-01".into());
        holder.data.lease_rev = 1;
        let blocked = task("T-2", 2, TaskState::Ready, "build", "build", &["src/a.rs"]);
        let mut holder_mem = agents[0].clone();
        holder_mem.state = AgentState::Tool;
        holder_mem.task_id = Some("T-1".into());
        let configured = [config("build", "builder", 2)];
        let s = snapshot_with(
            &[holder.clone(), blocked.clone()],
            &[holder_mem.clone(), agents[1].clone()],
            &configured,
            &limits,
            &HashSet::new(),
            &[],
        );
        let mut mem = Memory::default();
        due(&s, &limits, false, &mut mem, 0);
        assert!(matches!(due(&s, &limits, false, &mut mem, 30 * SEC).as_slice(), [Action::UnblockLease { .. }]));
        // Another cluster's work does not reset; the holder's lease revision changing does.
        let s_same = snapshot_with(
            &[holder.clone(), blocked.clone()],
            &[holder_mem.clone(), agents[1].clone()],
            &configured,
            &limits,
            &HashSet::new(),
            &[],
        );
        assert!(due(&s_same, &limits, false, &mut mem, 200 * SEC).is_empty());
        let mut changed = holder;
        changed.data.lease_rev = 2;
        let s_changed = snapshot_with(
            &[changed, blocked],
            &[holder_mem, agents[1].clone()],
            &configured,
            &limits,
            &HashSet::new(),
            &[],
        );
        assert!(
            due(&s_changed, &limits, false, &mut mem, 201 * SEC).is_empty(),
            "cooldown still measured from the last ask"
        );
        assert_eq!(mem.clusters["build"].cooldown_ms, 300 * SEC);
        assert!(matches!(
            due(&s_changed, &limits, false, &mut mem, 330 * SEC).as_slice(),
            [Action::UnblockLease { .. }]
        ));
    }

    #[test]
    fn gate_saturation_does_not_suppress_an_actionable_lease_unblock() {
        let limits = FlowLimits { gate_wip_limit: 2, ..empty_limits() };
        // The gate is saturated by two build tasks in another cluster while a running build
        // holder blocks the ready task in `build`.
        let gate1 = task("G-1", 1, TaskState::Gate, "build", "other", &["o/a.rs"]);
        let gate2 = task("G-2", 2, TaskState::Gate, "build", "other", &["o/b.rs"]);
        let mut holder = task("T-1", 3, TaskState::Running, "build", "build", &["src/**"]);
        holder.owner = Some("builder-01".into());
        let blocked = task("T-2", 4, TaskState::Ready, "build", "build", &["src/a.rs"]);
        let mut holder_agent = agent("builder-01", "build", "builder");
        holder_agent.state = AgentState::Tool;
        holder_agent.task_id = Some("T-1".into());
        let idle = agent("builder-02", "build", "builder");
        let configured = [config("build", "builder", 2), config("other", "builder", 2)];
        let s = snapshot_with(
            &[gate1, gate2, holder, blocked],
            &[holder_agent, idle],
            &configured,
            &limits,
            &HashSet::new(),
            &[],
        );
        assert!(s.gate.saturated);
        let mut mem = Memory::default();
        assert!(due(&s, &limits, false, &mut mem, 0).is_empty());
        let actions = due(&s, &limits, false, &mut mem, 30 * SEC);
        assert!(
            matches!(actions.as_slice(), [Action::UnblockLease { cluster, holders }] if cluster == "build" && holders == &["T-1".to_owned()]),
            "{actions:?}"
        );
    }

    #[test]
    fn gate_rows_and_gate_pressure_flow_into_the_throttle_reason() {
        let limits = FlowLimits::default();
        let rows = vec![GateRow {
            id: 1,
            run_id: 1,
            task_id: "T-1".into(),
            entered_at: 500_000,
            started_at: None,
            done_at: None,
            state: GateState::Queued,
            checks: Vec::new(),
            reason: String::new(),
            commit_sha: None,
            checks_commit_sha: None,
            checks_tree_sha: None,
        }];
        let agents = idle_agents("build", "builder", 2);
        let configured = [config("build", "builder", 2)];
        // One queued entry (queue 1/2) is not saturated by queue, but gate WIP 0; add tasks in Gate
        // so the WIP itself saturates: two build tasks in Running/Gate.
        let tasks = vec![
            task("T-2", 2, TaskState::Running, "build", "other", &["o/a.rs"]),
            task("T-3", 3, TaskState::Gate, "build", "other", &["o/b.rs"]),
            task("T-4", 4, TaskState::Gate, "build", "other", &["o/c.rs"]),
        ];
        let s = snapshot_with(&tasks, &agents, &configured, &limits, &HashSet::new(), &rows);
        // 3 build tasks running/gate/sent-back = wip limit 3 -> saturated by WIP.
        assert_eq!(s.gate.wip, 3);
        assert!(s.gate.saturated);
        let mut mem = Memory::default();
        let actions = due(&s, &limits, false, &mut mem, 1_000_000);
        assert!(
            matches!(actions.as_slice(), [Action::Throttled { reason, .. }] if reason.contains("gate WIP 3/3")),
            "{actions:?}"
        );
    }

    #[tokio::test]
    async fn paused_recovery_normalizes_requeues_and_requests_repair() {
        use crate::run::plan::{PlanKind, testkit::Kit};
        use andaime_store::{FailureClass, NewTask, TaskData, TaskState};
        let kit = Kit::new().await;
        let task = |title: &str, done_test: &str, files: &[&str]| NewTask {
            key: String::new(),
            cluster: "core".into(),
            title: title.into(),
            kind: "build".into(),
            priority: "normal".into(),
            deps: Vec::new(),
            data: TaskData {
                description: "Do it.".into(),
                done_test: done_test.into(),
                files: files.iter().map(|f| (*f).to_owned()).collect(),
                ..TaskData::default()
            },
        };
        let ids = kit
            .ctx
            .store
            .add_tasks(
                kit.ctx.run_id,
                vec![
                    task("Env task", "python -m unittest tests.test_a", &["src/a.py", "tests/test_a.py"]),
                    task("Bad packet", "python -c \"print('ok')\"", &["src/b.py"]),
                ],
            )
            .await
            .unwrap()
            .unwrap();
        kit.ctx
            .store
            .mark_task_failure(
                kit.ctx.run_id,
                &ids[0],
                "done_test_failed",
                "python: command not found",
                1,
                None,
                true,
                None,
            )
            .await
            .unwrap();
        kit.ctx
            .store
            .mark_task_failure(
                kit.ctx.run_id,
                &ids[1],
                "done_test_failed",
                "No module named pytest",
                1,
                None,
                true,
                None,
            )
            .await
            .unwrap();
        let limits = FlowLimits::default();
        let (tx, mut rx) = mpsc::channel(4);
        assert!(recover_paused(&kit.ctx, &limits, &tx).await);
        let repaired = kit.ctx.store.task(&ids[0]).await.unwrap().unwrap();
        assert_eq!(repaired.state, TaskState::Ready);
        assert_eq!(repaired.data.done_test, "python3 -m unittest tests.test_a");
        assert!(repaired.data.last_failure.is_none());
        let bad = kit.ctx.store.task(&ids[1]).await.unwrap().unwrap();
        assert_eq!(bad.state, TaskState::Paused);
        assert!(bad.data.repair_pending);
        assert_eq!(bad.data.auto_reissues, 1);
        let req = rx.try_recv().expect("a repair request was queued").request;
        assert_eq!(req.kind, PlanKind::Reissue { targets: vec![ids[1].clone()] });
        let events = kit.ctx.store.recent_events(20).await.unwrap();
        assert!(events.iter().any(|e| e.subject == ids[0] && e.title.contains("repaired automatically")), "{events:?}");
        assert!(events.iter().any(|e| e.title == format!("The feeder asked to repair {}", ids[1])), "{events:?}");
        // The repair-pending task is skipped by the next recovery scan.
        assert!(recover_paused(&kit.ctx, &limits, &tx).await);
        assert!(rx.try_recv().is_err(), "no duplicate repair request for a pending task");
        assert_eq!(
            kit.ctx.store.task(&ids[1]).await.unwrap().unwrap().data.last_failure.as_ref().map(|f| f.class),
            Some(FailureClass::Environment)
        );
    }
}
