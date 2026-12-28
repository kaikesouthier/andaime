//! A project tied to the AI servers it names: nothing of it goes to another one, whatever the role, also when
//! those are full or away. It waits then.

use crate::config::{ModelRef, RoleSection, RolesSection};
use std::sync::Arc;

/// The servers and models a project's texts may go to (`[project] ai_only`). A name is that of a provider, or of a
/// model wherever it runs. Without any the project is tied to none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tie(Arc<[String]>);

impl Tie {
    #[must_use]
    pub fn to(names: &[String]) -> Self {
        Self(names.into())
    }

    /// Whether texts may go to `model` at `provider`.
    #[must_use]
    pub fn allows(&self, provider: &str, model: &str) -> bool {
        self.0.is_empty() || self.0.iter().any(|name| name == provider || name == model)
    }

    /// The names, for a message.
    #[must_use]
    pub fn names(&self) -> String {
        self.0.join(", ")
    }

    /// `roles` with what the tie allows and nothing else. A role that has none of it works with the agents'
    /// models, or else with the first that any role has.
    #[must_use]
    pub fn hold(&self, roles: RolesSection) -> RolesSection {
        if self.0.is_empty() {
            return roles;
        }
        let RolesSection { overseer, desk, master, planner, audit, watchdog, worker } = roles;
        let order = [&worker, &audit, &planner, &master, &overseer, &desk, &watchdog];
        let usual = order.into_iter().flatten().find_map(|role| self.held(role));
        let role = |role: Option<RoleSection>, rescues: bool| {
            let role = role?;
            self.held(&role).or_else(|| {
                let usual = usual.clone()?;
                // Not every role takes one.
                Some(RoleSection { rescue: usual.rescue.filter(|_| rescues), ..usual })
            })
        };
        RolesSection {
            overseer: role(overseer, false),
            desk: role(desk, false),
            master: role(master, true),
            planner: role(planner, true),
            audit: role(audit, true),
            watchdog: role(watchdog, false),
            worker: role(worker, true),
        }
    }

    /// What is left of `role`: its first model that is allowed is its main one then.
    fn held(&self, role: &RoleSection) -> Option<RoleSection> {
        let allowed = |route: &ModelRef| self.allows(&route.provider, &route.model);
        let mut routes = std::iter::once(role.main()).chain(role.pool.iter().cloned()).filter(allowed);
        let mut fallback = role.fallback.clone().filter(allowed);
        let mut rescue = role.rescue.clone().filter(allowed);
        let main = routes.next().or_else(|| fallback.take()).or_else(|| rescue.take())?;
        Some(RoleSection {
            provider: main.provider,
            model: main.model,
            pool: routes.collect(),
            fallback,
            rescue,
            choices: Vec::new(),
            allow_budgeted: role.allow_budgeted,
        })
    }

    /// The first name that is of no server and no model of `roles`, and those there are.
    #[must_use]
    pub fn unknown(&self, roles: &RolesSection) -> Option<(String, String)> {
        let RolesSection { overseer, desk, master, planner, audit, watchdog, worker } = roles;
        let all = [worker, audit, planner, master, overseer, desk, watchdog];
        let routes: Vec<ModelRef> = (all.into_iter().flatten())
            .flat_map(|role| {
                let more = role.pool.iter().chain(&role.fallback).chain(&role.rescue).cloned();
                std::iter::once(role.main()).chain(more).collect::<Vec<_>>()
            })
            .collect();
        let there = |name: &String| routes.iter().any(|route| route.provider == *name || route.model == *name);
        let name = self.0.iter().find(|name| !there(name))?;
        let mut names: Vec<String> = routes.iter().map(|r| format!("{} ({})", r.provider, r.model)).collect();
        names.sort();
        names.dedup();
        Some((name.clone(), names.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(routes: &[(&str, &str)], fallback: Option<(&str, &str)>) -> RoleSection {
        let route = |(provider, model): (&str, &str)| ModelRef { provider: provider.into(), model: model.into() };
        let mut routes = routes.iter().copied().map(route);
        let main = routes.next().unwrap();
        RoleSection {
            provider: main.provider,
            model: main.model,
            pool: routes.collect(),
            fallback: fallback.map(route),
            rescue: None,
            choices: Vec::new(),
            allow_budgeted: false,
        }
    }

    fn roles() -> RolesSection {
        RolesSection {
            overseer: Some(role(&[("paid", "clever"), ("bulk", "big"), ("spare", "small")], None)),
            audit: Some(role(&[("bulk", "big"), ("paid", "clever")], None)),
            worker: Some(role(&[("own", "quick"), ("bulk", "big")], Some(("bulk", "other")))),
            ..RolesSection::default()
        }
    }

    fn to(names: &[&str]) -> Tie {
        Tie::to(&names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn every_role_stays_with_what_is_named() {
        assert_eq!(to(&[]).hold(roles()), roles(), "tied to none");
        let one = to(&["own"]).hold(roles());
        let own = Some(role(&[("own", "quick")], None));
        assert_eq!(
            (&one.overseer, &one.audit, &one.worker),
            (&own, &own, &own),
            "whoever steers and looks through it too"
        );
        assert_eq!((&one.master, &one.desk), (&None, &None), "a role that is not set stays so");

        // By the model, and by the server with all its models.
        let two = to(&["big", "spare"]).hold(roles());
        assert_eq!(two.overseer, Some(role(&[("bulk", "big"), ("spare", "small")], None)));
        assert_eq!(
            (two.audit, two.worker),
            (Some(role(&[("bulk", "big")], None)), Some(role(&[("bulk", "big")], None)))
        );
        assert_eq!(to(&["bulk"]).hold(roles()).worker, Some(role(&[("bulk", "big")], Some(("bulk", "other")))));
        assert_eq!(to(&["other"]).hold(roles()).worker, Some(role(&[("bulk", "other")], None)));
        // One that only another role has.
        assert_eq!(to(&["spare"]).hold(roles()).worker, Some(role(&[("spare", "small")], None)));
    }

    #[test]
    fn a_name_that_is_nowhere_is_named_with_those_there_are() {
        assert_eq!(to(&["own", "small", "bulk"]).unknown(&roles()), None);
        let (name, there) = to(&["own", "typo"]).unknown(&roles()).unwrap();
        assert_eq!(name, "typo");
        assert_eq!(there, "bulk (big), bulk (other), own (quick), paid (clever), spare (small)");
        assert!(
            to(&["own"]).allows("own", "x") && to(&["x"]).allows("own", "x") && !to(&["own"]).allows("bulk", "big")
        );
    }
}
