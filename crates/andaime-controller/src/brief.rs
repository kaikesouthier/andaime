//! The owner's brief: one text in plain words that says what the project is for.
//!
//! The store holds it, so that nothing that happens in a repository can change what the owner
//! asked for. Unless the owner wants it outside, `BRIEF.md` in the repository is a copy of it: the
//! first commit of a new project, and never any agent's to change ([`owned`]).

use crate::git::{GitError, MAIN, Repos, lies_in};
use crate::run::gate::GateControl;
use andaime_store::{Store, StoreError};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Its copy in the repository.
pub const FILE: &str = "BRIEF.md";
/// The longest brief, in bytes.
pub const MAX_BYTES: usize = 200 * 1024;
/// The most of a brief that becomes the project's goal, in characters: every planner reads that.
const GOAL_CHARS: usize = 1_200;
/// So often a main that moves meanwhile is tried again.
const MOVES: usize = 8;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Brief {
    pub text: String,
    /// Counts the owner's texts, from 1.
    pub version: u32,
    /// The owner keeps it out of the repository, or the repository had a `BRIEF.md` of its own.
    pub outside: bool,
    /// The `BRIEF.md` on main is the copy of this brief, or of the one before it.
    pub laid: bool,
    /// Nobody wrote a brief: this is the project's goal.
    pub from_goal: bool,
    /// The owner wants to see the list of outcomes before more than its first is worked on.
    pub show_first: bool,
    /// The project began with a repository that had work in it: no outcome has to be built before the others.
    pub stands: bool,
}

/// Why a brief was not taken.
#[derive(Debug, thiserror::Error)]
pub enum BriefError {
    #[error("{0}")]
    Bad(String),
    #[error("{0}")]
    Conflict(String),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

fn key(project: &str) -> String {
    format!("brief.{project}")
}

/// The brief of `project`, if it has one.
///
/// # Errors
/// The store failed.
pub async fn of(store: &Store, project: &str) -> Result<Option<Brief>, StoreError> {
    Ok(kept(store, project).await?.filter(|b| !b.text.is_empty()))
}

/// What is kept for `project`: for one that was made without a word, a brief without text.
async fn kept(store: &Store, project: &str) -> Result<Option<Brief>, StoreError> {
    let Some(text) = store.meta(&key(project)).await? else { return Ok(None) };
    serde_json::from_str(&text).map(Some).map_err(|_| StoreError::Encode("the brief"))
}

async fn save(store: &Store, project: &str, brief: &Brief) -> Result<(), StoreError> {
    let text = serde_json::to_string(brief).map_err(|_| StoreError::Encode("the brief"))?;
    store.set_meta(&key(project), &text).await
}

/// `text` as it is kept: with plain line ends and one at its end.
///
/// # Errors
/// It is empty, too long or no text.
pub fn check(text: &str) -> Result<String, String> {
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n");
    let text = text.trim();
    if text.is_empty() {
        return Err("the brief is empty: say in your own words what the product is for".into());
    }
    if text.len() > MAX_BYTES {
        return Err(format!("the brief holds {} KB; at most {} fit", text.len() / 1024, MAX_BYTES / 1024));
    }
    if text.contains('\0') {
        return Err("the brief is no text: give it as plain text or Markdown".into());
    }
    Ok(format!("{text}\n"))
}

/// The goal of a project with the brief `text`: all of a short one, or where a long one begins.
#[must_use]
pub fn goal(text: &str) -> String {
    let text = text.trim();
    let Some((most, _)) = text.char_indices().nth(GOAL_CHARS) else { return text.to_owned() };
    let head = text.get(..most).unwrap_or(text);
    let end = ["\n\n", "\n", ". ", " "].iter().find_map(|end| head.rfind(end).filter(|at| *at > most / 2));
    let head = head.get(..end.map_or(most, |at| at + 1)).unwrap_or(head).trim_end();
    format!("{head}\n\n(The owner's brief begins so. All of it is in {FILE}.)")
}

/// Keeps the first brief of a new project. Without text there is none yet: a goal that is set later
/// becomes it ([`follow_goal`]).
///
/// # Errors
/// The store failed.
pub async fn keep(store: &Store, project: &str, brief: Brief) -> Result<(), StoreError> {
    save(store, project, &Brief { version: 1, laid: false, ..brief }).await
}

/// Where nobody wrote a brief, the project's goal is it, also when that changes.
///
/// # Errors
/// The goal cannot be a brief, or the store failed.
pub(crate) async fn follow_goal(store: &Store, project: &str, goal: &str) -> Result<(), BriefError> {
    let Some(old) = kept(store, project).await?.filter(|b| b.from_goal) else { return Ok(()) };
    let text = if goal.trim().is_empty() { String::new() } else { check(goal).map_err(BriefError::Bad)? };
    if text != old.text {
        save(store, project, &Brief { text, version: old.version + 1, ..old }).await?;
    }
    Ok(())
}

/// The files of `project` that belong to its owner: no agent's change to one is merged.
///
/// # Errors
/// The store failed.
pub(crate) async fn owned(store: &Store, project: &str) -> Result<Vec<&'static str>, StoreError> {
    let brief = of(store, project).await?;
    Ok(brief.filter(|b| b.laid && !b.outside).map(|_| FILE).into_iter().collect())
}

