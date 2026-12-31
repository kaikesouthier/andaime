//! Which worker takes an agent: one that may, that can, and that has the most room.

use super::at_work;
use crate::run::RunEvent;
use crate::run::gate::{crowded, strained};
use crate::run::supervisor::{REASONS_SHOWN, Supervisor, SupervisorError, WAITING};
use crate::sandbox::fit;
use andaime_proto::SandboxCaps;
use andaime_store::{AgentRow, AgentState, AgentsOn, Level, NewEvent, StoreError};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{MutexGuard, PoisonError};

impl Supervisor {
    /// The online workers agents may work on (not excluded), with their sandbox capabilities.
    pub(super) fn workers(&self) -> Vec<(String, SandboxCaps)> {
        let exclude = &self.inner.ctx.settings.exclude_workers;
        self.inner.link.sandbox_caps().into_iter().filter(|(w, _)| !exclude.contains(w)).collect()
    }

    /// What the hub knows of each connected worker.
    pub(super) fn hub_workers(&self) -> HashMap<String, HubWorker> {
        let live = self.inner.ctx.hub.live_workers().into_iter();
        live.map(|w| {
            let knows = HubWorker {
                running: w.load.running,
                slots: w.capabilities.slots,
                cpus: w.capabilities.cpus,
                memory_mb: w.capabilities.memory_mb,
                memory_used_mb: w.load.memory_used_mb,
                load_avg_1m: w.load.load_avg_1m,
                build: w.capabilities.build.build,
                short_of_disk: w.short_of_disk(),
            };
            (w.id, knows)
        })
        .collect()
    }

