//! The Skills page: how good work of each kind is done, which work had it, and how that went.
//!
//! The panel asks for it when somebody looks at it; it is never pushed. What it counts comes from
//! one walk over all tasks ([`Store::skill_uses`](andaime_store::Store::skill_uses)), which every
//! viewer shares for a while. Each then sees the sum over the projects whose tasks they may read.
//!
//! The numbers tell how work went, not what a skill did for it: hard work comes with other skills
//! than easy work does.

use crate::auth::{Permission, Principal, authorize};
use crate::pages::PageError;
use crate::panel::PanelState;
use crate::run::skills::{KnownSkills, OnMain, Skill, built_in, on_main_of};
use andaime_store::{SKILL_TASKS, SkillCount, SkillUse, TaskState, now_ms};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

pub use crate::run::skills::{Comes, Part};

/// How long what was counted is shown before it is counted again.
const KEPT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillsPage {
    /// When the tasks were counted.
    pub at: i64,
    /// Over how many projects.
    pub projects: usize,
    /// By name.
    pub skills: Vec<SkillInfo>,
}

/// How work went that had a skill, or one version of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Went {
    pub tasks: usize,
    /// Of `tasks`, those whose agent opened it; the others came with it.
    pub opened: usize,
    /// Of `tasks`, those that are on main, and of these, those that were sent back at least once.
    pub landed: usize,
    pub sent_back: usize,
    /// When one of the tasks last changed; `None` without any.
    pub last_at: Option<i64>,
}

