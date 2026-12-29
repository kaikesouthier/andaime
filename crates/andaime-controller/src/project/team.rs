//! How many agents a project has, and how far it may grow: the owner changes both while it runs.
//!
//! A run keeps the settings it started with, so a change that counts at once stops the run and starts
//! it again, as an update of the controller does: every agent goes on with what it was at. An agent
//! that is one too many finishes what it holds first.

use super::life::is_done;
use super::{ProjectError, ProjectRegistry};
use crate::config::{
    ClusterConfig, MAX_PROJECT_AGENTS, ProjectConfig, ProjectSection, known_cluster, network_of, project_config_toml,
    team_of,
};
use crate::git::{GitError, MAIN};
use crate::sandbox::{OFFLINE, OWN_SITES};
use andaime_agent::Role;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt;

/// What the agents of a project and the checks of what they wrote can reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    /// What a network profile says: `direct`, `offline`, or one of `[network.profiles]`.
    Profile(String),
    /// These sites and nothing else.
    Sites(Vec<String>),
}

impl fmt::Display for Reach {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Profile(name) => f.write_str(name),
            Self::Sites(sites) => write!(f, "only {}", sites.join(" ")),
        }
    }
}

impl Reach {
    /// What a request asks for with `network` or `sites`; `None` where it says neither.
    ///
    /// # Errors
    /// It says both, or a list without a site, which could be meant to open everything or nothing.
    pub fn asked(network: Option<String>, sites: Option<Vec<String>>) -> Result<Option<Self>, String> {
        match (network, sites) {
            (Some(_), Some(_)) => Err("say `network` or `sites`, not both".into()),
            (_, Some(sites)) if sites.is_empty() => {
                Err("name at least one site, or say `network`: `offline` for none, `direct` for all".into())
            }
            (_, Some(sites)) => Ok(Some(Self::Sites(sites))),
            (network, None) => Ok(network.map(Self::Profile)),
        }
    }
}

/// What the owner changes. What is not named stays as it is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TeamPatch {
    /// How many agents each cluster has at all times, by the cluster's id.
    pub agents: BTreeMap<String, u32>,
    /// The most agents of all clusters together, while there is work for them.
    pub most: Option<u32>,
    /// The most documents the first wave may write.
    pub wave_tasks: Option<u32>,
    /// What all its agents and its checks can reach.
    pub reach: Option<Reach>,
    /// The one model its agents work with, or several ([`Config::works_with`](crate::config::Config::works_with)).
    pub model: Option<String>,
    /// The only AI servers and models that get anything of it (`[project] ai_only`), in place of those it
    /// named before.
    pub ai_only: Option<Vec<String>>,
    /// The folders of the answers in a project whose agents only read (`[project] fills_in`), in place of
    /// those it had. With any, everything of it is offline.
    pub fills_in: Option<Vec<String>>,
    /// Whether an agent reviews each piece before it is merged (`[project] reviewer`).
    pub reviewer: Option<bool>,
    /// Whether what works is looked at for more than its goals ask (`[project] critic`).
    pub critic: Option<bool>,
    /// Whether the tasks the owner hands in keep their words and their test (`[project] as_written`).
    pub as_written: Option<bool>,
    /// Its part of the models beside the other projects' (`[project] weight`).
    pub weight: Option<f64>,
    /// What every change must meet, for who builds and who reviews (`[project] standards`), in place of
    /// what stood there.
    pub standards: Option<String>,
    /// The files and folders no agent may change (`[project.gate] owned`), in place of those it had.
    pub owned: Option<Vec<String>>,
    /// The commit on main as of which those files are put back: agents may have changed them before.
    pub owned_from: Option<String>,
}