    /// What each of `workers` has to do now: `agents` are those of this run, `others` counts those
    /// of the other runs.
    pub(super) async fn loads<'w>(
        &self,
        workers: &'w [(String, SandboxCaps)],
        hub: &HashMap<String, HubWorker>,
        others: &BTreeMap<String, AgentsOn>,
        agents: &[AgentRow],
    ) -> Result<HashMap<&'w str, WorkerLoad>, StoreError> {
        let open_calls = self.inner.ctx.store.open_exec_counts().await?;
        let mut load: HashMap<&str, WorkerLoad> = HashMap::new();
        for (w, _) in workers {
            let mut has = WorkerLoad { agents: others.get(w).map_or(0, |on| on.agents), ..WorkerLoad::default() };
            if let Some(h) = hub.get(w) {
                let open = open_calls.get(w).copied().unwrap_or_default();
                has = WorkerLoad {
                    calls: h.running.max(open),
                    slots: h.slots,
                    cpus: h.cpus,
                    memory_mb: h.memory_mb,
                    memory_used_mb: h.memory_used_mb,
                    load_avg_1m: h.load_avg_1m,
                    short_of_disk: h.short_of_disk,
                    ..has
                };
            }
            load.insert(w.as_str(), has);
        }
        for a in agents {
            if let Some(n) = a.worker_id.as_deref().and_then(|w| load.get_mut(w)) {
                n.agents = n.agents.saturating_add(1);
            }
        }
        Ok(load)
    }

    /// Where `agent` goes on when it leaves its worker: the best of `workers`, if one can take it.
    pub(super) fn target<'w>(
        &self,
        agent: &AgentRow,
        workers: &'w [(String, SandboxCaps)],
        hub: &HashMap<String, HubWorker>,
        working: &HashMap<String, u32>,
        load: &HashMap<&'w str, WorkerLoad>,
    ) -> Option<&'w str> {
        let mut fitting = self.fitting(agent, workers).unwrap_or_default();
        // Never onto a worker whose disk is nearly full: it waits for one with room.
        fitting.retain(|w| !hub.get(*w).is_some_and(|h| h.short_of_disk));
        if fitting.is_empty() {
            return None;
        }
        // On one that is about to be updated as well it would have to move again.
        let leaves = |w: &str| self.inner.ctx.hub.leaves(w);
        if fitting.iter().any(|w| !leaves(w)) {
            fitting.retain(|w| !leaves(w));
        }
        if agent.task_id.is_none() {
            return best_worker(&fitting, load);
        }
        best_worker(&on_newest(&fitting, hub, working, load), &at_work(load, working))
    }

    /// Whether the project's settings leave `worker` to it.
    pub(crate) fn may_use(&self, worker: &str) -> bool {
        !self.inner.ctx.settings.exclude_workers.iter().any(|w| w == worker)
    }

    /// The online workers that can take its agents and its merge checks now.
    pub(crate) fn places(&self) -> Vec<String> {
        let sandboxed = self.inner.ctx.settings.sandbox.is_some();
        self.workers().into_iter().filter(|(_, caps)| caps.ready || !sandboxed).map(|(w, _)| w).collect()
    }

    /// The workers of `workers` that can take `agent`: all of them with sandboxes off, else
    /// those that can run its sandbox. `Err` says why none can, for the owner.
    pub(super) fn fitting<'w>(
        &self,
        agent: &AgentRow,
        workers: &'w [(String, SandboxCaps)],
    ) -> Result<Vec<&'w str>, String> {
        let sandbox = match self.inner.ctx.settings.agent_sandbox(&agent.id, &agent.cluster) {
            Ok(None) => return Ok(workers.iter().map(|(w, _)| w.as_str()).collect()),
            Ok(Some(sandbox)) => sandbox,
            Err(e) => return Err(format!("it can have no sandbox: {e}")),
        };
        let mut why = Vec::new();
        let mut fitting = Vec::new();
        for (w, caps) in workers {
            match fit(caps, &sandbox) {
                Ok(()) => fitting.push(w.as_str()),
                Err(e) => why.push(format!("{w}: {e}")),
            }
        }
        if fitting.is_empty() {
            return Err(unplaceable_reason(&why));
        }
        Ok(fitting)
    }

    /// Whether `agent` may be given a task where it is: on one of `workers` that can run its
    /// sandbox. The dispatcher asks, so a worker that stopped running sandboxes gets no work.
    #[must_use]
    pub fn may_work(&self, agent: &AgentRow, workers: &[(String, SandboxCaps)]) -> bool {
        agent.worker_id.as_deref().is_some_and(|w| self.fitting(agent, workers).is_ok_and(|f| f.contains(&w)))
    }

    /// Whether some online worker agents may work on can take `agent` as a member of `cluster`:
    /// any online worker with sandboxes off, else one that can run the cluster's sandbox.
    pub(crate) fn cluster_fits(&self, agent: &str, cluster: &str) -> bool {
        let workers = self.workers();
        if workers.is_empty() {
            return false;
        }
        match self.inner.ctx.settings.agent_sandbox(agent, cluster) {
            Ok(None) => true,
            Ok(Some(sandbox)) => workers.iter().any(|(_, caps)| fit(caps, &sandbox).is_ok()),
            Err(_) => false,
        }
    }

    /// Whether `worker` can run `agent`'s sandbox for `cluster` (any worker fits with sandboxes
    /// off; an offline worker does not fit a sandboxed agent here).
    pub(super) fn worker_fits(&self, agent: &str, cluster: &str, worker: &str) -> bool {
        match self.inner.ctx.settings.agent_sandbox(agent, cluster) {
            Ok(None) => true,
            Ok(Some(sandbox)) => self
                .inner
                .link
                .sandbox_caps()
                .into_iter()
                .find(|(w, _)| w == worker)
                .is_some_and(|(_, caps)| fit(&caps, &sandbox).is_ok()),
            Err(_) => false,
        }
    }

    /// Reports an agent no online worker can take: off its worker, what it does says why, and
    /// one event until it is placed again.
    pub(super) async fn unplaceable(&self, agent: &AgentRow, why: &str) -> Result<(), SupervisorError> {
        let ctx = &self.inner.ctx;
        let unplaced = ctx.store.unplace_agent(&agent.id).await?;
        if unplaced {
            self.remove_sandbox(agent).await;
        }
        let doing: String = format!("{WAITING}: {why}").chars().take(300).collect();
        let changed = agent.doing != doing;
        if changed {
            ctx.store.set_agent_activity(&agent.id, AgentState::Idle, &doing).await?;
        }
        let first = self.unplaced().insert(agent.id.clone());
        if first {
            tracing::warn!(agent = %agent.id, reason = %why, "no online worker can run the agent's sandbox");
            let event = NewEvent {
                level: Level::Warn,
                kind: "agent",
                subject: agent.id.clone(),
                title: format!("No worker can take {}", agent.id),
                detail: format!("It waits, and runs nothing without its sandbox: {why}"),
                link: "agents",
            };
            if let Err(e) = ctx.store.add_event(event).await {
                tracing::warn!(agent = %agent.id, error = %e, "could not record an event");
            }
        }
        if unplaced || changed {
            ctx.emit(RunEvent::Agent { id: agent.id.clone() });
        }
        Ok(())
    }

    /// An agent that has a worker that can take it: it no longer waits for one.
    pub(super) async fn placed(&self, agent: &AgentRow) -> Result<(), SupervisorError> {
        let was = self.unplaced().remove(&agent.id);
        if was || agent.doing.starts_with(WAITING) {
            self.inner.ctx.store.set_agent_activity(&agent.id, AgentState::Idle, "").await?;
            self.inner.ctx.emit(RunEvent::Agent { id: agent.id.clone() });
        }
        Ok(())
    }

    fn unplaced(&self) -> MutexGuard<'_, HashSet<String>> {
        self.inner.unplaced.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The hub's heartbeat and capability facts about one worker, for placement.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct HubWorker {
    /// Calls the worker reports running.
    pub(super) running: u32,
    pub(super) slots: u32,
    pub(super) cpus: u32,
    pub(super) memory_mb: u64,
    /// Memory in use at its last heartbeat; 0 when unknown.
    pub(super) memory_used_mb: u64,
    /// Its one-minute load average at its last heartbeat; 0 when unknown.
    pub(super) load_avg_1m: f32,
    /// The build of the version it runs.
    build: u64,
    /// Its disk is nearly full (or a recent write found it full).
    pub(super) short_of_disk: bool,
}