/// What is the owner's in `project`, as one reads it who judges it: the brief and all of `kept`, each in backticks.
/// `None`: nothing.
///
/// # Errors
/// The store failed.
pub(crate) async fn owners(store: &Store, project: &str, kept: &[String]) -> Result<Option<String>, StoreError> {
    let brief = owned(store, project).await?;
    let all: Vec<String> =
        brief.into_iter().chain(kept.iter().map(String::as_str)).map(|own| format!("`{own}`")).collect();
    Ok((!all.is_empty()).then(|| all.join(", ")))
}

/// Why the changes in `files` cannot be merged: they touch what is the owner's, the brief or one of `kept`
/// (`[project.gate] owned`: files, and folders with all that is in them).
///
/// Seen live: a team mended the program that was to check its tables, and the list of sums that was to show it.
/// Its own check was green then, and said nothing.
///
/// # Errors
/// The store failed.
pub(crate) async fn keeps_out(
    store: &Store,
    project: &str,
    kept: &[String],
    files: &[String],
) -> Result<Option<String>, StoreError> {
    let touched = owners_among(store, project, kept, files).await?;
    if touched.is_empty() {
        return Ok(None);
    }
    let (names, paths) = (touched.join("`, `"), touched.join(" "));
    Ok(Some(format!(
        "`{names}`: this belongs to the owner, and no change of it is merged. Put it back as it is on main (`git \
         archive origin/{MAIN} {paths} | tar -x`, and delete what you added there), and say in your notes what you \
         wanted changed in it"
    )))
}

/// What of the owner's lies among `files`: the brief, and those of `kept` that are one of them or hold one.
///
/// # Errors
/// The store failed.
pub(crate) async fn owners_among(
    store: &Store,
    project: &str,
    kept: &[String],
    files: &[String],
) -> Result<Vec<String>, StoreError> {
    let brief = owned(store, project).await?;
    let all = brief.into_iter().chain(kept.iter().map(String::as_str));
    Ok(all.filter(|own| files.iter().any(|file| lies_in(file, own))).map(str::to_owned).collect())
}

/// Whether the owner can keep `path` to themself: a file or folder of the repository, in words that a shell takes
/// as they are.
pub(crate) fn can_be_kept(path: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '+' | '@');
    path.len() <= 200
        && !path.starts_with(['/', '-'])
        && path.chars().all(plain)
        && path.trim_end_matches('/').split('/').all(|part| !matches!(part, "" | "." | ".." | ".git"))
}

/// Whether the repository holds more than words about itself and settings of tools at the commit `main`.
async fn has_work(repos: &Repos, project: &str, main: Option<&str>) -> Result<bool, GitError> {
    let Some(main) = main else { return Ok(false) };
    let words = |name: &str| {
        let name = name.to_ascii_lowercase();
        name == "docs"
            || name.starts_with(['.', '_'])
            || [".md", ".txt"].iter().any(|end| name.ends_with(end))
            || ["readme", "license", "licence"].contains(&name.as_str())
    };
    Ok(repos.top(project, main).await?.iter().any(|name| !words(name)))
}

