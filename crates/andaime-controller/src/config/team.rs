//! The clusters of a project, and how many agents a new one gets.

use super::gate::{CheckSection, GateSection};
use super::project::ProjectSection;
use super::{ConfigError, invalid, is_id};
use crate::sandbox::NetProfile;
use andaime_agent::Role;
use andaime_store::LeasePolicy;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

/// The five fixed command slots around the overseer at the center of the mesh.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Master {
    Plan,
    Research,
    Build,
    Audit,
    Dispatch,
}

impl Master {
    pub const ALL: [Self; 5] = [Self::Plan, Self::Research, Self::Build, Self::Audit, Self::Dispatch];

    /// Its position on the mesh, 0 to 4.
    #[must_use]
    pub fn index(self) -> usize {
        match self {
            Self::Plan => 0,
            Self::Research => 1,
            Self::Build => 2,
            Self::Audit => 3,
            Self::Dispatch => 4,
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Plan => "Plan",
            Self::Research => "Research",
            Self::Build => "Build",
            Self::Audit => "Audit",
            Self::Dispatch => "Dispatch",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClusterConfig {
    pub id: String,
    /// Shown on the mesh; the id if empty.
    pub name: String,
    pub master: Master,
    /// The network profile its agents use.
    pub network_profile: String,
    /// A playbook file, relative to the configuration's folder; empty for the built-in one.
    pub playbook: String,
    /// `builder`, `researcher` or `auditor`. Unset: from `master` (research gives researchers,
    /// audit gives auditors, the rest builders). Always set after validation.
    pub role: Option<Role>,
    /// How many agents the cluster runs. 0: shown on the mesh, no agents.
    pub agents: u32,
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            master: Master::Build,
            network_profile: "direct".into(),
            playbook: String::new(),
            role: None,
            agents: 0,
        }
    }
}

impl ClusterConfig {
    /// Its agents' role: `role`, else the one its master implies.
    #[must_use]
    pub fn role(&self) -> Role {
        self.role.unwrap_or(match self.master {
            Master::Research => Role::Researcher,
            Master::Audit => Role::Auditor,
            Master::Plan | Master::Build | Master::Dispatch => Role::Builder,
        })
    }

    /// Fills in what cluster `i` leaves out, and checks what it says. `seen`: the ids of those before it.
    pub(super) fn settle(&mut self, i: usize, seen: &mut HashSet<String>) -> Result<(), ConfigError> {
        if !is_id(&self.id) {
            return Err(invalid(format!("clusters[{i}].id"), "use 1 to 32 lowercase letters, digits and -"));
        }
        if !seen.insert(self.id.clone()) {
            return Err(invalid(format!("clusters[{i}].id"), format!("`{}` is used twice", self.id)));
        }
        if self.name.is_empty() {
            self.name.clone_from(&self.id);
        }
        let role = self.role();
        if !matches!(role, Role::Builder | Role::Researcher | Role::Auditor) {
            return Err(invalid(format!("clusters[{i}].role"), "must be builder, researcher or auditor"));
        }
        self.role = Some(role);
        if self.agents > MAX_CLUSTER_AGENTS {
            return Err(invalid(format!("clusters[{i}].agents"), format!("at most {MAX_CLUSTER_AGENTS}")));
        }
        Ok(())
    }

