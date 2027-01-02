//! The numbers a run's health is judged by.

use super::pressure::ProviderPressure;
use super::thresholds::{GATE_STANDSTILL_GROUPS, GATE_STANDSTILL_MS, GATE_STANDSTILL_TESTS};
use crate::hub::LiveWorker;
use crate::run::RunSettings;
use crate::run::first::urgent;
use crate::run::flow::{FlowLimits, gate_bound};
use crate::run::seats::Seats;
use andaime_proto::Load;
use andaime_store::{AgentRow, AgentState, TaskRow, TaskState};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};

/// The merge gate's queue, attempts and rates, from durable rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GateStats {
    pub queued: u32,
    pub checking: u32,
    pub active_attempts: u32,
    /// Configured gate parallelism.
    pub cap: u32,
    /// Effective gate concurrency: `min(cap, eligible workers x per_worker)`, 0 when not computed
    /// (old inputs).
    pub cap_effective: u32,
    /// How many ready attempts may land together (`gate_batch_size`); above 1, batching is on.
    pub batch: u32,
    /// How many attempts one worker may check at once (`gate_per_worker`).
    pub per_worker: u32,
    pub oldest_wait_ms: i64,
    pub merged_today: u32,
    pub sent_back_today: u32,
    pub merges_15m: u32,
    pub send_backs_15m: u32,
    pub holds_15m: u32,
    pub supersedes_15m: u32,
    pub merges_30m: u32,
    /// Open gate work with no active attempt past the stall threshold.
    pub stalled: bool,
}

impl GateStats {
    /// The effective cap: `cap_effective` when known, else the configured `cap`.
    #[must_use]
    pub fn effective_cap(&self) -> u32 {
        if self.cap_effective == 0 { self.cap } else { self.cap_effective }
    }
}

/// The gate's settings its health is judged by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateSetup {
    /// `gate_parallelism`.
    pub parallelism: u32,
    /// `gate_batch_size`.
    pub batch: u32,
    /// `gate_per_worker`.
    pub per_worker: u32,
    /// When the gate takes no new build work.
    pub limits: FlowLimits,
}

impl GateSetup {
    /// The gate settings of `settings`.
    #[must_use]
    pub fn of(settings: &RunSettings) -> Self {
        Self {
            parallelism: settings.gate_parallelism,
            batch: settings.gate_batch_size,
            per_worker: settings.gate_per_worker,
            limits: FlowLimits::for_settings(settings),
        }
    }
}

/// Worker agents by state, excluding the controller's own control agents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AgentStats {
    pub total: u32,
    pub idle: u32,
    pub stopped: u32,
    pub thinking: u32,
    pub tool: u32,
    pub queued: u32,
    pub paused: u32,
    pub stale_working: u32,
    pub idle_with_task: u32,
    pub orphaned_running: u32,
    /// Worker agents stored working with no task: a ghost session left behind by a race.
    pub ghost_working: u32,
}

impl AgentStats {
    /// Agents a model is answering, on a tool or queued for one.
    #[must_use]
    pub fn working(&self) -> u32 {
        self.thinking.saturating_add(self.tool).saturating_add(self.queued)
    }
}

/// Open task counts by state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WorkStats {
    pub open_tasks: u32,
    pub ready: u32,
    pub running: u32,
    pub gate: u32,
    pub sent_back: u32,
    pub paused: u32,
    pub waiting: u32,
}

/// How long a worker's disk has to be short of room before the owner hears of it. Large checks make it so for a
/// minute or two and give the room back; old checkouts are cleared away within this time.
const STAYS_SHORT_SECS: u64 = 20 * 60;

/// Workers able to host the merge gate right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkerCapacity {
    pub eligible: u32,
    pub slots_free: u64,
    /// Those whose disk stays nearly full, with what is free on it.
    pub short_of_disk: Vec<String>,
}

