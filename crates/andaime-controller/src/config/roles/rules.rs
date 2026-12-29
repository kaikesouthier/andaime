//! What `[roles]` must keep to: every route is there and named once, and paid ones are only where they may be.

use super::{MODEL_ROLES, ModelRef, RoleSection, RolesSection, SPECIALIZED_CONTROL_ROLES, role_key};
use crate::config::{Config, ConfigError, invalid};
use crate::run::ModelRole;

/// A role and its models, as its mistakes are named.
struct Named<'a> {
    role: ModelRole,
    name: &'static str,
    section: &'a RoleSection,
}

impl<'a> Named<'a> {
    fn new(role: ModelRole, section: &'a RoleSection) -> Self {
        Self { role, name: role_key(role), section }
    }

    /// The mistake that `route`, which stands at `key`, is another route of the role too.
    fn twice(&self, key: String, route: &ModelRef) -> ConfigError {
        let name = self.name;
        invalid(key, format!("`{}` / `{}` is already another route of role `{name}`", route.provider, route.model))
    }
}

/// The roles that have models. The planner and the audit only if they have their own: else they are the master's.
fn configured(roles: &RolesSection) -> Vec<Named<'_>> {
    let usual = MODEL_ROLES.into_iter().map(|role| (role, roles.get(role)));
    let special = SPECIALIZED_CONTROL_ROLES.into_iter().map(|role| {
        let own = match role {
            ModelRole::Planner => roles.planner.as_ref(),
            ModelRole::Audit => roles.audit.as_ref(),
            _ => None,
        };
        (role, own)
    });
    usual.chain(special).filter_map(|(role, section)| Some(Named::new(role, section?))).collect()
}

/// The providers of `routes`, which stand at `field` of `[roles.worker]`, each with its key.
fn of_worker<'a>(field: &'a str, routes: &'a [ModelRef]) -> impl Iterator<Item = (String, &'a String)> {
    routes.iter().enumerate().map(move |(i, r)| (format!("roles.worker.{field}[{i}]"), &r.provider))
}

impl Config {
    pub(in crate::config) fn validate_roles_for(&self, roles: &RolesSection) -> Result<(), ConfigError> {
        for role in configured(roles) {
            self.validate_model_ref(&format!("roles.{}", role.name), &role.section.main())?;
            self.validate_pool(&role)?;
            self.validate_choices(&role)?;
            self.validate_fallback(&role)?;
            self.validate_rescue(&role)?;
        }
        if let Some(worker) = &roles.worker {
            self.workers_cost_nothing(worker)?;
        }
        // A master-like role: the master, and an explicit planner or audit.
        for (role, section) in
            [(ModelRole::Master, &roles.master), (ModelRole::Planner, &roles.planner), (ModelRole::Audit, &roles.audit)]
        {
            if let Some(section) = section {
                self.masters_go_on_when_spent(&Named::new(role, section), roles.worker.is_some())?;
            }
        }
        Ok(())
    }

    fn validate_model_ref(&self, key: &str, r: &ModelRef) -> Result<(), ConfigError> {
        if !self.providers.contains_key(&r.provider) {
            return Err(invalid(format!("{key}.provider"), format!("there is no [providers.{}]", r.provider)));
        }
        if r.model.trim().is_empty() {
            return Err(invalid(format!("{key}.model"), "must name a model"));
        }
        Ok(())
    }

    fn validate_pool(&self, named: &Named<'_>) -> Result<(), ConfigError> {
        let r = named.section;
        for (i, route) in r.pool.iter().enumerate() {
            let key = format!("roles.{}.pool[{i}]", named.name);
            self.validate_model_ref(&key, route)?;
            let duplicate = *route == r.main()
                || r.fallback.as_ref() == Some(route)
                || r.rescue.as_ref() == Some(route)
                || r.pool.get(..i).is_some_and(|earlier| earlier.contains(route));
            if duplicate {
                return Err(named.twice(key, route));
            }
        }
        Ok(())
    }