impl TeamPatch {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A project's agents as its settings have them.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Team {
    pub clusters: BTreeMap<String, u32>,
    pub agents: u32,
    pub max_agents: u32,
    pub wave_tasks: u32,
    /// The network profile all its agents have; `None` where they differ.
    pub network: Option<String>,
    /// The only sites they may open, when the project names them itself.
    pub sites: Vec<String>,
    /// The models its agents work with, with commas between them, when it names its own.
    pub model: Option<String>,
    /// The only AI servers and models that get anything of it; empty: it is tied to none.
    pub ai_only: Vec<String>,
    /// Its agents only read, and write nothing but answers in these folders; empty: they work as usual.
    pub fills_in: Vec<String>,
    /// Whether an agent reviews each piece before it is merged.
    pub reviewer: bool,
    /// Whether what works is looked at for more than its goals ask.
    pub critic: bool,
    /// Whether the tasks the owner hands in keep their words and their test.
    pub as_written: bool,
    /// Its part of the models where several projects want them: 2 gets twice what 1 gets.
    pub weight: f64,
    /// What every change must meet.
    pub standards: String,
    /// The files and folders no agent may change.
    pub owned: Vec<String>,
}

impl Team {
    fn of(cfg: &ProjectConfig) -> Self {
        Self {
            clusters: cfg.clusters.iter().map(|c| (c.id.clone(), c.agents)).collect(),
            agents: team_of(&cfg.clusters),
            max_agents: cfg.project.most_agents(&cfg.clusters),
            wave_tasks: cfg.project.wave_tasks,
            network: network_of(&cfg.clusters).map(str::to_owned),
            sites: cfg.project.sites.clone(),
            model: cfg.roles.as_ref().and_then(|roles| roles.worker.as_ref()).map(|worker| worker.models().join(", ")),
            ai_only: cfg.project.ai_only.clone(),
            fills_in: cfg.project.fills_in.clone(),
            reviewer: cfg.project.reviewer,
            critic: cfg.project.critic,
            as_written: cfg.project.as_written,
            weight: cfg.project.weight,
            standards: cfg.project.standards.clone(),
            owned: cfg.project.gate.owned.clone(),
        }
    }
}

/// When a change of the team counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TakesEffect {
    /// The run has it.
    Now,
    /// The project does not run.
    AtTheNextStart,
}

/// Holds all agents of a project, and the checks of what they wrote, to one reach.
pub(super) fn held_to(reach: &Reach, project: &mut ProjectSection, clusters: &mut [ClusterConfig]) {
    let (network, sites) = match reach {
        Reach::Profile(name) => (name.as_str(), Vec::new()),
        Reach::Sites(sites) => (OWN_SITES, sites.clone()),
    };
    project.sites = sites;
    for cluster in clusters {
        network.clone_into(&mut cluster.network_profile);
    }
    project.gate.network_profile = Some(network.to_owned());
}

/// Makes `cfg` what `patch` says.
fn apply(cfg: &mut ProjectConfig, patch: &TeamPatch) -> Result<(), ProjectError> {
    let bad = |why: String| Err(ProjectError::BadRequest(why));
    let before = cfg.project.most_agents(&cfg.clusters);
    if let Some(folders) = &patch.fills_in {
        cfg.project.fills_in.clone_from(folders);
        if !folders.is_empty() && patch.reach.is_none() {
            held_to(&Reach::Profile(OFFLINE.into()), &mut cfg.project, &mut cfg.clusters);
        }
    }
    cfg.project.reviewer = patch.reviewer.unwrap_or(cfg.project.reviewer);
    cfg.project.critic = patch.critic.unwrap_or(cfg.project.critic);
    cfg.project.as_written = patch.as_written.unwrap_or(cfg.project.as_written);
    // Who joins is held to what the others are.
    if let Some(reach) = &patch.reach {
        held_to(reach, &mut cfg.project, &mut cfg.clusters);
    }
    let network = network_of(&cfg.clusters).map(str::to_owned);
    for (id, agents) in &patch.agents {
        if let Some(there) = cfg.clusters.iter_mut().find(|c| c.id == *id) {
            there.agents = *agents;
            continue;
        }
        let Some(new) = known_cluster(id) else {
            let there: Vec<&str> = cfg.clusters.iter().map(|c| c.id.as_str()).collect();
            return bad(format!(
                "there is no cluster `{id}`: this project has {}, and `build`, `research` and `plan` can be added",
                there.join(", ")
            ));
        };
        let network_profile = network.clone().unwrap_or_else(|| new.network_profile.clone());
        cfg.clusters.push(ClusterConfig { agents: *agents, network_profile, ..new });
    }
    if !cfg.clusters.iter().any(|c| c.role() == Role::Builder && c.agents > 0) {
        return bad("at least one agent has to build".into());
    }
    let team = team_of(&cfg.clusters);
    if team > MAX_PROJECT_AGENTS || patch.most.is_some_and(|most| most > MAX_PROJECT_AGENTS) {
        return bad(format!("a project has at most {MAX_PROJECT_AGENTS} agents"));
    }
    if let Some(most) = patch.most.filter(|most| *most < team) {
        return bad(format!("the clusters have {team} agents together, so it cannot be at most {most}"));
    }
    if patch.most.is_some() || cfg.project.pool_autoscale {
        let clusters = std::mem::take(&mut cfg.clusters);
        cfg.project.grows_to(&clusters, patch.most.unwrap_or(before));
        cfg.clusters = clusters;
    }
    if let Some(tasks) = patch.wave_tasks {
        cfg.project.wave_tasks = tasks;
    }
    if let Some(names) = &patch.ai_only {
        cfg.project.ai_only = names.iter().map(|name| name.trim().to_owned()).collect();
    }
    if let Some(weight) = patch.weight {
        cfg.project.weight = weight;
    }
    if let Some(standards) = &patch.standards {
        standards.trim().clone_into(&mut cfg.project.standards);
    }
    if let Some(owned) = &patch.owned {
        cfg.project.gate.owned.clone_from(owned);
    }
    Ok(())
}