/// Whether a worker reports more than three quarters of its memory in use, or a load above twice
/// its processors: the gate's [`crowded`] and [`strained`] thresholds. Unknown readings (no total
/// memory or no processors) are no pressure.
fn is_pressured(memory_used_mb: u64, memory_mb: u64, load_avg_1m: f32, cpus: u32) -> bool {
    crowded(memory_used_mb, memory_mb) || strained(load_avg_1m, cpus)
}

/// How many calls a worker can run at once.
pub(crate) fn calls_at_once(worker: &andaime_proto::Capabilities) -> u32 {
    WorkerLoad { slots: worker.slots, cpus: worker.cpus, ..WorkerLoad::default() }.capacity()
}

/// One online worker's load and capacity, as placement compares it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct WorkerLoad {
    /// Agents assigned to the worker now, task-pinned ones included.
    pub(super) agents: u32,
    /// Calls open on the worker (active and queued).
    pub(super) calls: u32,
    pub(super) slots: u32,
    pub(super) cpus: u32,
    pub(super) memory_mb: u64,
    /// Memory in use at its last heartbeat; 0 when unknown.
    pub(super) memory_used_mb: u64,
    /// Its one-minute load average at its last heartbeat; 0 when unknown.
    pub(super) load_avg_1m: f32,
    /// Its disk is nearly full.
    pub(super) short_of_disk: bool,
}