/// Brings `BRIEF.md` on main up to the brief: in a new repository it is the first commit. A
/// repository that came with code keeps what it has.
///
/// # Errors
/// The store or git failed.
pub(crate) async fn lay(
    store: &Store,
    repos: &Repos,
    control: Option<&Arc<GateControl>>,
    project: &str,
) -> Result<(), BriefError> {
    let Some(mut brief) = of(store, project).await? else { return Ok(()) };
    if brief.outside {
        return Ok(());
    }
    let _landing = match control {
        Some(control) => Some(control.lock().await),
        None => None,
    };
    for _ in 0..MOVES {
        let main = repos.rev(project, MAIN).await?;
        if !brief.laid {
            brief.stands = has_work(repos, project, main.as_deref()).await?;
        }
        let there = there(repos, project, main.as_deref()).await?;
        if there.as_deref() == Some(&brief.text) {
            if !brief.laid {
                brief.laid = true;
                save(store, project, &brief).await?;
            }
            return Ok(());
        }
        if !brief.laid && (there.is_some() || (main.is_some() && brief.from_goal)) {
            brief.outside = true;
            save(store, project, &brief).await?;
            if there.is_some() {
                let title = format!("The repository has a {FILE} of its own, and keeps it");
                let detail = "Your brief is kept beside the repository. It is what counts.".to_owned();
                crate::project::record_project_event(store, project, "repo", title, detail, "overview").await;
            }
            return Ok(());
        }
        let file = (FILE, brief.text.as_str());
        if let Some(commit) = repos.put_file(project, main.as_deref(), file, "The owner's brief").await? {
            if let Some(control) = control {
                control.note_direct(&commit);
            }
            brief.laid = true;
            save(store, project, &brief).await?;
            tracing::info!(project, %commit, version = brief.version, "the owner's brief is in the repository");
            return Ok(());
        }
    }
    Err(BriefError::Conflict("main moves all the time: try again in a moment".into()))
}

/// What `BRIEF.md` on main says. One that is too long or no text is none of ours: it says nothing.
async fn there(repos: &Repos, project: &str, main: Option<&str>) -> Result<Option<String>, GitError> {
    let Some(main) = main else { return Ok(None) };
    if repos.present(project, main, &[FILE.to_owned()]).await?.is_empty() {
        return Ok(None);
    }
    Ok(Some(repos.text(project, main, FILE, 2 * MAX_BYTES).await.ok().flatten().unwrap_or_default()))
}

/// Takes the `BRIEF.md` that came with an imported repository as the brief, if nobody wrote one.
///
/// # Errors
/// The store or git failed.
pub(crate) async fn adopt(store: &Store, repos: &Repos, project: &str) -> Result<Option<Brief>, BriefError> {
    let old = kept(store, project).await?;
    if old.as_ref().is_some_and(|b| !b.from_goal || b.laid) {
        return Ok(None);
    }
    let main = repos.rev(project, MAIN).await?;
    let Some(Ok(text)) = there(repos, project, main.as_deref()).await?.map(|text| check(&text)) else {
        return Ok(None);
    };
    let show_first = old.is_some_and(|b| b.show_first);
    let stands = has_work(repos, project, main.as_deref()).await?;
    let brief = Brief { text, version: 1, laid: true, show_first, stands, ..Brief::default() };
    save(store, project, &brief).await?;
    Ok(Some(brief))
}