impl ProjectRegistry {
    /// The project's agents as its settings have them. `None`: it has no settings that can be read.
    #[must_use]
    pub fn team(&self, id: &str) -> Option<Team> {
        self.entry(id).ok()?.config.map(|cfg| Team::of(&cfg))
    }

    /// Changes how many agents the project has and how far it may grow, and starts its run again with
    /// them if it is at work: nothing that was begun is lost.
    ///
    /// # Errors
    /// The project is missing or cannot have such a team, or its run did not start again.
    pub async fn set_team(&self, id: &str, patch: &TeamPatch) -> Result<TakesEffect, ProjectError> {
        let _turn = self.turn(id).await?;
        let entry = self.entry(id)?;
        if let Some(err) = &entry.error {
            return Err(ProjectError::BadRequest(format!("project `{id}` has a configuration error: {err}")));
        }
        let Some(config) = entry.config.clone() else {
            return Err(ProjectError::BadRequest(format!("project `{id}` has no configuration")));
        };
        let mut cfg = config.as_ref().clone();
        apply(&mut cfg, patch)?;
        if let Some(model) = &patch.model {
            self.shared.config.works_with(&mut cfg, model).map_err(ProjectError::BadRequest)?;
        }
        // How fast it grows is part of it too.
        let changed = project_config_toml(&cfg)? != project_config_toml(&config)?;
        let back = patch.owned_from.as_deref().map(|from| (from, cfg.project.gate.owned.clone()));
        self.keep_config(id, entry.name.clone(), cfg).await?;
        let at_work = match &entry.runtime {
            Some(runtime) => !is_done(runtime).await?,
            None => false,
        };
        if !at_work {
            self.put_back(id, back).await?;
            return Ok(TakesEffect::AtTheNextStart);
        }
        if changed || back.is_some() {
            tracing::info!(project = id, "the run starts again with another team");
            self.stop_runtime_locked(id).await?;
            // While nothing lands. The run goes on also where they cannot be put back.
            let put = self.put_back(id, back).await;
            self.start_locked(id, true).await?;
            put?;
        }
        Ok(TakesEffect::Now)
    }