impl From<SkillCount> for Went {
    fn from(c: SkillCount) -> Self {
        Self { tasks: c.tasks, opened: c.opened, landed: c.landed, sent_back: c.sent_back, last_at: c.last_at }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillInfo {
    pub name: String,
    pub about: String,
    /// It is the project's; the others come with Andaime.
    pub own: bool,
    pub comes: Comes,
    /// The files it comes with, for [`Comes::Files`].
    pub patterns: Vec<String>,
    pub version: String,
    /// The names of its parts.
    pub parts: Vec<String>,
    pub went: Went,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillVersion {
    pub version: String,
    pub went: Went,
}

/// A task that had the skill.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillWork {
    pub project: String,
    pub id: String,
    pub title: String,
    pub state: TaskState,
    pub at: i64,
    pub opened: bool,
    pub sent_back: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillDetail {
    pub skill: SkillInfo,
    pub text: String,
    pub parts: Vec<Part>,
    /// The one agents get now first, then those of the latest work.
    pub versions: Vec<SkillVersion>,
    /// The latest first.
    pub recent: Vec<SkillWork>,
}

/// What all viewers share: how the work with each skill went in every project, and the skills of
/// each project's main.
struct Counted {
    since: Instant,
    at: i64,
    uses: Vec<SkillUse>,
    main: BTreeMap<String, Arc<OnMain>>,
}

/// The last count. Who asks while it is made waits for it.
#[derive(Default)]
pub(super) struct Memory(tokio::sync::Mutex<Option<Arc<Counted>>>);

impl Memory {
    async fn counted(&self, st: &PanelState) -> Result<Arc<Counted>, PageError> {
        let mut last = self.0.lock().await;
        if let Some(counted) = last.as_ref().filter(|c| c.since.elapsed() < KEPT) {
            return Ok(Arc::clone(counted));
        }
        let uses = st.store.skill_uses().await?;
        let mut main = BTreeMap::new();
        for id in st.projects.ids() {
            // One that does not run has its skills in its repository all the same.
            let (ctx, none) = (st.projects.run_ctx(&id), KnownSkills::default());
            let known = ctx.as_ref().map_or(&none, |ctx| &ctx.known.skills);
            main.insert(id.clone(), on_main_of(&st.repos, &id, known).await);
        }
        let counted = Arc::new(Counted { since: Instant::now(), at: now_ms(), uses, main });
        *last = Some(Arc::clone(&counted));
        Ok(counted)
    }
}

/// The page's data as one viewer may see it from one project.
struct View<'a> {
    counted: &'a Counted,
    project: &'a str,
    /// The projects whose tasks the viewer may read.
    projects: Vec<&'a str>,
}

impl<'a> View<'a> {
    fn new(counted: &'a Counted, principal: &Principal, project: &'a str) -> Self {
        let may = |id: &&str| authorize(principal, Permission::TaskRead, Some(id)).is_ok();
        Self { counted, project, projects: counted.main.keys().map(String::as_str).filter(may).collect() }
    }

    fn skills(&self) -> Vec<Arc<Skill>> {
        self.counted.main.get(self.project).map_or_else(|| built_in().to_vec(), |main| main.skills.clone())
    }

    /// The work that had `skill`. A project's own counts there alone. One of Andaime counts
    /// everywhere, but not where a project has its own in its place: work there had another text.
    fn uses(&self, skill: &Skill) -> Vec<&'a SkillUse> {
        let replaced = |project: &str| {
            self.counted.main.get(project).is_some_and(|m| m.skills.iter().any(|s| s.own && s.name == skill.name))
        };
        let counts = |project: &str| {
            self.projects.contains(&project) && if skill.own { project == self.project } else { !replaced(project) }
        };
        self.counted.uses.iter().filter(|u| u.skill == skill.name && counts(&u.project)).collect()
    }

    fn info(&self, skill: &Skill) -> SkillInfo {
        let mut all = SkillCount::default();
        self.uses(skill).iter().for_each(|used| all.add(&used.all));
        let (comes, patterns) = skill.comes();
        SkillInfo {
            name: skill.name.clone(),
            about: skill.about.clone(),
            own: skill.own,
            comes,
            patterns: patterns.to_vec(),
            version: skill.version.clone(),
            parts: skill.parts.iter().map(|p| p.name.clone()).collect(),
            went: all.into(),
        }
    }

    fn versions(&self, skill: &Skill) -> Vec<SkillVersion> {
        let mut counts: HashMap<&str, SkillCount> = HashMap::from([(skill.version.as_str(), SkillCount::default())]);
        for (version, count) in self.uses(skill).into_iter().flat_map(|used| &used.versions) {
            counts.entry(version).or_default().add(count);
        }
        let mut versions: Vec<SkillVersion> = counts
            .into_iter()
            .map(|(version, count)| SkillVersion { version: version.to_owned(), went: count.into() })
            .collect();
        versions.sort_by_key(|v| (v.version != skill.version, std::cmp::Reverse(v.went.last_at), v.version.clone()));
        versions
    }

    fn recent(&self, skill: &Skill) -> Vec<SkillWork> {
        let work = |used: &'a SkillUse| {
            used.last.iter().map(|t| SkillWork {
                project: used.project.clone(),
                id: t.id.clone(),
                title: t.title.clone(),
                state: t.state,
                at: t.at,
                opened: t.opened,
                sent_back: t.sent_back,
            })
        };
        let mut recent: Vec<SkillWork> = self.uses(skill).into_iter().flat_map(work).collect();
        recent.sort_by_key(|t| std::cmp::Reverse(t.at));
        recent.truncate(SKILL_TASKS);
        recent
    }
}

/// The page as `principal` may see it from `project`.
///
/// # Errors
/// The store failed.
pub async fn page(st: &PanelState, principal: &Principal, project: &str) -> Result<SkillsPage, PageError> {
    let counted = st.pages.skills().counted(st).await?;
    let view = View::new(&counted, principal, project);
    let mut skills: Vec<SkillInfo> = view.skills().iter().map(|s| view.info(s)).collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(SkillsPage { at: counted.at, projects: view.projects.len(), skills })
}

