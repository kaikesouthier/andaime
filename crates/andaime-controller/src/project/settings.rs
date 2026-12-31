//! A project's settings: written when it is made, and again when the owner changes them.

use super::team::{Reach, held_to};
use super::{ProjectEntry, ProjectError, ProjectRegistry, changed};
use crate::config::{
    ConfigError, MAX_PROJECT_AGENTS, MIN_PROJECT_AGENTS, ProjectConfig, ProjectSection, ProjectSource, is_project_id,
    new_project, project_agents, project_config_toml,
};
use crate::git::valid_project;
use crate::run::supervisor::calls_at_once;
use crate::run::{ModelRole, Models};
use andaime_store::{NewProject, StoreError};
use std::sync::{Arc, PoisonError};

/// Changes a `PATCH /api/projects/{project}` may make.
#[derive(Clone, Debug, Default)]
pub struct ProjectPatch {
    /// The display name (the id/slug never changes).
    pub name: Option<String>,
    pub description: Option<String>,
    pub goal: Option<String>,
    /// The goal that follows from a new brief. A run goes on with the one it has: the outcomes, not
    /// the goal, say what is built.
    pub goal_of_brief: Option<String>,
    /// `Some(None)` clears the done test; `Some(Some(v))` sets it.
    pub done_test: Option<Option<String>>,
}

impl ProjectRegistry {
    /// How many agents a new project gets when the owner names no number ([`project_agents`]).
    fn agents_for_a_new_project(&self) -> u32 {
        // A machine that is kept free of agents is kept free of this project's too.
        let excluded = &self.shared.config.project.exclude_workers;
        let mut live = self.shared.hub.live_workers();
        live.retain(|w| !w.draining && !excluded.contains(&w.id));
        let calls = live.iter().map(|w| calls_at_once(&w.capabilities)).fold(0, u32::saturating_add);
        let model = self.model_hub().view(&self.shared.config.roles).capacity(ModelRole::Worker);
        project_agents(calls, model.agent_ceiling())
    }