    /// Puts the owner's files on main as they were in a commit, if that is asked.
    async fn put_back(&self, id: &str, back: Option<(&str, Vec<String>)>) -> Result<(), ProjectError> {
        let Some((from, owned)) = back else { return Ok(()) };
        if owned.is_empty() {
            return Err(ProjectError::BadRequest("no file is the owner's: name them in `owned`".into()));
        }
        let repos = &self.shared.repos;
        let main = repos.rev(id, MAIN).await?;
        let main = main.ok_or_else(|| ProjectError::BadRequest("there is no commit on main yet".into()))?;
        match repos.put_back(id, &main, from, &owned).await {
            Ok(Some(commit)) => {
                tracing::info!(project = id, %commit, %from, ?owned, "the owner's files are as they were");
                Ok(())
            }
            Ok(None) => Err(ProjectError::Conflict("main moved meanwhile: try again in a moment".into())),
            Err(GitError::Git { message, .. }) => Err(ProjectError::BadRequest(message)),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Master, new_project};

    fn patch(agents: &[(&str, u32)], most: Option<u32>) -> TeamPatch {
        let agents = agents.iter().map(|(id, n)| ((*id).to_owned(), *n)).collect();
        TeamPatch { agents, most, ..TeamPatch::default() }
    }

    /// A project from before new ones had a wave: seven builders and a researcher.
    fn small() -> ProjectConfig {
        let cluster =
            |id: &str, master, agents| ClusterConfig { id: id.into(), master, agents, ..ClusterConfig::default() };
        let clusters = vec![cluster("build", Master::Build, 7), cluster("research", Master::Research, 1)];
        ProjectConfig { project: ProjectSection::default(), clusters, ..ProjectConfig::default() }
    }

    #[test]
    fn a_small_project_gets_researchers_planners_and_room_to_grow() {
        let mut cfg = small();
        assert_eq!((Team::of(&cfg).agents, Team::of(&cfg).max_agents), (8, 8));
        apply(&mut cfg, &patch(&[("research", 10), ("plan", 10)], Some(128))).unwrap();
        let team = Team::of(&cfg);
        assert_eq!(team.clusters, BTreeMap::from([("build".into(), 7), ("plan".into(), 10), ("research".into(), 10)]));
        assert_eq!((team.agents, team.max_agents), (27, 128));
        assert!(cfg.project.pool_autoscale && cfg.project.rebalance_agents);
        assert_eq!(cfg.clusters.iter().find(|c| c.id == "plan").map(ClusterConfig::role), Some(Role::Researcher));

        // Another team alone leaves how far it may grow, and a limit at the team stops it growing.
        apply(&mut cfg, &patch(&[("build", 20)], None)).unwrap();
        assert_eq!((Team::of(&cfg).agents, Team::of(&cfg).max_agents), (40, 128));
        apply(&mut cfg, &patch(&[], Some(40))).unwrap();
        assert!(!cfg.project.pool_autoscale && Team::of(&cfg).max_agents == 40);
    }

    #[test]
    fn a_team_that_cannot_be_is_refused_with_the_reason() {
        for (wrong, why) in [
            (patch(&[("biuld", 3)], None), "there is no cluster `biuld`: this project has build, research"),
            (patch(&[("build", 0)], None), "has to build"),
            (patch(&[("build", 300)], None), "at most 256"),
            (patch(&[], Some(1_000)), "at most 256"),
            (patch(&[], Some(4)), "have 8 agents together"),
        ] {
            let said = apply(&mut small(), &wrong).unwrap_err().to_string();
            assert!(said.contains(why), "{said}");
        }
        let (project, clusters) = new_project(30);
        let mut new = ProjectConfig { project, clusters, ..ProjectConfig::default() };
        apply(&mut new, &TeamPatch { wave_tasks: Some(200), ..TeamPatch::default() }).unwrap();
        assert_eq!((Team::of(&new).wave_tasks, Team::of(&new).max_agents), (200, 128));
    }

    #[test]
    fn a_projects_network_holds_for_all_its_agents_its_checks_and_who_joins_later() {
        let mut cfg = small();
        let network = Some("vendors".to_owned());
        let reach = network.clone().map(Reach::Profile);
        apply(&mut cfg, &TeamPatch { reach, ..patch(&[("research", 2)], None) }).unwrap();
        assert_eq!((&Team::of(&cfg).network, &cfg.project.gate.network_profile), (&network, &network));
        apply(&mut cfg, &patch(&[("plan", 3)], None)).unwrap();
        assert_eq!(Team::of(&cfg).network, network, "who joins later is held to it too");
        let written = project_config_toml(&cfg).unwrap();
        assert_eq!(written.matches("network_profile = \"vendors\"").count(), 4, "{written}");
    }

    #[test]
    fn what_every_change_must_meet_reaches_who_builds_and_who_reviews() {
        let mut cfg = small();
        let rule = "## Sources\n\nA row counts only if the page it names has the version in it.";
        apply(&mut cfg, &TeamPatch { standards: Some(format!("{rule}\n\n")), ..TeamPatch::default() }).unwrap();
        apply(&mut cfg, &patch(&[("plan", 3)], None)).unwrap();
        assert_eq!(Team::of(&cfg).standards, rule, "it stays when something else changes");
        let text = project_config_toml(&cfg).unwrap().replace("goal = \"\"", "goal = \"g\"");
        let settings = crate::config::Config::parse(&text).unwrap().run_settings(std::path::Path::new(".")).unwrap();
        let read = settings.standards.unwrap();
        assert!(andaime_agent::system_prompt(andaime_agent::Role::Auditor, Some(&read)).contains(rule));
        apply(&mut cfg, &TeamPatch { standards: Some(" ".into()), ..TeamPatch::default() }).unwrap();
        assert!(Team::of(&cfg).standards.is_empty() && !project_config_toml(&cfg).unwrap().contains("standards"));
    }

    #[test]
    fn what_the_owner_keeps_is_written_down_told_and_checked() {
        let mut cfg = small();
        let owned = vec!["ci.sh".to_owned(), "check/".to_owned()];
        apply(&mut cfg, &TeamPatch { owned: Some(owned.clone()), ..TeamPatch::default() }).unwrap();
        assert_eq!(Team::of(&cfg).owned, owned);
        let text = project_config_toml(&cfg).unwrap().replace("goal = \"\"", "goal = \"g\"");
        let read = crate::config::Config::parse(&text).unwrap();
        assert_eq!(read.project.gate.owned, owned);
        let settings = read.run_settings(std::path::Path::new(".")).unwrap();
        assert_eq!(settings.gate.owned, owned);
        let told = settings.standards.unwrap().text;
        assert!(told.contains("## What only the owner changes\n\n`ci.sh`, `check/`."), "{told}");
        let bad = crate::config::Config::parse(&text.replace("check/", "../check")).unwrap_err().to_string();
        assert!(bad.contains("project.gate.owned[1]"), "{bad}");
        apply(&mut cfg, &TeamPatch { owned: Some(Vec::new()), ..TeamPatch::default() }).unwrap();
        assert!(!project_config_toml(&cfg).unwrap().contains("owned"));
    }

    #[test]
    fn a_project_whose_goals_are_all_that_is_wanted_has_nobody_look_further() {
        let mut cfg = small();
        cfg.project.goal = "Fill the tables.".into();
        assert!(Team::of(&cfg).critic && !project_config_toml(&cfg).unwrap().contains("critic"));
        apply(&mut cfg, &TeamPatch { critic: Some(false), ..TeamPatch::default() }).unwrap();
        apply(&mut cfg, &TeamPatch { weight: Some(2.0), ..TeamPatch::default() }).unwrap();
        assert!(!Team::of(&cfg).critic, "it stays as it is where nobody names it");
        let text = project_config_toml(&cfg).unwrap();
        let read = crate::config::Config::parse(&format!("{text}\n[critic]\nspecialists = [\"red-team\"]\n")).unwrap();
        let critic = read.run_settings(std::path::Path::new(".")).unwrap().critic;
        assert!(critic.nobody && !critic.has("red-team"));
    }

    #[test]
    fn a_project_can_keep_what_is_handed_in_as_it_was_written() {
        let mut cfg = small();
        cfg.project.goal = "Fill the tables.".into();
        assert!(!Team::of(&cfg).as_written && !project_config_toml(&cfg).unwrap().contains("as_written"));
        apply(&mut cfg, &TeamPatch { as_written: Some(true), ..TeamPatch::default() }).unwrap();
        apply(&mut cfg, &TeamPatch { weight: Some(2.0), ..TeamPatch::default() }).unwrap();
        assert!(Team::of(&cfg).as_written, "it stays as it is where nobody names it");
        let read = crate::config::Config::parse(&project_config_toml(&cfg).unwrap()).unwrap();
        assert!(read.run_settings(std::path::Path::new(".")).unwrap().gate.as_written);
    }

    #[test]
    fn a_project_whose_agents_only_read_is_offline_and_they_are_told() {
        let mut cfg = small();
        let global = crate::config::Config::parse("[sandbox]\nenabled = true\n").unwrap();
        apply(&mut cfg, &TeamPatch { fills_in: Some(vec!["answers/".into()]), ..TeamPatch::default() }).unwrap();
        assert_eq!(
            (Team::of(&cfg).network.as_deref(), Team::of(&cfg).fills_in),
            (Some(OFFLINE), vec!["answers/".into()])
        );
        cfg.project.goal = "Say what each sample does.".into();
        global.validate_project_config(&mut cfg).unwrap();
        let text = project_config_toml(&cfg).unwrap();
        let read = crate::config::Config::parse(&format!("{text}\n[sandbox]\nenabled = true\n")).unwrap();
        let settings = read.run_settings(std::path::Path::new(".")).unwrap();
        assert!(settings.only_reads());
        let told = settings.standards.unwrap().text;
        assert!(told.contains("no command line") && told.contains("only files in `answers/` are written"), "{told}");

        // Its owner's check may decide alone, but there has to be one, and nobody else goes without a reviewer.
        let mut alone = cfg.clone();
        apply(&mut alone, &TeamPatch { reviewer: Some(false), ..TeamPatch::default() }).unwrap();
        let said = global.validate_project_config(&mut alone.clone()).unwrap_err().to_string();
        assert!(said.contains("project.reviewer") && said.contains("a check decides"), "{said}");
        let check = toml::from_str("name = \"form\"\ncommand = \"sh ./ci.sh\"").unwrap();
        alone.project.checks = vec![check];
        global.validate_project_config(&mut alone).unwrap();
        assert!(!Team::of(&alone).reviewer);
        let text = project_config_toml(&alone).unwrap();
        let read = crate::config::Config::parse(&format!("{text}\n[sandbox]\nenabled = true\n")).unwrap();
        assert!(read.run_settings(std::path::Path::new(".")).unwrap().on_checks_alone().is_some());
        apply(&mut alone, &TeamPatch { fills_in: Some(Vec::new()), ..TeamPatch::default() }).unwrap();
        assert!(global.validate_project_config(&mut alone).unwrap_err().to_string().contains("project.reviewer"));

        // Who opens a way out later is refused, and so is one without boxes to hold it.
        let mut open = cfg.clone();
        apply(&mut open, &TeamPatch { reach: Some(Reach::Profile("direct".into())), ..TeamPatch::default() }).unwrap();
        for (config, mut project) in [(&global, open), (&crate::config::Config::default(), cfg.clone())] {
            let said = config.validate_project_config(&mut project).unwrap_err().to_string();
            assert!(said.contains("project.fills_in") && said.contains("offline"), "{said}");
        }
        cfg.project.fills_in = vec!["../answers".into()];
        assert!(global.validate_project_config(&mut cfg).unwrap_err().to_string().contains("project.fills_in[0]"));
    }

    #[test]
    fn a_project_names_its_own_sites_and_one_that_names_none_is_asked_what_it_means() {
        let mut cfg = small();
        let sites = vec!["tomcat.apache.org".to_owned(), "*.jenkins.io".to_owned()];
        let asked = Reach::asked(None, Some(sites.clone())).unwrap();
        apply(&mut cfg, &TeamPatch { reach: asked, ..TeamPatch::default() }).unwrap();
        assert_eq!((Team::of(&cfg).network.as_deref(), Team::of(&cfg).sites), (Some(OWN_SITES), sites.clone()));
        let read =
            crate::config::Config::parse(&project_config_toml(&cfg).unwrap().replace("goal = \"\"", "goal = \"g\""));
        let profiles = read.unwrap().profiles().unwrap();
        let limit = crate::sandbox::NetProfile::Allowlist { hosts: sites.clone(), web_search: false };
        assert_eq!(profiles.get(OWN_SITES), Some(&limit));

        apply(&mut cfg, &TeamPatch { reach: Some(Reach::Profile("offline".into())), ..TeamPatch::default() }).unwrap();
        assert_eq!((Team::of(&cfg).network.as_deref(), Team::of(&cfg).sites.len()), (Some("offline"), 0));
        assert!(Reach::asked(None, Some(Vec::new())).unwrap_err().contains("at least one site"));
        assert!(Reach::asked(Some("direct".into()), Some(sites)).unwrap_err().contains("not both"));
        assert_eq!(Reach::asked(None, None), Ok(None));
    }
}
