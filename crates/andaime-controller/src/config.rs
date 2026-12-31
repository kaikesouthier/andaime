//! `andaime.toml`: the controller's settings and the project it runs. The binary knows nothing
//! about any project: clusters, providers and their limits all come from here.
//!
//! The file is parsed strictly (unknown keys are refused), then validated as a whole. Every
//! error names the key it is about. Secrets never live in the file: it names the environment
//! variables that hold them, which [`Env`] resolves.

mod budget;
mod controller;
mod env;
mod gate;
mod project;
mod providers;
mod roles;
mod rules;
mod run;
mod sandbox;
mod team;
#[cfg(test)]
mod testkit;
mod web;
mod written;

pub use budget::{BudgetSection, DEFAULT_BALANCE_FLOOR, Prices};
pub use controller::{ControllerSection, StoreSync};
pub(crate) use env::is_env_name;
pub use env::{Env, parse_env_file};
pub use gate::{CheckSection, GateSection, default_phases};
pub use project::{PagesSection, ProjectConfig, ProjectSection, ProjectSource, team_of};
pub use providers::{
    KeyLimitsSection, MAX_KEY_WEIGHT, MAX_POOL_STREAMS, ProviderKeySection, ProviderSection, RateScope, ResolvedKey,
};
pub use roles::{CriticSection, MODEL_ROLES, ModelRef, RoleSection, RolesSection, SPECIALIZED_CONTROL_ROLES, role_key};
pub use sandbox::{GateSandboxSection, NetworkSection, ProfileKind, ProfileSection, SandboxSection, network_of};
pub use team::{
    CI, CI_COMMAND, ClusterConfig, DEFAULT_PLAYBOOK, MAX_CLUSTER_AGENTS, MAX_GATE_PARALLELISM, MAX_GATE_PER_WORKER,
    MAX_PROJECT_AGENTS, MAX_WAVE_TASKS, MIN_PROJECT_AGENTS, Master, PLANNING, PROJECT_AGENTS, PROJECT_GROWS_TO,
    RESEARCH, SMALL_PROJECT, WAVE_AGENTS, WAVE_TASKS, default_clusters, known_cluster, new_project, project_agents,
};
pub use web::{FirstSearch, SearchSection, SearxngAuth, WebProxy, WebProxySummary, WebSection};
pub use written::project_config_toml;

use crate::reading::ReadingSection;
use crate::run::tie::Tie;
use crate::services::ServiceSection;
use crate::{reading, services};
use rules::settle_project;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Display;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

/// Why `andaime.toml` was refused.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{path}: {source}")]
    Read { path: PathBuf, source: std::io::Error },
    #[error("{path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("{key}: {problem}")]
    Invalid { key: String, problem: String },
}

pub(crate) fn invalid(key: impl Into<String>, problem: impl Into<String>) -> ConfigError {
    ConfigError::Invalid { key: key.into(), problem: problem.into() }
}

/// Refuses a `value` outside of `range`.
fn between<T>(key: impl Into<String>, value: T, range: RangeInclusive<T>) -> Result<(), ConfigError>
where
    T: Copy + PartialOrd + Display,
{
    let (least, most) = range.into_inner();
    if (least..=most).contains(&value) {
        return Ok(());
    }
    Err(invalid(key, format!("must be between {least} and {most}")))
}

/// Refuses a `value` above `most`.
fn at_most<T: Copy + PartialOrd + Display>(key: &str, value: T, most: T) -> Result<(), ConfigError> {
    if value <= most {
        return Ok(());
    }
    Err(invalid(key, format!("must be at most {most}")))
}