/// The skill `name` as `principal` may see it from `project`; `None` when there is none.
///
/// # Errors
/// The store failed.
pub async fn detail(
    st: &PanelState,
    principal: &Principal,
    project: &str,
    name: &str,
) -> Result<Option<SkillDetail>, PageError> {
    let counted = st.pages.skills().counted(st).await?;
    let view = View::new(&counted, principal, project);
    Ok(view.skills().iter().find(|s| s.name == name).map(|skill| SkillDetail {
        skill: view.info(skill),
        text: skill.text.clone(),
        parts: skill.parts.clone(),
        versions: view.versions(skill),
        recent: view.recent(skill),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_store::SkillTask;

    fn count(tasks: usize, landed: usize, sent_back: usize, last_at: i64) -> SkillCount {
        SkillCount { tasks, opened: 0, landed, sent_back, last_at: Some(last_at) }
    }

    fn used(project: &str, skill: &str, versions: &[(&str, SkillCount)]) -> SkillUse {
        let mut all = SkillCount::default();
        versions.iter().for_each(|(_, count)| all.add(count));
        let last = all.last_at.map(|at| SkillTask {
            id: format!("{project}-1"),
            title: "Mend it".into(),
            state: TaskState::Merged,
            at,
            opened: false,
            sent_back: false,
        });
        SkillUse {
            project: project.into(),
            skill: skill.into(),
            all,
            versions: versions.iter().map(|(version, count)| ((*version).to_owned(), *count)).collect(),
            last: last.into_iter().collect(),
        }
    }

    /// Three projects: `shop` has a backend skill of its own, `blog` and `docs` have Andaime's.
    fn counted() -> Counted {
        let own = "---\nname: backend\ndescription: Ours\n---\nAs we do it.";
        let own = BTreeMap::from([("backend/SKILL.md".to_owned(), own.as_bytes().to_vec())]);
        let main = |project: &str, own: &BTreeMap<String, Vec<u8>>| {
            (project.to_owned(), Arc::new(OnMain::new(project, "c1".into(), own, Vec::new())))
        };
        let live = built_in().iter().find(|s| s.name == "backend").unwrap().version.clone();
        Counted {
            since: Instant::now(),
            at: 9,
            uses: vec![
                used("shop", "backend", &[("0000000a", count(7, 7, 7, 50))]),
                used("blog", "backend", &[("0000000b", count(3, 2, 1, 40)), (&live, count(2, 1, 0, 20))]),
                used("docs", "backend", &[("0000000b", count(1, 1, 1, 45)), ("0000000c", count(1, 0, 0, 10))]),
                used("gone", "backend", &[("0000000b", count(90, 90, 90, 99))]),
            ],
            main: BTreeMap::from([main("shop", &own), main("blog", &BTreeMap::new()), main("docs", &BTreeMap::new())]),
        }
    }

    fn skill(view: &View<'_>) -> Arc<Skill> {
        view.skills().into_iter().find(|s| s.name == "backend").unwrap()
    }

    #[test]
    fn a_skill_counts_where_its_text_was_read() {
        let counted = counted();
        let view =
            |project, projects: &[&'static str]| View { counted: &counted, project, projects: projects.to_vec() };
        let went = |view: &View<'_>| {
            let went = view.info(&skill(view)).went;
            (went.tasks, went.landed, went.sent_back)
        };
        let blog = view("blog", &["blog", "docs", "shop"]);
        assert_eq!(went(&blog), (7, 4, 2), "not where another text stands in for it, nor in a project that is gone");
        assert_eq!(went(&view("blog", &["blog"])), (5, 3, 1), "nothing of a project the viewer may not see");
        let shop = view("shop", &["blog", "docs", "shop"]);
        assert!(shop.info(&skill(&shop)).own);
        assert_eq!(went(&shop), (7, 7, 7), "a project's own counts there alone");

        let backend = skill(&blog);
        let versions = blog.versions(&backend);
        let names: Vec<&str> = versions.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(names, [backend.version.as_str(), "0000000b", "0000000c"], "today's first, then the latest work");
        assert_eq!((versions[1].went.tasks, versions[1].went.sent_back), (4, 2));
        let recent: Vec<String> = blog.recent(&backend).into_iter().map(|t| t.id).collect();
        assert_eq!(recent, ["docs-1", "blog-1"]);
    }

    #[test]
    fn a_project_nobody_knows_has_the_skills_of_andaime() {
        let counted = counted();
        let view = View { counted: &counted, project: "new", projects: Vec::new() };
        assert_eq!(view.skills().len(), built_in().len());
        assert_eq!(view.info(&skill(&view)).went, Went::default());
        assert_eq!(view.versions(&skill(&view)).len(), 1, "the one agents get is always there");
    }
}