impl WorkerLoad {
    /// How many agents and calls the worker can carry at once: configured slots, else cores,
    /// else 1 (no hub data, where ranking reduces to the agent count).
    pub(super) fn capacity(self) -> u32 {
        if self.slots > 0 {
            self.slots
        } else if self.cpus > 0 {
            self.cpus
        } else {
            1
        }
    }

    /// Whether its memory is nearly full or what runs there outruns its processors. Unknown
    /// readings are no pressure.
    pub(super) fn pressured(self) -> bool {
        is_pressured(self.memory_used_mb, self.memory_mb, self.load_avg_1m, self.cpus)
    }

    /// Lower is a better target. One with room on its disk and no pressure from memory or load
    /// leads, then slot pressure; ties favour fewer assigned agents, fewer calls, then more
    /// configured capacity (capacity, cores, memory).
    fn rank(self) -> Rank {
        const SCALE: u128 = 1_000_000;
        let work = u128::from(self.agents.saturating_add(self.calls));
        Rank {
            short_of_disk: self.short_of_disk,
            pressured: self.pressured(),
            pressure: work * SCALE / u128::from(self.capacity()),
            agents: self.agents,
            calls: self.calls,
            capacity: Reverse(self.capacity()),
            cpus: Reverse(self.cpus),
            memory_mb: Reverse(self.memory_mb),
        }
    }
}

/// How placement orders workers: lower is a better target.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    short_of_disk: bool,
    pressured: bool,
    pressure: u128,
    agents: u32,
    calls: u32,
    capacity: Reverse<u32>,
    cpus: Reverse<u32>,
    memory_mb: Reverse<u64>,
}

/// Of `fitting`, the workers that run the newest version and have room for one more agent at work;
/// all of them if none has. While a fleet is updated the others are still to be emptied: an agent
/// sent there would lose its installed packages twice within minutes.
fn on_newest<'a>(
    fitting: &[&'a str],
    hub: &HashMap<String, HubWorker>,
    working: &HashMap<String, u32>,
    load: &HashMap<&str, WorkerLoad>,
) -> Vec<&'a str> {
    let build = |w: &str| hub.get(w).map_or(0, |h| h.build);
    let newest = fitting.iter().map(|w| build(w)).max().unwrap_or_default();
    let has_room =
        |w: &str| working.get(w).copied().unwrap_or_default() < load.get(w).copied().unwrap_or_default().capacity();
    let best: Vec<&str> = fitting.iter().copied().filter(|w| build(w) == newest && has_room(w)).collect();
    if best.is_empty() { fitting.to_vec() } else { best }
}

/// The fitting worker with the best rank; ties keep the first in worker order.
pub(super) fn best_worker<'a>(fitting: &[&'a str], load: &HashMap<&str, WorkerLoad>) -> Option<&'a str> {
    fitting.iter().copied().min_by_key(|w| load.get(w).copied().unwrap_or_default().rank())
}

/// Whether moving one agent from `here` to `target` is worthwhile: `target` must rank better even
/// with the agent on it. A lead of one agent is no reason to move: the two would only trade
/// places, and the next pass would move an agent back, for ever. The calls that run now count for
/// nothing: they are over in seconds, and a move costs the agent its container and what it installed.
pub(super) fn better_worker(here: &str, target: &str, load: &HashMap<&str, WorkerLoad>) -> bool {
    let at = |w: &str| WorkerLoad { calls: 0, ..load.get(w).copied().unwrap_or_default() };
    let mut joined = at(target);
    joined.agents = joined.agents.saturating_add(1);
    joined.rank() < at(here).rank()
}

/// Why no worker can take an agent: the first workers' reasons, and how many more.
fn unplaceable_reason(why: &[String]) -> String {
    let mut text = why.iter().take(REASONS_SHOWN).cloned().collect::<Vec<_>>().join("; ");
    if why.len() > REASONS_SHOWN {
        let _ = write!(text, "; and {} more", why.len() - REASONS_SHOWN);
    }
    text
}

#[cfg(test)]
#[path = "choose_tests.rs"]
mod tests;
