//! `[roles]`: which model serves which role, and which ones step in.

mod rules;

use super::project::ProjectConfig;
use super::{Config, ConfigError, invalid};
use crate::run::ModelRole;
use crate::run::prove::critic;
use crate::run::tie::Tie;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// `[critic]`: who looks at what is finished before a project is done. The critic's own questions are
/// always asked.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CriticSection {
    /// The types of agents that each look at the whole product for one thing, by their keys. Without it
    /// all of them, also those that come with a later version; an empty list switches all off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub specialists: Option<Vec<String>>,
    /// Nobody looks for more than the goals ask: what a project says with `critic = false`.
    #[serde(skip)]
    pub nobody: bool,
}

impl CriticSection {
    /// Whether the type `key` is switched on.
    #[must_use]
    pub fn has(&self, key: &str) -> bool {
        !self.nobody && self.specialists.as_ref().is_none_or(|on| on.iter().any(|k| k == key))
    }

    pub(super) fn validate(&self) -> Result<(), ConfigError> {
        if let Some(key) = self.specialists.iter().flatten().find(|key| !critic::is_type(key)) {
            let why = format!("there is no `{key}`; there are {}", critic::types());
            return Err(invalid("critic.specialists", why));
        }
        Ok(())
    }
}

/// A provider and one of its models.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
}

/// The models of one kind of session: `{ provider = "<id>", model = "<model>" }`, with an
/// optional pool of more routes beside the primary, a fallback (while the model
/// is over its usage limit) and a rescue model for workers and masters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleSection {
    pub provider: String,
    pub model: String,
    /// More provider/model routes for this role, in order of preference. Those with the primary's
    /// model share its load. The others are overflow: each is used only while no route before it
    /// has a free stream, or all of them are blocked. Every entry must name a provider and model
    /// distinct from every other route of the role.
    #[serde(default)]
    pub pool: Vec<ModelRef>,
    #[serde(default)]
    pub fallback: Option<ModelRef>,
    #[serde(default)]
    pub rescue: Option<ModelRef>,
    /// For the workers: more models that a project may choose for its agents. Who does not name one gets none.
    #[serde(default)]
    pub choices: Vec<ModelRef>,
    /// Explicitly allow this role's main, fallback and pool routes on budgeted (paid) providers.
    /// Off by default: workers run only on the unbudgeted bulk provider. When on, every budgeted
    /// route still goes through its account's daily cap and usage accounting; a capped route is
    /// skipped in favor of an uncapped route of the pool. Master fallback/rescue budget rules are
    /// unchanged.
    #[serde(default)]
    pub allow_budgeted: bool,
}

impl RoleSection {
    /// The main model.
    #[must_use]
    pub fn main(&self) -> ModelRef {
        ModelRef { provider: self.provider.clone(), model: self.model.clone() }
    }

    /// The names of its models beside the fallback and the rescue, the main one first.
    #[must_use]
    pub fn models(&self) -> Vec<&str> {
        let mut names = vec![self.model.as_str()];
        for route in &self.pool {
            if !names.contains(&route.model.as_str()) {
                names.push(&route.model);
            }
        }
        names
    }
}

/// `[roles]`: which provider and model serves each kind of session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RolesSection {
    pub overseer: Option<RoleSection>,
    /// The owner's desk; the overseer's models when not set.
    pub desk: Option<RoleSection>,
    pub master: Option<RoleSection>,
    /// Planning sessions; the master's models when not set.
    pub planner: Option<RoleSection>,
    /// The gate audit lens; the master's models when not set.
    pub audit: Option<RoleSection>,
    pub watchdog: Option<RoleSection>,
    pub worker: Option<RoleSection>,
}

impl RolesSection {
    /// The models of `role`, if configured. `planner` and `audit` fall back to `master` so a
    /// configuration written before those roles existed keeps routing both to the master's
    /// provider, model, pool, fallback and rescue.
    #[must_use]
    pub fn get(&self, role: ModelRole) -> Option<&RoleSection> {
        match role {
            ModelRole::Overseer => self.overseer.as_ref(),
            ModelRole::Desk => self.desk.as_ref().or(self.overseer.as_ref()),
            ModelRole::Master => self.master.as_ref(),
            ModelRole::Planner => self.planner.as_ref().or(self.master.as_ref()),
            ModelRole::Audit => self.audit.as_ref().or(self.master.as_ref()),
            ModelRole::Watchdog => self.watchdog.as_ref(),
            ModelRole::Worker => self.worker.as_ref(),
        }
    }
}

/// Every primary model role, in order (the roles the settings and providers pages show).
pub const MODEL_ROLES: [ModelRole; 5] =
    [ModelRole::Overseer, ModelRole::Desk, ModelRole::Master, ModelRole::Watchdog, ModelRole::Worker];

/// The optional control roles that default to `master`'s routes unless configured under their
/// own key in `[roles]`.
pub const SPECIALIZED_CONTROL_ROLES: [ModelRole; 2] = [ModelRole::Planner, ModelRole::Audit];

