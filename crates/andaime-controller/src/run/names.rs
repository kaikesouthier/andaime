//! What the agents of a run are called. An agent's name is its key everywhere: its sessions, its
//! calls, its folder and its container hang on it, and one controller runs many projects on the same
//! workers. So each project has its own prefix, settled once ([`andaime_store::Store::agent_prefix`]),
//! and only one has the plain names. A part of a run asks [`Names`] what an agent is called, never
//! the plain names below; where a role is what is meant, it compares the role.

use super::plan::MAX_PLANNERS;
use andaime_agent::Role;

/// The plain name of the agent that watches a run.
pub const OVERSEER: &str = "overseer";
/// The plain name of the first planner. A hold on it holds all of them.
pub const PLANNER: &str = "master-plan";
/// The plain name of the agent that keeps the owner's desk.
pub const DESK: &str = "desk";
/// The plain name of the auditor of the merge gate.
const AUDITOR: &str = "master-audit";
/// The plain name the reads of the masters go by.
const MASTER_READS: &str = "master-reads";
/// The plain name what lands research without the gate goes by.
const LANDER: &str = "research-landing";

/// The names of one project's agents.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Names {
    prefix: String,
}

impl Names {
    /// The names behind `prefix`: empty for the project with the plain ones.
    #[must_use]
    pub fn new(prefix: impl Into<String>) -> Self {
        Self { prefix: prefix.into() }
    }

    /// What the project calls the agent that is plainly `name`.
    #[must_use]
    pub fn of(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }

    /// The plain name of `id`, if it can be an agent of this project.
    #[must_use]
    pub fn plain<'a>(&self, id: &'a str) -> Option<&'a str> {
        let name = id.strip_prefix(&self.prefix)?;
        (!name.is_empty() && !name.contains(andaime_store::PROJECT_SEPARATOR)).then_some(name)
    }

    /// The full name of the agent a caller means by `id`: the plain name of one of this project's
    /// does too, where the project is known.
    #[must_use]
    pub fn called(&self, id: &str) -> String {
        if id.contains(andaime_store::PROJECT_SEPARATOR) { id.to_owned() } else { self.of(id) }
    }

    #[must_use]
    pub fn overseer(&self) -> String {
        self.of(OVERSEER)
    }

    #[must_use]
    pub fn desk(&self) -> String {
        self.of(DESK)
    }

    #[must_use]
    pub fn auditor(&self) -> String {
        self.of(AUDITOR)
    }

    #[must_use]
    pub(crate) fn master_reads(&self) -> String {
        self.of(MASTER_READS)
    }

    #[must_use]
    pub(crate) fn lander(&self) -> String {
        self.of(LANDER)
    }

    /// The `index`th planner, from 1: `master-plan`, then `master-plan-2`, ...
    #[must_use]
    pub fn planner(&self, index: usize) -> String {
        if index <= 1 { self.of(PLANNER) } else { format!("{}{PLANNER}-{index}", self.prefix) }
    }

    /// Which planner `id` is, if it is one of this project's.
    #[must_use]
    pub fn planner_index(&self, id: &str) -> Option<usize> {
        let rest = self.plain(id)?.strip_prefix(PLANNER)?;
        if rest.is_empty() {
            return Some(1);
        }
        let n: usize = rest.strip_prefix('-')?.parse().ok()?;
        (2..=MAX_PLANNERS).contains(&n).then_some(n)
    }

    /// What goes before the number in the names of a cluster's agents: `builder`.
    #[must_use]
    pub fn crew(&self, role: Role) -> String {
        self.of(role.prefix())
    }

    /// The `n`th agent of a cluster's role: `builder-01`.
    #[must_use]
    pub fn worker_agent(&self, role: Role, n: u32) -> String {
        format!("{}-{n:02}", self.crew(role))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_says_which_project_it_is_of() {
        let (plain, shop) = (Names::default(), Names::new("shop_"));
        assert_eq!((plain.overseer().as_str(), shop.overseer().as_str()), ("overseer", "shop_overseer"));
        assert_eq!(shop.worker_agent(Role::Builder, 3), "shop_builder-03");
        assert_eq!(plain.worker_agent(Role::Builder, 3), "builder-03");
        assert_eq!(shop.plain("shop_builder-03"), Some("builder-03"));
        for other in ["builder-03", "shop-2_builder-03", "shop_", "a_shop_builder-03"] {
            assert_eq!(shop.plain(other), None, "{other}");
        }
        assert_eq!(plain.plain("builder-03"), Some("builder-03"));
        assert_eq!(plain.plain("shop_builder-03"), None);
        assert_eq!(shop.called("builder-03"), "shop_builder-03");
        assert_eq!(shop.called("shop_builder-03"), "shop_builder-03");
        assert_eq!(plain.called("builder-03"), "builder-03");
    }

    #[test]
    fn planners_are_told_apart_by_number_and_project() {
        for names in [Names::default(), Names::new("shop_")] {
            for n in 1..=MAX_PLANNERS {
                assert_eq!(names.planner_index(&names.planner(n)), Some(n));
            }
            for other in ["master-plan-1", "master-plan-9", "master-plan-x", "master-planner", "overseer"] {
                assert_eq!(names.planner_index(&names.of(other)), None, "{other}");
            }
            assert_eq!(names.planner_index("other_master-plan"), None);
        }
        assert_eq!(Names::new("shop_").planner_index("master-plan"), None);
    }

    /// The longest name of the longest project fits what a worker takes, the ones of the release
    /// before too.
    #[test]
    fn the_longest_name_is_one_a_worker_takes() {
        let names = Names::new(format!("{}-999{}", "x".repeat(32), andaime_store::PROJECT_SEPARATOR));
        let longest = [names.lander(), names.planner(MAX_PLANNERS), names.of("frontend-designer-999")];
        for name in longest {
            assert!(name.len() <= 64, "{name}");
            assert!(name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)), "{name}");
        }
    }
}
