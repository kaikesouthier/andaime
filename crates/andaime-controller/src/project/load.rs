//! Reads the projects when the controller starts: the one in its own settings, those in files of their
//! own, and what the store kept of each.

use super::{ProjectEntry, ProjectError, ProjectRegistry, RegistryState, Shared, changed};
use crate::config::{Config, ConfigError, Env, ProjectConfig};
use crate::git::Repos;
use crate::hub::Hub;
use crate::run::model_hub::ModelHub;
use andaime_store::{NewProject, Store, StoreError};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast, watch};
use tokio_util::sync::CancellationToken;

impl ProjectRegistry {
    /// Builds the registry from the global config and the per-project files under
    /// `<data_dir>/projects/<id>/project.toml`. A bad per-project file becomes an `error`
    /// project instead of a startup failure; an id defined both inline and in a file is a
    /// startup error.
    ///
    /// # Errors
    /// A file project collides with the legacy inline project, the configured default project
    /// does not exist, or the project folder cannot be read.
    pub fn new(
        config: Arc<Config>,
        env: Arc<Env>,
        store: Store,
        hub: Arc<Hub>,
        repos: Arc<Repos>,
        models: Arc<ModelHub>,
        shutdown: CancellationToken,
    ) -> Result<Self, ProjectError> {
        let data_dir = config.controller.data_dir.clone();
        let legacy_id = config.project.name.clone();
        let inline = !config.names_no_project;
        let mut entries = BTreeMap::new();
        if inline {
            entries
                .insert(legacy_id.clone(), ProjectEntry::new(&legacy_id, &legacy_id, config.legacy_project_config()));
        }
        let mut load_error: Option<ProjectError> = None;
        let projects_dir = data_dir.join("projects");
        match std::fs::read_dir(&projects_dir) {
            Ok(read) => {
                let mut dirs: Vec<PathBuf> =
                    read.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_dir()).collect();
                dirs.sort();
                for dir in dirs {
                    let Some(folder) = dir.file_name().and_then(|n| n.to_str()).map(str::to_owned) else { continue };
                    let path = dir.join("project.toml");
                    if !path.is_file() {
                        continue;
                    }
                    let text = match std::fs::read_to_string(&path) {
                        Ok(t) => t,
                        Err(source) => {
                            let error = ConfigError::Read { path: path.clone(), source }.to_string();
                            entries.insert(folder.clone(), ProjectEntry::broken(&folder, String::new(), error));
                            continue;
                        }
                    };
                    let raw: ProjectConfig = match toml::from_str(&text) {
                        Ok(p) => p,
                        Err(e) => {
                            let error = ConfigError::Parse { path: path.clone(), message: e.to_string() }.to_string();
                            entries.insert(folder.clone(), ProjectEntry::broken(&folder, String::new(), error));
                            continue;
                        }
                    };
                    let declared = raw.project.name.clone();
                    if inline && declared == legacy_id {
                        load_error = Some(ProjectError::Collision(legacy_id.clone()));
                        break;
                    }
                    if declared != folder {
                        let error = format!(
                            "{path}: project.name `{declared}` must match its folder name `{folder}`",
                            path = path.display()
                        );
                        entries.insert(folder.clone(), ProjectEntry::broken(&folder, String::new(), error));
                        continue;
                    }
                    match config.parse_project_config_text(&path, &text) {
                        Ok(parsed) => {
                            entries.insert(folder.clone(), ProjectEntry::new(&folder, &folder, parsed));
                        }
                        Err(e) => {
                            let description = raw.project.description.clone();
                            entries.insert(folder.clone(), ProjectEntry::broken(&folder, description, e.to_string()));
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(ProjectError::Config(ConfigError::Read { path: projects_dir, source }));
            }
        }
        if let Some(err) = load_error {
            return Err(err);
        }
        let default = if let Some(id) = &config.controller.default_project {
            if !entries.contains_key(id) {
                return Err(ProjectError::BadRequest(format!(
                    "controller.default_project `{id}` is not a configured project"
                )));
            }
            Some(id.clone())
        } else {
            inline.then(|| legacy_id.clone())
        };
        let (changes, _) = watch::channel(0);
        let (events, _) = broadcast::channel(1024);
        Ok(Self {
            shared: Shared { config, env, store, hub, repos, models, data_dir, shutdown },
            state: RwLock::new(RegistryState { entries, legacy: inline.then_some(legacy_id), default }),
            creating: AsyncMutex::new(()),
            places: AsyncMutex::new(()),
            deleted: Notify::new(),
            changes,
            events,
        })
    }

    /// Ensures a row exists in the store for every configured project, updating its display
    /// name/description/config while keeping its lifecycle state (archive/pause) and creation
    /// time, and takes up its name, that state and whether the owner wants it running. Invalid file projects are
    /// registered under their folder id too so the switcher can show them.
    ///
    /// # Errors
    /// A store write failed.
    pub async fn sync_store(&self) -> Result<(), StoreError> {
        self.keep_unnamed().await?;
        self.recall_changes().await?;
        let entries: Vec<ProjectEntry> = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            state.entries.values().cloned().collect()
        };
        for entry in entries {
            let config_json = entry
                .config
                .as_ref()
                .and_then(|c| serde_json::to_string(c.as_ref()).ok())
                .unwrap_or_else(|| "{}".to_owned());
            let existing = self.shared.store.project(&entry.id).await?;
            let display = if let Some(row) = existing {
                if entry.id == entry.name || entry.name.is_empty() {
                    if row.name.is_empty() { entry.id.clone() } else { row.name }
                } else {
                    entry.name.clone()
                }
            } else if entry.name.is_empty() {
                entry.id.clone()
            } else {
                entry.name.clone()
            };
            let row = self
                .shared
                .store
                .upsert_project(NewProject {
                    id: &entry.id,
                    name: &display,
                    description: &entry.description,
                    config: &config_json,
                })
                .await?;
            // Its file has no name, and until here it was called by its folder.
            self.edit(&entry.id, |e| (e.name, e.state, e.wanted) = (row.name, row.state, row.wanted));
        }
        Ok(())
    }

    /// Gives the project in Andaime's own settings file what the owner changed of it ([`changed`]).
    async fn recall_changes(&self) -> Result<(), StoreError> {
        let Shared { config, store, .. } = &self.shared;
        let named = self.state.read().unwrap_or_else(PoisonError::into_inner).legacy.clone();
        let Some(id) = named else { return Ok(()) };
        let Some(mut settings) = changed::recall(store, &config.legacy_project_config()).await? else { return Ok(()) };
        if let Err(error) = config.validate_project_config(&mut settings) {
            tracing::warn!(project = id, %error, "what the owner changed is no longer possible; the settings file counts");
            return Ok(());
        }
        self.edit(&id, |entry| {
            entry.description.clone_from(&settings.project.description);
            entry.config = Some(Arc::new(settings));
        });
        Ok(())
    }

    /// The settings used to stand for a project of their own even when they name none. One that has had
    /// a run stays.
    async fn keep_unnamed(&self) -> Result<(), StoreError> {
        let Shared { config, store, .. } = &self.shared;
        let id = &config.project.name;
        if !config.names_no_project || self.contains(id) || store.project(id).await?.is_none() {
            return Ok(());
        }
        if store.open_run(id).await?.is_some() {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            state.entries.insert(id.clone(), ProjectEntry::new(id, id, config.legacy_project_config()));
            state.legacy = Some(id.clone());
        }
        Ok(())
    }
}