    /// Creates a new project from API fields: validates, writes
    /// `<data_dir>/projects/<id>/project.toml` with the settings that suit a new project
    /// ([`new_project`]), `agents` agents, what they can reach (`reach`; without it: everything) and may not
    /// change (`owned`),
    /// inits its repository, keeps the owner's brief and registers it. Does not start a run.
    ///
    /// # Errors
    /// The id is invalid or taken, the config is invalid, or the repository/store write failed.
    pub async fn create_project(
        &self,
        id: &str,
        display_name: Option<&str>,
        description: &str,
        (goal, brief): (&str, crate::brief::Brief),
        done_test: Option<&str>,
        (agents, reach, owned): (Option<u32>, Option<&Reach>, Vec<String>),
    ) -> Result<(), ProjectError> {
        let id = id.trim();
        if agents.is_some_and(|n| !(MIN_PROJECT_AGENTS..=MAX_PROJECT_AGENTS).contains(&n)) {
            let range = format!("{MIN_PROJECT_AGENTS} to {MAX_PROJECT_AGENTS}");
            return Err(ProjectError::BadRequest(format!("a project has {range} agents")));
        }
        if !is_project_id(id) || !valid_project(id) {
            return Err(ProjectError::BadRequest("project id must be 1 to 32 lowercase letters, digits and -".into()));
        }
        let _creating = self.creating.lock().await;
        if self.contains(id) || self.shared.store.project(id).await?.is_some() {
            return Err(ProjectError::Conflict(format!("project `{id}` already exists")));
        }
        let dir = self.shared.data_dir.join("projects").join(id);
        let path = dir.join("project.toml");
        let (mut project, mut clusters) = new_project(agents.unwrap_or_else(|| self.agents_for_a_new_project()));
        if let Some(reach) = reach {
            held_to(reach, &mut project, &mut clusters);
        }
        project.gate.owned = owned;
        let mut cfg = ProjectConfig {
            project: ProjectSection {
                name: id.to_owned(),
                description: description.trim().to_owned(),
                goal: goal.trim().to_owned(),
                done_test: done_test.map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned),
                exclude_workers: self.shared.config.project.exclude_workers.clone(),
                ..project
            },
            clusters,
            roles: None,
            base_dir: dir.clone(),
            source: ProjectSource::File(path.clone()),
        };
        self.shared.config.validate_project_config(&mut cfg)?;
        let text = project_config_toml(&cfg)?;
        std::fs::create_dir_all(&dir)
            .map_err(|source| ProjectError::Config(ConfigError::Read { path: dir.clone(), source }))?;
        std::fs::write(&path, text)
            .map_err(|source| ProjectError::Config(ConfigError::Read { path: path.clone(), source }))?;
        self.shared.repos.init(id).await?;
        crate::brief::keep(&self.shared.store, id, brief).await?;
        let config_json =
            serde_json::to_string(&cfg).map_err(|_| ProjectError::Store(StoreError::Encode("project config")))?;
        let display = display_name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or(id);
        self.shared
            .store
            .upsert_project(NewProject {
                id,
                name: display,
                description: cfg.project.description.as_str(),
                config: &config_json,
            })
            .await?;
        self.state
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .insert(id.to_owned(), ProjectEntry::new(id, display, cfg));
        self.bump_changes();
        Ok(())
    }

    /// Applies display/config edits to a project. A live runtime blocks config-affecting edits
    /// (goal/done_test) so the running run's settings snapshot stays immutable.
    ///
    /// # Errors
    /// The project is missing, has a config error, is running a runtime and changes config, or
    /// validation/store write failed.
    pub async fn update_project(&self, id: &str, patch: ProjectPatch) -> Result<(), ProjectError> {
        let _turn = self.turn(id).await?;
        let entry = self.entry(id)?;
        if let Some(err) = &entry.error {
            return Err(ProjectError::BadRequest(format!("project `{id}` has a configuration error: {err}")));
        }
        let Some(config) = entry.config.clone() else {
            return Err(ProjectError::BadRequest(format!("project `{id}` has no configuration")));
        };
        let mut cfg = config.as_ref().clone();
        let display = patch.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned);
        let config_changed = patch.description.is_some() || patch.goal.is_some() || patch.done_test.is_some();
        if config_changed && entry.runtime.is_some() {
            return Err(ProjectError::Conflict("stop the project's run before editing its configuration".into()));
        }
        if let Some(desc) = &patch.description {
            cfg.project.description = desc.trim().to_owned();
        }
        if let Some(goal) = patch.goal.as_ref().or(patch.goal_of_brief.as_ref()) {
            cfg.project.goal = goal.trim().to_owned();
        }
        if let Some(done) = &patch.done_test {
            cfg.project.done_test = done.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned);
        }
        self.keep_config(id, display.unwrap_or_else(|| entry.name.clone()), cfg).await
    }

    /// Writes the settings `cfg` of a project down, under the name `display`. A run goes on with those it
    /// began with.
    pub(super) async fn keep_config(
        &self,
        id: &str,
        display: String,
        mut cfg: ProjectConfig,
    ) -> Result<(), ProjectError> {
        self.shared.config.validate_project_config(&mut cfg)?;
        if let Some(path) = cfg.source_path() {
            let text = project_config_toml(&cfg)?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|source| ProjectError::Config(ConfigError::Read { path: parent.to_path_buf(), source }))?;
            }
            std::fs::write(path, text)
                .map_err(|source| ProjectError::Config(ConfigError::Read { path: path.to_path_buf(), source }))?;
        } else {
            changed::keep(&self.shared.store, &self.shared.config.legacy_project_config(), &cfg).await?;
        }
        let config_json =
            serde_json::to_string(&cfg).map_err(|_| ProjectError::Store(StoreError::Encode("project config")))?;
        self.shared
            .store
            .upsert_project(NewProject {
                id,
                name: &display,
                description: cfg.project.description.as_str(),
                config: &config_json,
            })
            .await?;
        {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entries.get_mut(id) {
                entry.name = display;
                entry.description = cfg.project.description.clone();
                entry.config = Some(Arc::new(cfg));
            }
        }
        self.bump_changes();
        Ok(())
    }
}
