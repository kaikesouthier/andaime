//! The Playbooks page: the playbooks the run's clusters use, each with its live version. Skills have
//! a page of their own ([`super::skills`]).
//!
//! A version's hash is [`Playbook::version`]. Versions are not stored, so a playbook has one: the
//! text read from `andaime.toml`'s files at start (or the built-in one).

use crate::config::DEFAULT_PLAYBOOK;
use crate::panel::PanelState;
use andaime_agent::Playbook;
use serde::Serialize;

/// The name of the built-in playbook, for clusters that name none.
pub const BUILT_IN: &str = "default";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlaybookVersion {
    /// The first 8 hex digits of the text's FNV-1a hash.
    pub hash: String,
    /// When the controller first saw it.
    pub at: i64,
    /// Its size, as the context bars count it.
    pub tokens: u32,
    /// Where it came from.
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlaybookInfo {
    /// The file's stem; `default` for the built-in one.
    pub name: String,
    /// The hash agents get now.
    pub live: String,
    /// The names of the clusters that use it.
    pub clusters: Vec<String>,
    /// Newest first, the live one among them.
    pub versions: Vec<PlaybookVersion>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ImprovePage {
    pub playbooks: Vec<PlaybookInfo>,
}

/// One version's text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlaybookText {
    pub name: String,
    pub hash: String,
    pub text: String,
}

/// A playbook the run uses, under the name the page gives it, and the clusters using it.
struct InUse {
    name: String,
    playbook: Playbook,
    clusters: Vec<String>,
}

/// The run's playbooks in the clusters' order. Two files with one stem but different texts are
/// told apart by the first cluster of the second: `build (store)`.
fn in_use(st: &PanelState, project: &str) -> Vec<InUse> {
    let Some(ctx) = st.projects.run_ctx(project) else { return Vec::new() };
    let config = st.overview.config();
    let project_config = st.projects.project_config(project);
    let clusters = project_config.as_ref().map_or(config.clusters.as_slice(), |c| c.clusters.as_slice());
    let mut out: Vec<InUse> = Vec::new();
    for c in &ctx.settings.clusters {
        let cluster = clusters.iter().find(|k| k.id == c.id).map_or_else(|| c.id.clone(), |k| k.name.clone());
        let same = |u: &InUse| u.playbook.name == c.playbook.name && u.playbook.text == c.playbook.text;
        if let Some(u) = out.iter_mut().find(|u| same(u)) {
            u.clusters.push(cluster);
            continue;
        }
        let taken = out.iter().any(|u| u.name == c.playbook.name);
        let name = if taken { format!("{} ({})", c.playbook.name, c.id) } else { c.playbook.name.clone() };
        out.push(InUse { name, playbook: c.playbook.clone(), clusters: vec![cluster] });
    }
    out
}

/// The name the page gives the project's standards.
const STANDARDS: &str = "standards (project)";

/// The page now; empty without a run.
#[must_use]
pub fn page(st: &PanelState, project: &str) -> ImprovePage {
    let mut playbooks: Vec<PlaybookInfo> = in_use(st, project)
        .into_iter()
        .map(|u| {
            let built_in = u.playbook.name == BUILT_IN && u.playbook.text == DEFAULT_PLAYBOOK;
            let version = PlaybookVersion {
                hash: u.playbook.version(),
                at: st.pages.loaded_at(),
                tokens: andaime_agent::tokens(&u.playbook.text),
                note: if built_in { "built in" } else { "from andaime.toml" }.to_owned(),
            };
            let live = version.hash.clone();
            PlaybookInfo { name: u.name, live, clusters: u.clusters, versions: vec![version] }
        })
        .collect();
    if let Some(ctx) = st.projects.run_ctx(project)
        && let Some(standards) = &ctx.settings.standards
    {
        let live = standards.version();
        let tokens = andaime_agent::tokens(&standards.text);
        let version = PlaybookVersion {
            hash: live.clone(),
            at: st.pages.loaded_at(),
            tokens,
            note: "from andaime.toml".to_owned(),
        };
        let clusters = playbooks.iter().flat_map(|p| p.clusters.clone()).collect();
        playbooks.push(PlaybookInfo { name: STANDARDS.to_owned(), live, clusters, versions: vec![version] });
    }
    ImprovePage { playbooks }
}

/// The text of the playbook `name` at version `hash`, if the run has it.
#[must_use]
pub fn text(st: &PanelState, project: &str, name: &str, hash: &str) -> Option<PlaybookText> {
    let mut found = in_use(st, project).into_iter().find(|u| u.name == name).map(|u| u.playbook);
    if let (None, Some(ctx)) = (&found, st.projects.run_ctx(project)) {
        found = ctx.settings.standards.clone().filter(|_| name == STANDARDS);
    }
    let text = found.filter(|p| p.version() == hash)?.text;
    Some(PlaybookText { name: name.to_owned(), hash: hash.to_owned(), text })
}