/// Puts `text` in the place of the owner's brief. `outside`: whether it stays out of the
/// repository; as before where nothing is said.
///
/// # Errors
/// The text cannot be a brief, the repository has a `BRIEF.md` of its own, or the store or git
/// failed.
pub(crate) async fn replace(
    (store, repos, control): (&Store, &Repos, Option<&Arc<GateControl>>),
    project: &str,
    text: &str,
    outside: Option<bool>,
) -> Result<Brief, BriefError> {
    let text = check(text).map_err(BriefError::Bad)?;
    let old = kept(store, project).await?.unwrap_or_default();
    let outside = outside.unwrap_or(old.outside);
    let main = repos.rev(project, MAIN).await?;
    if outside && main.is_none() {
        return Err(BriefError::Bad("an empty repository begins with the brief: it cannot lie outside".into()));
    }
    if !outside && !old.laid && there(repos, project, main.as_deref()).await?.is_some_and(|there| there != text) {
        return Err(BriefError::Conflict(format!(
            "the repository has a {FILE} of its own: say that the brief stays outside of it (`outside`)"
        )));
    }
    let version = if old.text == text { old.version } else { old.version + 1 };
    save(store, project, &Brief { text, version, outside, from_goal: false, ..old }).await?;
    lay(store, repos, control, project).await?;
    Ok(of(store, project).await?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn world() -> (tempfile::TempDir, Store, Repos) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("andaime.db")).await.unwrap();
        let repos = Repos::new(dir.path()).unwrap();
        repos.init("shop").await.unwrap();
        (dir, store, repos)
    }

    fn brief(text: &str) -> Brief {
        Brief { text: check(text).unwrap(), ..Brief::default() }
    }

    async fn on_main(repos: &Repos) -> (String, Option<String>) {
        let main = repos.rev("shop", MAIN).await.unwrap().unwrap();
        let text = repos.text("shop", &main, FILE, MAX_BYTES).await.unwrap();
        (main, text)
    }

    #[test]
    fn a_brief_is_text_of_a_sensible_length() {
        assert_eq!(check("\u{feff}  A shop.\r\nIt sells tea.\r\n\r\n").unwrap(), "A shop.\nIt sells tea.\n");
        assert!(check(" \n ").unwrap_err().contains("empty"));
        assert!(check("PK\0\0").unwrap_err().contains("no text"));
        assert!(check(&"tea ".repeat(60_000)).unwrap_err().contains("at most 200"));
    }

    #[test]
    fn a_short_brief_is_the_goal_and_a_long_one_begins_it() {
        assert_eq!(goal("A shop.\n"), "A shop.");
        let long = "The shop sells tea to people who like it.\n\n".repeat(100);
        let goal = goal(&long);
        assert!(goal.ends_with("it.\n\n(The owner's brief begins so. All of it is in BRIEF.md.)"), "{goal}");
        assert!(goal.chars().count() < GOAL_CHARS + 80);
    }

    #[tokio::test]
    async fn it_is_the_first_commit_of_an_empty_repository_and_its_owner_replaces_it() {
        let (_dir, store, repos) = world().await;
        assert!(owned(&store, "shop").await.unwrap().is_empty(), "a project without a brief changes nothing");
        lay(&store, &repos, None, "shop").await.unwrap();
        assert_eq!(repos.rev("shop", MAIN).await.unwrap(), None);

        keep(&store, "shop", brief("A shop for tea.")).await.unwrap();
        lay(&store, &repos, None, "shop").await.unwrap();
        let (first, text) = on_main(&repos).await;
        assert_eq!(text.as_deref(), Some("A shop for tea.\n"));
        assert!(repos.parents("shop", &first).await.unwrap().is_empty(), "the first commit");
        assert_eq!(owned(&store, "shop").await.unwrap(), [FILE]);
        lay(&store, &repos, None, "shop").await.unwrap();
        assert_eq!(on_main(&repos).await.0, first, "nothing changed, no commit");

        let kept = ["ci.sh", "check/"].map(str::to_owned);
        let why = async |files: &[&str]| {
            let files: Vec<String> = files.iter().map(|f| (*f).to_owned()).collect();
            keeps_out(&store, "shop", &kept, &files).await.unwrap()
        };
        let brief = why(&["src/a.rs", FILE]).await.unwrap();
        assert!(brief.starts_with("`BRIEF.md`: this belongs to the owner"), "{brief}");
        assert_eq!(why(&["docs/BRIEF.md", "ci.sh.md", "checks/a.go", "tools/ci.sh"]).await, None);
        let both = why(&["check/new.go", "ci.sh"]).await.unwrap();
        assert!(both.contains("`git archive origin/main ci.sh check/ | tar -x`"), "{both}");
        assert!(why(&["check"]).await.is_some(), "a link in the place of the folder");
        for bad in ["", "/etc", "a/../b", "./a", "a b", "$(id)", "-f", ".git/config", "a//b"] {
            assert!(!can_be_kept(bad), "{bad}");
        }
        assert!(["ci.sh", "check/", "rule/rule.go", ".github/x@1"].into_iter().all(can_be_kept));

        let new = replace((&store, &repos, None), "shop", "A shop for coffee.", None).await.unwrap();
        assert_eq!((new.version, new.laid), (2, true));
        let (second, text) = on_main(&repos).await;
        assert_eq!(text.as_deref(), Some("A shop for coffee.\n"));
        assert_eq!(repos.parents("shop", &second).await.unwrap(), [first]);
        let same = replace((&store, &repos, None), "shop", "A shop for coffee.\n\n", None).await.unwrap();
        assert_eq!(same.version, 2, "the same words are the same brief");
    }

    #[tokio::test]
    async fn a_repository_that_came_with_code_keeps_what_it_has() {
        let (_dir, store, repos) = world().await;
        let base = repos.put_file("shop", None, ("README.md", "code"), "x").await.unwrap().unwrap();
        // A goal is not put into it, a brief is, on top of what is there.
        keep(&store, "shop", Brief { from_goal: true, ..brief("A shop.") }).await.unwrap();
        lay(&store, &repos, None, "shop").await.unwrap();
        assert_eq!(on_main(&repos).await, (base.clone(), None));
        assert!(owned(&store, "shop").await.unwrap().is_empty());
        keep(&store, "shop", brief("A shop for tea.")).await.unwrap();
        lay(&store, &repos, None, "shop").await.unwrap();
        let (main, text) = on_main(&repos).await;
        assert_eq!(text.as_deref(), Some("A shop for tea.\n"));
        assert_eq!(repos.text("shop", &main, "README.md", 99).await.unwrap().as_deref(), Some("code"));
        assert!(!of(&store, "shop").await.unwrap().unwrap().stands, "words about a product are none");
    }

    #[tokio::test]
    async fn a_brief_file_that_was_there_before_is_never_written_over() {
        let (_dir, store, repos) = world().await;
        repos.put_file("shop", None, (FILE, "Their own.\n"), "x").await.unwrap();
        keep(&store, "shop", brief("A shop.")).await.unwrap();
        lay(&store, &repos, None, "shop").await.unwrap();
        assert_eq!(on_main(&repos).await.1.as_deref(), Some("Their own.\n"));
        assert!(of(&store, "shop").await.unwrap().unwrap().outside);
        let refused = replace((&store, &repos, None), "shop", "Another.", Some(false)).await;
        assert!(matches!(refused, Err(BriefError::Conflict(_))), "{refused:?}");
        assert_eq!(replace((&store, &repos, None), "shop", "Another.", None).await.unwrap().version, 2);

        // With nothing but a goal, that file is the brief.
        keep(&store, "shop", Brief { from_goal: true, ..brief("A goal.") }).await.unwrap();
        let taken = adopt(&store, &repos, "shop").await.unwrap().unwrap();
        assert_eq!((taken.text.as_str(), taken.laid, taken.stands), ("Their own.\n", true, false));
        assert_eq!(adopt(&store, &repos, "shop").await.unwrap(), None, "once");
    }

    #[tokio::test]
    async fn a_project_that_began_with_work_stands_from_its_first_day() {
        let (_dir, store, repos) = world().await;
        let main = repos.put_file("shop", None, (FILE, "Finish the shop.\n"), "x").await.unwrap();
        repos.put_file("shop", main.as_deref(), ("go.mod", "module shop\n"), "x").await.unwrap();
        keep(&store, "shop", Brief { from_goal: true, ..Brief::default() }).await.unwrap();
        assert!(adopt(&store, &repos, "shop").await.unwrap().unwrap().stands);
        keep(&store, "shop", brief("Finish the shop.")).await.unwrap();
        lay(&store, &repos, None, "shop").await.unwrap();
        assert!(of(&store, "shop").await.unwrap().unwrap().stands);

        // What the machine built itself later makes no difference.
        repos.init("new").await.unwrap();
        keep(&store, "new", brief("A shop.")).await.unwrap();
        lay(&store, &repos, None, "new").await.unwrap();
        let main = repos.rev("new", MAIN).await.unwrap();
        repos.put_file("new", main.as_deref(), ("go.mod", "module new\n"), "x").await.unwrap();
        lay(&store, &repos, None, "new").await.unwrap();
        assert!(!of(&store, "new").await.unwrap().unwrap().stands);
    }

    #[tokio::test]
    async fn a_goal_that_is_set_later_is_the_brief_of_a_project_made_without_one() {
        let (_dir, store, repos) = world().await;
        follow_goal(&store, "shop", "A shop.").await.unwrap();
        assert_eq!(of(&store, "shop").await.unwrap(), None, "a project from before is left as it is");
        keep(&store, "shop", Brief { from_goal: true, show_first: true, ..Brief::default() }).await.unwrap();
        assert_eq!(of(&store, "shop").await.unwrap(), None);
        follow_goal(&store, "shop", "A shop.").await.unwrap();
        let brief = of(&store, "shop").await.unwrap().unwrap();
        assert_eq!((brief.text.as_str(), brief.version, brief.show_first), ("A shop.\n", 2, true));
        lay(&store, &repos, None, "shop").await.unwrap();
        assert_eq!(on_main(&repos).await.1.as_deref(), Some("A shop.\n"));
        // Once somebody writes a brief, the goal is only the goal.
        replace((&store, &repos, None), "shop", "A shop for tea.", None).await.unwrap();
        follow_goal(&store, "shop", "Another goal.").await.unwrap();
        assert_eq!(of(&store, "shop").await.unwrap().unwrap().text, "A shop for tea.\n");
    }
}