    /// Whether the network of cluster `i` is one of `profiles`.
    pub(super) fn known_network(&self, i: usize, profiles: &BTreeMap<String, NetProfile>) -> Result<(), ConfigError> {
        let network = &self.network_profile;
        if profiles.contains_key(network) {
            return Ok(());
        }
        let names: Vec<&str> = profiles.keys().map(String::as_str).collect();
        Err(invalid(
            format!("clusters[{i}].network_profile"),
            format!(
                "`{network}` is not a network profile: define [network.profiles.{network}], or use one of {}",
                names.join(", ")
            ),
        ))
    }
}

/// The most agents one cluster may run.
pub const MAX_CLUSTER_AGENTS: u32 = 256;
/// The most tasks the merge gate may check at once, on all workers together and on one.
pub const MAX_GATE_PARALLELISM: u32 = 64;
pub const MAX_GATE_PER_WORKER: u32 = 16;
/// How many agents a new project gets when nobody says how many.
pub const PROJECT_AGENTS: u32 = 30;
/// The fewest and the most a new project may be given: one of each role, and one full cluster.
pub const MIN_PROJECT_AGENTS: u32 = 2;
pub const MAX_PROJECT_AGENTS: u32 = MAX_CLUSTER_AGENTS;
/// So many agents of a new project find things out, and as many plan: all of them at once, from the start.
pub const WAVE_AGENTS: u32 = 10;
/// A new project may grow to so many agents while there is work for them.
pub const PROJECT_GROWS_TO: u32 = 128;
/// The most documents a new project's first wave writes, unless the owner says otherwise, and the most
/// that can be said.
pub const WAVE_TASKS: u32 = 60;
pub const MAX_WAVE_TASKS: u32 = 1000;
/// A project with fewer agents than this has exactly those: no first wave, and nobody comes on top.
pub const SMALL_PROJECT: u32 = 2 * WAVE_AGENTS;
/// The fewest builders of a project that is not small.
const FEWEST_BUILDERS: u32 = 10;

/// The playbook of a cluster that names none.
pub const DEFAULT_PLAYBOOK: &str = "\
Work in small steps that each leave the project building and its tests passing.
- Read the code around a change before making it, and follow the project's existing style.
- Prefer one larger, complete tool call over many small ones: write whole files, run whole test suites.
- Run the task's done-test and the project's checks before you finish; finish only when they pass.
- Stay inside your file lease. If the task needs a file outside it, say so in a note instead.
- When something is unclear, choose the safe, simple option and record the choice in a note.
";

/// A generic set for a project that names none.
#[must_use]
pub fn default_clusters() -> Vec<ClusterConfig> {
    [
        ("research", "Research", Master::Research),
        ("arch", "Architecture", Master::Plan),
        ("build", "Build", Master::Build),
        ("audit", "Audit", Master::Audit),
        ("ops", "Ops", Master::Dispatch),
        ("improve", "Improve", Master::Plan),
    ]
    .into_iter()
    .map(|(id, name, master)| ClusterConfig { id: id.into(), name: name.into(), master, ..ClusterConfig::default() })
    .collect()
}

/// How many agents a new project gets when nobody says how many: [`PROJECT_AGENTS`], or as many as the
/// workers and the model carry where that is less. `calls`: how many calls the workers run at once, two
/// agents to each, for an agent runs none while a model answers it. `ceiling`: how many agents the
/// model serves. 0: not known, for it may come later, and no limit.
#[must_use]
pub fn project_agents(calls: u32, ceiling: u32) -> u32 {
    let known = [calls.saturating_mul(2), ceiling].into_iter().filter(|n| *n > 0);
    known.fold(PROJECT_AGENTS, u32::min).max(MIN_PROJECT_AGENTS)
}

/// The file with a new project's own checks, and how it is run: it passes until there is one.
pub const CI: &str = "ci.sh";
pub const CI_COMMAND: &str = "if [ -f ci.sh ]; then sh ./ci.sh; fi";

/// The settings a new project with `agents` agents begins with. Unlike the defaults of a file, which
/// keep their meaning, these are what has proven itself for a project that is built outcome by outcome:
///
/// - It begins with [`WAVE_AGENTS`] agents that find things out and as many that plan, each on a subject of
///   its own, and nobody builds before what they wrote was put together (`run/prove/wave.rs`). Later they
///   write the tests and look things up, and build where that is what is left. They run no builds, so they
///   cost a worker little. All others are builders, [`FEWEST_BUILDERS`] at least. The planner, the auditors
///   and the overseer are no cluster's.
/// - It grows to [`PROJECT_GROWS_TO`] agents while there is work for them, and shrinks when it is done.
/// - Who asks for fewer than [`SMALL_PROJECT`] has something small in mind, or little to spend, and gets
///   exactly that many: most of them build, the building starts from the brief, and the team never grows.
/// - Overlapping work goes on at once, and the gate checks several pieces and lands them together.
/// - `ci.sh`, once the project has one, holds its own checks. `finish` runs it too, where the one who
///   broke something still knows about it.
#[must_use]
pub fn new_project(agents: u32) -> (ProjectSection, Vec<ClusterConfig>) {
    let agents = agents.clamp(MIN_PROJECT_AGENTS, MAX_PROJECT_AGENTS);
    let small = agents < SMALL_PROJECT;
    let (researchers, planners) = match agents {
        ..4 => (1, 0),
        4..SMALL_PROJECT => ((agents / 6).max(1), (agents / 6).max(1)),
        _ => (WAVE_AGENTS, WAVE_AGENTS),
    };
    let builders = agents.saturating_sub(researchers + planners).max(if small { 1 } else { FEWEST_BUILDERS });
    let ci = CheckSection {
        name: "ci".into(),
        command: CI_COMMAND.into(),
        timeout_secs: 900,
        pre_gate: true,
        gate: true,
        ignore: Vec::new(),
        cache: None,
    };
    let mut project = ProjectSection {
        lease_model: LeasePolicy::Optimistic,
        gate_parallelism: 4,
        gate_batch_size: 8,
        gate_per_worker: 2,
        // Who has nothing to find out or to plan any more builds.
        rebalance_agents: true,
        wave_tasks: if small { 0 } else { WAVE_TASKS },
        checks: vec![ci],
        gate: GateSection { pre_gate: true, ..GateSection::default() },
        ..ProjectSection::default()
    };
    let mut clusters = Vec::new();
    for (id, agents) in [("build", builders), (RESEARCH, researchers), (PLANNING, planners)] {
        clusters.extend(known_cluster(id).filter(|_| agents > 0).map(|c| ClusterConfig { agents, ..c }));
    }
    if !small {
        project.grows_to(&clusters, PROJECT_GROWS_TO);
    }
    (project, clusters)
}

/// The clusters of a new project that find things out and that plan.
pub const RESEARCH: &str = "research";
pub const PLANNING: &str = "plan";

/// The cluster `id` as a new project has it, without agents. `None`: a new project has none of that name.
#[must_use]
pub fn known_cluster(id: &str) -> Option<ClusterConfig> {
    let (name, master, role) = match id {
        "build" => ("Build", Master::Build, Role::Builder),
        RESEARCH => ("Research", Master::Research, Role::Researcher),
        // Who plans reads and writes, as a researcher does.
        PLANNING => ("Planning", Master::Plan, Role::Researcher),
        _ => return None,
    };
    let role = Some(role);
    Some(ClusterConfig { id: id.into(), name: name.into(), master, role, ..ClusterConfig::default() })
}

#[cfg(test)]
#[path = "team_tests.rs"]
mod tests;