    fn validate_choices(&self, named: &Named<'_>) -> Result<(), ConfigError> {
        let r = named.section;
        for (i, route) in r.choices.iter().enumerate() {
            let key = format!("roles.{}.choices[{i}]", named.name);
            if named.role != ModelRole::Worker {
                return Err(invalid(key, "only the worker role has models to choose from"));
            }
            self.validate_model_ref(&key, route)?;
            let first = r.choices.iter().position(|other| other == route);
            if first != Some(i) || *route == r.main() || r.pool.iter().chain(&r.fallback).any(|m| m == route) {
                return Err(named.twice(key, route));
            }
        }
        Ok(())
    }

    fn validate_fallback(&self, named: &Named<'_>) -> Result<(), ConfigError> {
        let Some(route) = &named.section.fallback else { return Ok(()) };
        let name = named.name;
        let key = format!("roles.{name}.fallback");
        self.validate_model_ref(&key, route)?;
        if self.is_budgeted(&route.provider) && !named.section.allow_budgeted {
            return Err(invalid(
                format!("{key}.provider"),
                format!("must not be on a budgeted (paid) provider unless roles.{name}.allow_budgeted = true"),
            ));
        }
        Ok(())
    }

    fn validate_rescue(&self, named: &Named<'_>) -> Result<(), ConfigError> {
        let Some(route) = &named.section.rescue else { return Ok(()) };
        let key = format!("roles.{}.rescue", named.name);
        if !matches!(named.role, ModelRole::Worker | ModelRole::Master | ModelRole::Planner | ModelRole::Audit) {
            return Err(invalid(key, "only the worker, master, planner and audit roles take rescue models"));
        }
        self.validate_model_ref(&key, route)?;
        if self.is_budgeted(&route.provider) {
            return Err(invalid(key, "the rescue model must not be on a budgeted (paid) provider"));
        }
        Ok(())
    }

    /// Workers run only on the bulk provider, on every route, unless the role explicitly opts
    /// in to budgeted providers: a worker turn on a paid account would spend its money and
    /// take the control roles' few streams. An opt-in still goes through the daily cap.
    fn workers_cost_nothing(&self, worker: &RoleSection) -> Result<(), ConfigError> {
        if worker.allow_budgeted {
            return Ok(());
        }
        let main = ("roles.worker".to_owned(), &worker.provider);
        let fallback = worker.fallback.iter().map(|f| ("roles.worker.fallback".to_owned(), &f.provider));
        let more = of_worker("pool", &worker.pool).chain(of_worker("choices", &worker.choices));
        for (key, provider) in std::iter::once(main).chain(fallback).chain(more) {
            if self.is_budgeted(provider) {
                return Err(invalid(
                    format!("{key}.provider"),
                    "must not be on a budgeted (paid) provider: workers run only on the bulk provider \
                     (set roles.worker.allow_budgeted = true to opt in)",
                ));
            }
        }
        Ok(())
    }

    /// A master-like role falls back when its own model is spent: when it is on a budgeted provider, its
    /// fallback and pool routes must not be spent with it. When its primary is unbudgeted, paid fallback/pool
    /// routes are allowed with the explicit opt-in and remain under their own daily caps.
    fn masters_go_on_when_spent(&self, named: &Named<'_>, has_workers: bool) -> Result<(), ConfigError> {
        let (name, master) = (named.name, named.section);
        let paid_primary = self.is_budgeted(&master.provider);
        if let Some(f) = &master.fallback
            && self.is_budgeted(&f.provider)
            && (paid_primary || !master.allow_budgeted)
        {
            return Err(invalid(
                format!("roles.{name}.fallback.provider"),
                "must not be on a budgeted (paid) provider: masters fall back to it when their budget is spent",
            ));
        }
        // A budgeted pool route is allowed only with the explicit opt-in: a capped
        // route is skipped in favor of the next pool route, so several separately
        // budgeted control routes (for example one DeepSeek key each) can share a pool
        // beside the unbudgeted overflow routes.
        if !master.allow_budgeted
            && let Some(i) = master.pool.iter().position(|p| self.is_budgeted(&p.provider))
        {
            return Err(invalid(
                format!("roles.{name}.pool[{i}].provider"),
                format!("must not be on a budgeted (paid) provider unless roles.{name}.allow_budgeted = true"),
            ));
        }
        if paid_primary && !has_workers {
            return Err(invalid(
                "roles.worker",
                "must be set: masters move to the worker model when their provider's budget is used up",
            ));
        }
        Ok(())
    }
}