impl WorkerCapacity {
    /// What `live` offers a run's merge gate that leaves the workers in `exclude` alone, with
    /// `sandboxed` when the gate's checks run in sandboxes: only workers that can host the gate
    /// count as eligible and contribute free slots.
    #[must_use]
    pub fn of(live: &[LiveWorker], exclude: &[String], sandboxed: bool) -> Self {
        let at_work =
            || live.iter().filter(|w| !exclude.contains(&w.id) && crate::run::gate::gate_capable(w, sandboxed));
        let short = live.iter().filter(|w| w.short_of_disk() && w.short_secs >= STAYS_SHORT_SECS);
        Self {
            eligible: u32::try_from(at_work().count()).unwrap_or(u32::MAX),
            slots_free: at_work().map(|w| u64::from(w.capabilities.slots.saturating_sub(w.load.running))).sum(),
            short_of_disk: short
                .map(|w| {
                    let why = if w.load.short_of_disk() {
                        room_left(&w.load)
                    } else {
                        "last write failed, disk full".to_owned()
                    };
                    format!("{}: {why}", w.name)
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{STAYS_SHORT_SECS, WorkerCapacity};
    use crate::hub::LiveWorker;
    use andaime_proto::{Capabilities, Load, SandboxCaps};

    #[allow(clippy::too_many_arguments)]
    fn worker(
        id: &str,
        draining: bool,
        tools: &[&str],
        gate: bool,
        ready: bool,
        slots: u32,
        running: u32,
    ) -> LiveWorker {
        LiveWorker {
            id: id.into(),
            name: id.into(),
            address: "127.0.0.1:9".into(),
            connected_secs: 0,
            last_heartbeat_secs: 0,
            draining,
            capabilities: Capabilities {
                tools: tools.iter().map(|t| (*t).to_owned()).collect(),
                sandbox: SandboxCaps { gate, ready, ..SandboxCaps::default() },
                slots,
                ..Capabilities::default()
            },
            load: Load { running, ..Load::default() },
            disk_low: false,
            short_secs: 0,
        }
    }

    #[test]
    fn worker_capacity_counts_only_workers_that_can_host_the_gate() {
        let live = vec![
            worker("w-01", false, &["repo"], true, true, 4, 1),
            worker("w-02", false, &["shell"], true, true, 4, 0),
            worker("w-03", false, &["repo"], true, false, 2, 0),
            worker("w-04", true, &["repo"], true, true, 4, 0),
            worker("w-05", false, &["repo"], true, true, 4, 0),
        ];
        let exclude = vec!["w-05".to_owned()];
        let sandboxed = WorkerCapacity::of(&live, &exclude, true);
        assert_eq!((sandboxed.eligible, sandboxed.slots_free), (1, 3));
        let open = WorkerCapacity::of(&live, &exclude, false);
        assert_eq!((open.eligible, open.slots_free), (2, 5));
    }

    #[test]
    fn worker_capacity_does_not_count_a_full_worker_as_eligible() {
        let healthy = worker("w-01", false, &["repo"], true, true, 4, 1);
        let mut full = worker("w-02", false, &["repo"], true, true, 4, 0);
        full.load = Load { disk_free_mb: 1024, disk_total_mb: 200 * 1024, ..Load::default() };
        let capacity = WorkerCapacity::of(&[healthy, full.clone()], &[], false);
        assert_eq!((capacity.eligible, capacity.slots_free), (1, 3), "the full worker takes no gate work");
        assert_eq!(capacity.short_of_disk, [""; 0], "it may have room again in a minute");
        full.short_secs = STAYS_SHORT_SECS;
        let capacity = WorkerCapacity::of(&[full], &[], false);
        assert_eq!(capacity.short_of_disk, ["w-02: 1 GB free"]);
    }
}

/// What is left on a disk that is nearly full, of what it runs out of.
pub(super) fn room_left(load: &Load) -> String {
    let space = load.disk_free_mb / 1024;
    if load.short_of_files() {
        return format!("room for only {} thousand more files, with {space} GB free", load.disk_free_files / 1000);
    }
    format!("{space} GB free")
}

/// Ready tasks and the agents beside them that have nothing to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassedOver {
    pub tasks: u32,
    pub agents: u32,
    /// How long the oldest of the tasks was not touched.
    pub oldest_ms: i64,
}

impl PassedOver {
    /// An agent takes the tasks of its own cluster, so those that wait in another one are not its to take. And while
    /// the gate is `full`, nothing that has to go through it is begun, unless it is urgent. Seen live: the panel warned
    /// of 12 idle agents beside 10 ready tasks, for hours, where 61 finished pieces waited to land.
    pub(super) fn of(tasks: &[TaskRow], agents: &[&AgentRow], full: bool, now: i64) -> Self {
        let mut free: HashMap<&str, u32> = HashMap::new();
        for a in agents.iter().filter(|a| a.state == AgentState::Idle && a.task_id.is_none()) {
            *free.entry(a.cluster.as_str()).or_default() += 1;
        }
        let may = |t: &TaskRow| !full || !gate_bound(t) || urgent(t);
        let waits =
            || tasks.iter().filter(|t| t.state == TaskState::Ready && may(t) && free.contains_key(t.cluster.as_str()));
        let clusters: HashSet<&str> = waits().map(|t| t.cluster.as_str()).collect();
        Self {
            tasks: u32::try_from(waits().count()).unwrap_or(u32::MAX),
            agents: clusters.iter().filter_map(|c| free.get(c)).fold(0u32, |n, free| n.saturating_add(*free)),
            oldest_ms: waits().map(|t| now.saturating_sub(t.updated_at)).max().unwrap_or(0).max(0),
        }
    }
}

/// What the gate's groups failed on since anything landed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Standstill {
    /// For how long nothing landed.
    pub ms: i64,
    pub groups: u32,
    /// The tests that more than one of them failed on, most of them first, as a report names them.
    pub tests: Vec<(String, u32)>,
}

impl Standstill {
    /// From when something last landed, and when and why groups failed since.
    pub(super) fn of(landed: Option<i64>, failed: &[(i64, String)], now: i64) -> Option<Self> {
        let since = landed.or_else(|| failed.iter().map(|(at, _)| *at).min())?;
        let ms = now.saturating_sub(since);
        if ms < GATE_STANDSTILL_MS || failed.len() < GATE_STANDSTILL_GROUPS {
            return None;
        }
        let mut named: BTreeMap<String, (String, u32)> = BTreeMap::new();
        for (name, line) in failed.iter().flat_map(|(_, why)| crate::run::gate::reported(why)) {
            let (known, times) = named.entry(name).or_insert_with(|| (line.clone(), 0));
            *times = times.saturating_add(1);
            if known.contains('#') {
                *known = line;
            }
        }
        let mut tests: Vec<(String, u32)> = named.into_values().filter(|(_, times)| *times > 1).collect();
        tests.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        tests.truncate(GATE_STANDSTILL_TESTS);
        Some(Self { ms, groups: u32::try_from(failed.len()).unwrap_or(u32::MAX), tests })
    }

    /// `12 of them on "FAIL: tests/a.py (exit 1)"` for each test.
    pub(super) fn named(&self) -> String {
        let each: Vec<String> = self.tests.iter().map(|(test, n)| format!("{n} of them on \"{test}\"")).collect();
        if each.is_empty() { "each on something else".into() } else { each.join(", ") }
    }
}

/// Facts and counts the pure [`assess`] reads.
#[derive(Clone, Debug, Default)]
pub struct HealthInputs {
    pub now: i64,
    pub paused: bool,
    pub done: bool,
    /// Outcomes steer the run: they ask for the work, and `idle` says when agents without any are a fault.
    pub steered: bool,
    /// Too many agents are free for too long though there is something to do: who works, why not more,
    /// and since when.
    pub idle: Option<(Seats, i64)>,
    pub gate: GateStats,
    /// When the oldest open gate entry entered the gate.
    pub gate_oldest_at: Option<i64>,
    /// The gate takes no new build work now.
    pub gate_full: bool,
    /// Oldest `checking` gate entry with no active attempt: `(task, waited ms)`.
    pub stuck_checking: Option<(String, i64)>,
    /// The task with the most send-backs, holds or supersedes in the window: `(task, count)`.
    pub task_loop: Option<(String, u32)>,
    /// Groups are checked, and none lands.
    pub standstill: Option<Standstill>,
    pub agents: AgentStats,
    pub work: WorkStats,
    /// The tasks that an agent without one could take and does not, by its cluster.
    pub passed_over: PassedOver,
    /// Those of the idle agents that came on top of the team, for a burst of work or by the owner's hand:
    /// they are there for more work, and it is no fault that there is none.
    pub spare: u32,
    pub stale_oldest_at: Option<i64>,
    pub idle_with_task_sample: Vec<String>,
    pub stale_sample: Vec<String>,
    pub orphaned_sample: Vec<String>,
    pub ghost_sample: Vec<String>,
    pub last_task_change_ms: i64,
    pub feeder_asks_15m: u32,
    pub exec_failures_15m: u32,
    /// All tool calls of the window, those that failed included.
    pub execs_15m: u32,
    /// Bad turns of every agent in the 15-minute window: total, Lazy and Truncated.
    pub bad_turns_15m: u32,
    pub lazy_turns_15m: u32,
    pub truncated_turns_15m: u32,
    pub workers: WorkerCapacity,
    pub provider: ProviderPressure,
}
