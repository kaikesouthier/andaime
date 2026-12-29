//! The skills there are for a project: Andaime's, and those the project keeps on its main.

use super::skill::{For, PARTS, Part, Skill};
use super::{BUILT_IN, LOOKED_AT, MAX_BYTES, MAX_TEXT, without_tests};
use crate::git::{MAIN, Repos};
use crate::run::RunCtx;
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

/// Where a project keeps its own.
const FOLDER: &str = ".agents/skills";

/// What a commit of the project's main says about skills. Every packet needs it, and to list all of a
/// repository for each would cost more than the rest of the packet.
#[derive(Debug, Default)]
pub(crate) struct OnMain {
    commit: String,
    /// Andaime's skills and the project's: one of the project's stands in for one with its name.
    pub skills: Vec<Arc<Skill>>,
    /// Those for files of which the project has none: a packet does not name them.
    pub(super) idle: HashSet<String>,
    /// Some of the project's files, from all of it.
    pub(super) sample: Vec<String>,
}

/// The last commit a run was asked about.
#[derive(Debug, Default)]
pub(crate) struct KnownSkills(Mutex<Arc<OnMain>>);

impl KnownSkills {
    pub(super) fn at(&self, commit: &str) -> Option<Arc<OnMain>> {
        let last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        (last.commit == commit).then(|| Arc::clone(&last))
    }

    fn keep(&self, found: &Arc<OnMain>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Arc::clone(found);
    }
}

impl OnMain {
    /// For the commit with the project's skill files `own` and all its files `names`.
    pub(crate) fn new(project: &str, commit: String, own: &BTreeMap<String, Vec<u8>>, names: Vec<String>) -> Self {
        let mut skills = BUILT_IN.clone();
        for (path, bytes) in own {
            let Some(folder) = path.strip_suffix("/SKILL.md").filter(|folder| !folder.contains('/')) else { continue };
            match Skill::read(&String::from_utf8_lossy(bytes), parts_of(project, folder, own), true) {
                Ok(skill) => {
                    skills.retain(|s| s.name != skill.name);
                    skills.push(Arc::new(skill));
                }
                Err(why) => tracing::warn!(%project, %path, %why, "a skill of the project cannot be used"),
            }
        }
        let none =
            |s: &&Arc<Skill>| matches!(&s.goes_with, For::Files(set, _) if !names.iter().any(|f| set.is_match(f)));
        let idle = skills.iter().filter(none).map(|s| s.name.clone()).collect();
        let files = without_tests(names);
        let every = files.len().div_ceil(LOOKED_AT).max(1);
        Self { commit, skills, idle, sample: files.into_iter().step_by(every).collect() }
    }
}

/// The parts of the skill in `folder`, of the project's skill files `own`.
fn parts_of(project: &str, folder: &str, own: &BTreeMap<String, Vec<u8>>) -> Vec<Part> {
    let below = format!("{folder}/{PARTS}");
    let mut parts = Vec::new();
    for (path, bytes) in own {
        let name = path.strip_prefix(&below).and_then(|file| file.strip_suffix(".md"));
        let Some(name) = name.filter(|name| !name.contains('/')) else { continue };
        if bytes.len() > MAX_TEXT {
            tracing::warn!(%project, %path, bytes = bytes.len(), "a part of a skill is too long to be used");
            continue;
        }
        parts.push(Part::read(name, &String::from_utf8_lossy(bytes)));
    }
    parts
}

/// What the main of the run's project says about skills now.
pub(super) async fn on_main(ctx: &RunCtx) -> Arc<OnMain> {
    on_main_of(&ctx.repos, &ctx.settings.project, &ctx.known.skills).await
}

/// What the main of `project` says about skills now; `known` is what was read of it last.
pub(crate) async fn on_main_of(repos: &Repos, project: &str, known: &KnownSkills) -> Arc<OnMain> {
    let read = async {
        let Some(main) = repos.rev(project, MAIN).await? else { return Ok(None) };
        if let Some(found) = known.at(&main) {
            return Ok(Some(found));
        }
        let own = repos.files(project, &main, FOLDER, MAX_BYTES).await?;
        let names = repos.names(project, &main, "").await?;
        let found = Arc::new(OnMain::new(project, main, &own, names));
        known.keep(&found);
        Ok(Some(found))
    };
    let found = read.await.unwrap_or_else(|error: crate::git::GitError| {
        tracing::warn!(%project, %error, "the project's skills could not be read");
        None
    });
    found.unwrap_or_else(|| Arc::new(OnMain::new(project, String::new(), &BTreeMap::new(), Vec::new())))
}