/// The whole file.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub controller: ControllerSection,
    pub project: ProjectSection,
    /// The worker clusters of the mesh. Empty means a generic set ([`default_clusters`]).
    pub clusters: Vec<ClusterConfig>,
    pub providers: BTreeMap<String, ProviderSection>,
    /// Which provider and model serves each kind of session.
    pub roles: RolesSection,
    /// Daily dollar budgets of paid accounts, by provider id: `[budget.<id>]` caps the account
    /// provider `<id>` bills to, and so every provider of that account.
    pub budget: BTreeMap<String, BudgetSection>,
    /// Whether agents' calls run in sandboxes on their workers, and their limits.
    pub sandbox: SandboxSection,
    /// The network profiles clusters name, besides the built-in `direct` and `offline`.
    pub network: NetworkSection,
    /// The owner's desk: what needs the owner, in short cards.
    pub desk: DeskSection,
    /// Who looks at what is finished.
    pub critic: CriticSection,
    /// Where `web_search` looks beyond the free services.
    pub search: SearchSection,
    /// The web tools' proxy (`web_fetch` and `browse`), kept in the environment, never in the file.
    pub web: WebSection,
    /// The services agents and checks may use, whose keys only the controller knows.
    pub services: BTreeMap<String, ServiceSection>,
    /// The projects that read the web together, under one limit.
    pub reading: BTreeMap<String, ReadingSection>,
    /// The folder the file was read from: playbooks are named relative to it. Not a key of
    /// the file; [`Config::load`] sets it, and it is empty (the working folder) otherwise.
    #[serde(skip)]
    pub base_dir: PathBuf,
    /// The file has no project of its own: all of them are made in the panel. Not a key of the file;
    /// [`Config::load`] sees it.
    #[serde(skip)]
    pub names_no_project: bool,
}

/// `[desk]`: the owner's desk. On, a control agent of its own (role `desk` in `[roles]`, by
/// default the overseer's model) turns what needs the owner into short decision and status
/// cards, at most once every `every_secs`. Off, or past the budget's cap, the rules in code still
/// sort the attention list and the items show as they are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeskSection {
    pub enabled: bool,
    /// At most one desk pass this often, in seconds: what arrives meanwhile is one pass.
    pub every_secs: u32,
}

impl Default for DeskSection {
    fn default() -> Self {
        Self { enabled: true, every_secs: 60 }
    }
}

impl DeskSection {
    fn validate(&self) -> Result<(), ConfigError> {
        between("desk.every_secs", self.every_secs, 1..=3600)
    }
}

fn is_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `id` is a valid project id/slug (1 to 32 lowercase letters, digits and `-`).
#[must_use]
pub fn is_project_id(id: &str) -> bool {
    is_id(id)
}