/// A role's name in `[roles]`.
#[must_use]
pub fn role_key(role: ModelRole) -> &'static str {
    match role {
        ModelRole::Overseer => "overseer",
        ModelRole::Desk => "desk",
        ModelRole::Master => "master",
        ModelRole::Planner => "planner",
        ModelRole::Audit => "audit",
        ModelRole::Watchdog => "watchdog",
        ModelRole::Worker => "worker",
    }
}

impl Config {
    /// The effective `[roles]`: the global defaults with any per-project overrides applied.
    #[must_use]
    pub fn merged_roles(&self, overrides: Option<&RolesSection>) -> RolesSection {
        let mut roles = self.roles.clone();
        if let Some(o) = overrides {
            if o.overseer.is_some() {
                roles.overseer.clone_from(&o.overseer);
            }
            if o.desk.is_some() {
                roles.desk.clone_from(&o.desk);
            }
            if o.master.is_some() {
                roles.master.clone_from(&o.master);
            }
            if o.planner.is_some() {
                roles.planner.clone_from(&o.planner);
            }
            if o.audit.is_some() {
                roles.audit.clone_from(&o.audit);
            }
            if o.watchdog.is_some() {
                roles.watchdog.clone_from(&o.watchdog);
            }
            if o.worker.is_some() {
                roles.worker.clone_from(&o.worker);
            }
        }
        roles
    }

    /// Has the agents of `project` work with `models` and no other, whoever serves them: one name, or several
    /// with commas between them, the one to prefer first. They are among those `[roles.worker]` names, so a
    /// project cannot choose one the owner did not allow. Without a name they work like those of every project:
    /// with all of them but its `choices`.
    ///
    /// # Errors
    /// One of them is not among those.
    pub fn works_with(&self, project: &mut ProjectConfig, models: &str) -> Result<(), String> {
        let usual = self.roles.worker.as_ref().ok_or("no model is set for agents")?;
        let mut keep = |own: Option<RoleSection>| {
            let roles = RolesSection { worker: own, ..project.roles.take().unwrap_or_default() };
            project.roles = Some(roles).filter(|roles| *roles != RolesSection::default());
        };
        if models.trim().is_empty() {
            keep(None);
            return Ok(());
        }
        let mut there = vec![usual.main()];
        there.extend(usual.pool.iter().chain(&usual.fallback).chain(&usual.choices).cloned());
        let names: BTreeSet<&str> = there.iter().map(|route| route.model.as_str()).collect();
        let mut routes: Vec<ModelRef> = Vec::new();
        for model in models.split(',').map(str::trim) {
            if !names.contains(model) {
                let names: Vec<&str> = names.iter().copied().collect();
                return Err(format!("agents cannot work with `{model}`: the settings allow {}", names.join(", ")));
            }
            let named = there.iter().filter(|route| route.model == model && !routes.contains(route)).cloned();
            routes.extend(named.collect::<Vec<_>>());
        }
        let mut routes = routes.into_iter();
        let first = routes.next().ok_or("no model is named")?;
        keep(Some(RoleSection {
            provider: first.provider,
            model: first.model,
            pool: routes.collect(),
            fallback: None,
            rescue: None,
            choices: Vec::new(),
            allow_budgeted: usual.allow_budgeted,
        }));
        Ok(())
    }

    /// The models of each role of `p`: the controller's, with those the project sets itself in their place,
    /// and only what it is tied to.
    #[must_use]
    pub fn roles_of(&self, p: &ProjectConfig) -> RolesSection {
        Tie::to(&p.project.ai_only).hold(self.merged_roles(p.roles.as_ref()))
    }

    pub(super) fn validate_roles(&self) -> Result<(), ConfigError> {
        self.validate_roles_for(&self.roles)
    }
}

/// Refuses `project.ai_only` when it leaves none of the worker routes a project names for itself
/// (`project.roles.worker`, as [`Config::works_with`] sets it). [`Tie::hold`] would otherwise give its
/// agents another role's model while the project still reports its own. A project that never named
/// its own worker model keeps that fallback.
pub(super) fn validate_own_worker_tie(p: &ProjectConfig) -> Result<(), ConfigError> {
    if p.project.ai_only.is_empty() {
        return Ok(());
    }
    let Some(own) = p.roles.as_ref().and_then(|r| r.worker.as_ref()) else {
        return Ok(());
    };
    let tie = Tie::to(&p.project.ai_only);
    let main = own.main();
    let routes: Vec<&ModelRef> =
        std::iter::once(&main).chain(&own.pool).chain(own.fallback.iter()).chain(own.rescue.iter()).collect();
    if routes.iter().any(|route| tie.allows(&route.provider, &route.model)) {
        return Ok(());
    }
    let mut models: Vec<&str> = Vec::new();
    for route in routes {
        if !models.contains(&route.model.as_str()) {
            models.push(&route.model);
        }
    }
    Err(invalid(
        "project.ai_only",
        format!(
            "must allow the agents' model(s) `{}` that this project names for its workers: add one to \
             project.ai_only, or clear the project's worker model",
            models.join("`, `")
        ),
    ))
}

#[cfg(test)]
#[path = "roles_tests.rs"]
mod tests;
