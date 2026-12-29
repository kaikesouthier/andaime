//! The parts of an Overview that show one thing each: its heading, its clusters, its tests, its workers.

use super::{MAX_CLUSTER_TASKS, Moment};
use crate::config::ClusterConfig;
use crate::hub::LiveWorker;
use crate::overview::{
    Chart, Cluster, ControllerInfo, Gate, HOUR_MS, Mesh, MeshAgent, Project, RunHealth, Tests, Workers,
};
use crate::overview::{hours, memory_gb};
use crate::run::plan::CONTROL_CLUSTER;
use andaime_store::{AgentRow, AgentState};

/// The worker id the controller's own agents show; not a cluster worker.
const CONTROL_WORKER: &str = "control";

impl Moment<'_> {
    pub(super) fn heading(&self) -> Project {
        let (of, run, run_no) = (&self.project.project, &self.run, self.run_no);
        let subtitle = if of.description.is_empty() {
            format!("{} · run {run_no}", of.name)
        } else {
            format!("{} · {} · run {run_no}", of.name, of.description)
        };
        Project {
            name: of.name.clone(),
            subtitle,
            chip: format!("{} · run {run_no}", of.name),
            run: run_no,
            paused: run.paused,
            started_at: run.started_at,
            done_at: run.done_at,
            done_commit: run.done_commit.clone(),
            done_summary: run.done_summary.clone(),
        }
    }

    pub(super) fn tests(&self) -> Tests {
        let Some(last) = self.samples.last() else { return Tests::default() };
        let hour_ago = self.samples.iter().rev().find(|s| self.now - s.at >= HOUR_MS);
        Tests {
            passing: last.passing,
            defined: last.defined,
            last_hour: i64::from(last.passing) - i64::from(hour_ago.map_or(0, |h| h.passing)),
        }
    }

    pub(super) fn chart(&self, elapsed_ms: i64) -> Chart {
        Chart {
            defined: self.samples.last().map_or(0, |s| s.defined),
            hours: hours(elapsed_ms).max(1.0),
            points: self.samples.iter().map(|s| (hours(s.at - self.run.started_at), s.passing)).collect(),
            bands: Vec::new(),
        }
    }

    pub(super) fn workers(&self) -> Workers {
        let at_work = self.live.iter().filter(|w| !w.draining);
        Workers {
            online: self.live.len(),
            enrolled: self.enrolled,
            draining: self.live.iter().filter(|w| w.draining).count(),
            slots_free: at_work.map(|w| u64::from(w.capabilities.slots.saturating_sub(w.load.running))).sum(),
        }
    }

    pub(super) fn clusters(&self) -> Vec<Cluster> {
        self.project.clusters.iter().map(|c| self.cluster(c)).collect()
    }

    fn cluster(&self, c: &ClusterConfig) -> Cluster {
        let a = self.by_cluster.get(&c.id).copied().unwrap_or_default();
        // What the cluster is working on: its open tasks, in plan order, bounded.
        let tasks = self.open_tasks.iter().filter(|t| t.cluster == c.id).take(MAX_CLUSTER_TASKS);
        Cluster {
            id: c.id.clone(),
            name: c.name.clone(),
            master: c.master.index(),
            master_label: c.master.label(),
            n: a.total,
            t: a.thinking,
            w: a.tools,
            q: a.queued,
            p: a.paused,
            profile: c.network_profile.clone(),
            workers: self.workers_of(&c.id),
            playbook: if c.playbook.is_empty() { "none yet".to_owned() } else { c.playbook.clone() },
            tasks: tasks.map(|t| t.title.clone()).collect(),
        }
    }

    /// A cluster card names the workers its agents run on, not every worker that is online.
    fn workers_of(&self, cluster: &str) -> String {
        let agents = self.agents.iter().filter(|a| a.cluster == cluster);
        let mut ids: Vec<&str> =
            agents.filter_map(|a| a.worker_id.as_deref()).filter(|w| *w != CONTROL_WORKER).collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() { "none online".to_owned() } else { ids.join(", ") }
    }
}

pub(super) fn mesh(agents: Vec<AgentRow>, live: &[LiveWorker]) -> Mesh {
    let agents = agents.into_iter().filter(|a| a.cluster != CONTROL_CLUSTER);
    Mesh { agents: agents.map(mesh_agent).collect(), workers: live.iter().map(|w| w.id.clone()).collect() }
}

fn mesh_agent(a: AgentRow) -> MeshAgent {
    let halted = matches!(a.state, AgentState::Paused | AgentState::Stopped);
    MeshAgent {
        reason: if halted { a.paused_reason } else { String::new() },
        id: a.id,
        cluster_id: a.cluster,
        state: a.state,
        worker: a.worker_id,
        task: a.task_id,
    }
}

pub(super) fn gate(health: &RunHealth) -> Gate {
    let gate = &health.gate;
    Gate {
        waiting: gate.queued.saturating_add(gate.checking),
        merged: gate.merged_today,
        sent_back: gate.sent_back_today,
    }
}

pub(super) fn controller(health: &RunHealth, signed_in: &'static str) -> ControllerInfo {
    ControllerInfo {
        healthy: health.healthy(),
        cores: std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
        mem_gb: memory_gb(),
        db: "SQLite",
        version: env!("CARGO_PKG_VERSION"),
        signed_in,
    }
}