impl Config {
    /// Reads, parses and validates `path`.
    ///
    /// # Errors
    /// The file cannot be read, is not valid TOML for this schema, or fails validation.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text =
            std::fs::read_to_string(path).map_err(|source| ConfigError::Read { path: path.to_owned(), source })?;
        let mut parsed: Self =
            toml::from_str(&text).map_err(|e| ConfigError::Parse { path: path.to_owned(), message: e.to_string() })?;
        parsed.base_dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let keys: toml::Table = toml::from_str(&text).unwrap_or_default();
        parsed.names_no_project = !["project", "clusters"].iter().any(|key| keys.contains_key(*key));
        parsed.validated()
    }

    /// Reads, parses and validates one per-project file (`projects/<id>/project.toml`), with its
    /// playbooks relative to that file's folder.
    ///
    /// # Errors
    /// The file cannot be read, is not TOML for [`ProjectConfig`], or fails validation against
    /// this global configuration.
    pub fn load_project_config(&self, path: &Path) -> Result<ProjectConfig, ConfigError> {
        let text =
            std::fs::read_to_string(path).map_err(|source| ConfigError::Read { path: path.to_owned(), source })?;
        self.parse_project_config_text(path, &text)
    }

    /// Parses and validates one per-project file's text as if read from `path`.
    ///
    /// # Errors
    /// As [`load_project_config`](Self::load_project_config), without the read.
    pub fn parse_project_config_text(&self, path: &Path, text: &str) -> Result<ProjectConfig, ConfigError> {
        let mut parsed: ProjectConfig =
            toml::from_str(text).map_err(|e| ConfigError::Parse { path: path.to_owned(), message: e.to_string() })?;
        parsed.base_dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        parsed.source = ProjectSource::File(path.to_path_buf());
        self.validate_project_config(&mut parsed)?;
        Ok(parsed)
    }

    /// Whether the file asks for a run: a `[roles]` section and a `project.goal`. Without
    /// them the controller serves the panel and the workers only.
    #[must_use]
    pub fn wants_run(&self) -> bool {
        let roles = &self.roles;
        let any_role =
            roles.overseer.is_some() || roles.master.is_some() || roles.watchdog.is_some() || roles.worker.is_some();
        any_role && !self.project.goal.trim().is_empty()
    }

    /// Whether `project` asks for a run: its merged roles have at least one role and its goal is
    /// set. The legacy project uses [`wants_run`](Self::wants_run), which is the same rule.
    #[must_use]
    pub fn wants_run_for(&self, project: &ProjectConfig) -> bool {
        let roles = self.roles_of(project);
        let any_role =
            roles.overseer.is_some() || roles.master.is_some() || roles.watchdog.is_some() || roles.worker.is_some();
        any_role && !project.project.goal.trim().is_empty()
    }

    /// Parses and validates a file's text.
    ///
    /// # Errors
    /// As [`load`](Self::load), without the read.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let parsed: Self = toml::from_str(text)
            .map_err(|e| ConfigError::Parse { path: PathBuf::from("andaime.toml"), message: e.to_string() })?;
        parsed.validated()
    }

    /// The legacy inline `[project]`/`[[clusters]]` as a [`ProjectConfig`].
    #[must_use]
    pub fn legacy_project_config(&self) -> ProjectConfig {
        ProjectConfig {
            project: self.project.clone(),
            clusters: self.clusters.clone(),
            roles: None,
            base_dir: self.base_dir.clone(),
            source: ProjectSource::Legacy,
        }
    }

    /// Validates a per-project configuration against the global controller config (network
    /// profiles, providers, budgets). Fills defaults in place.
    ///
    /// # Errors
    /// The first rule broken, naming its key.
    pub fn validate_project_config(&self, p: &mut ProjectConfig) -> Result<(), ConfigError> {
        settle_project(&mut p.project, &mut p.clusters)?;
        let mut seen = HashSet::new();
        let profiles = self.profiles_for(&p.project)?;
        for (i, cluster) in p.clusters.iter_mut().enumerate() {
            cluster.settle(i, &mut seen)?;
            cluster.known_network(i, &profiles)?;
        }
        p.project.gate.known_network(&profiles)?;
        self.only_reads_offline(&p.project, &p.clusters)?;
        self.reads_under_its_limit(&p.project, &p.clusters)?;
        if let Some((name, there)) = Tie::to(&p.project.ai_only).unknown(&self.merged_roles(p.roles.as_ref())) {
            return Err(invalid(
                "project.ai_only",
                format!("`{name}` is no AI server and no model of the roles: {there}"),
            ));
        }
        roles::validate_own_worker_tie(p)?;
        if p.roles.is_some() || !p.project.ai_only.is_empty() {
            self.validate_roles_for(&self.roles_of(p))?;
        }
        Ok(())
    }

    /// Fills in defaults and checks every rule, so a running controller never meets a bad
    /// setting.
    ///
    /// # Errors
    /// The first rule broken, naming its key.
    pub fn validated(mut self) -> Result<Self, ConfigError> {
        self.controller.validate()?;
        settle_project(&mut self.project, &mut self.clusters)?;
        let mut seen = HashSet::new();
        for (i, cluster) in self.clusters.iter_mut().enumerate() {
            cluster.settle(i, &mut seen)?;
        }
        self.validate_sandbox()?;
        self.search.validate()?;
        services::validate(&self.services)?;
        self.validate_reading()?;
        self.web.validate()?;
        self.desk.validate()?;
        self.critic.validate()?;
        self.validate_networks()?;
        self.validate_providers()?;
        self.validate_budget()?;
        self.validate_roles()?;
        Ok(self)
    }

    /// `[reading]`: its own rules, no service with its names, and the project of this file, if it has one, within
    /// its limit.
    fn validate_reading(&self) -> Result<(), ConfigError> {
        reading::validate(&self.reading)?;
        if !self.reading.is_empty()
            && let Some((name, _)) =
                self.services.iter().find(|(name, s)| *name == reading::PAGES || s.env == reading::PAGES_ENV)
        {
            let why = format!("`{}` and `{}` are taken by [reading]", reading::PAGES, reading::PAGES_ENV);
            return Err(invalid(format!("services.{name}"), why));
        }
        if !self.names_no_project {
            self.reads_under_its_limit(&self.project, &self.clusters)?;
            self.only_reads_offline(&self.project, &self.clusters)?;
        }
        Ok(())
    }

    /// The network profiles, and that the project's checks and clusters name none but these.
    fn validate_networks(&self) -> Result<(), ConfigError> {
        let profiles = self.profiles()?;
        self.project.gate.known_network(&profiles)?;
        for (i, cluster) in self.clusters.iter().enumerate() {
            cluster.known_network(i, &profiles)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
