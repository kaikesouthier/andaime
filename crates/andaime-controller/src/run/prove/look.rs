//! The first look: how the owner's brief becomes the project's outcomes, and how the list follows
//! when the owner says something new.
//!
//! The prover adds a task for it like any other ([`TaskRow::writes_list`]): an agent reads the
//! brief and writes the list as files in a folder of its own. At `finish` code checks it
//! ([`list`]), the auditor compares it with the brief, and it is kept: from then on the prover works
//! through it. Nothing waits for the owner, who sees what was understood and answers what the brief
//! left open when they like. The same way is gone again when the owner replaces the brief or answers
//! a question otherwise than was taken for granted: then only what rests on that may change.
//!
//! All of it is kept with the project ([`Look`]), so a restart in the middle goes on where it was.

mod desk;
mod keep;
mod list;
mod owner;
mod passages;
mod state;
mod told;

use super::round::Prover;
use super::write::{give_up, staffed, why};
use crate::brief;
use crate::git::MAIN;
use crate::run::RunCtx;
use andaime_store::{FOR_OUTCOMES, NewTask, Store, StoreError, TaskData, TaskRow, TaskState, now_ms};
pub(super) use desk::{hand_in, lay, tell};
use keep::{keep_best, replace};
use list::List;
pub use owner::Say;
pub(crate) use owner::said;
pub(super) use owner::{card, option};
use passages::Passages;
use serde::Serialize;
use state::{Asked, Look, Reading, load, rows, save};

/// So many tasks that brought no list, and the owner is asked.
const TRIES: usize = 3;
/// Why outcomes wait that the owner wants to see before they are worked on.
pub(super) const WAITS_FOR_YES: &str = "it waits until you say yes to the list";
/// Why an outcome waits that only a person can judge.
pub(super) const WAITS_FOR_EYES: &str = "you look at it when there is something to see";

/// What was made of the brief is read and written by one at a time.
static LOOK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl Prover {
    /// Sees to the list of outcomes: has it made from the brief when there is none, and changed when
    /// the owner said something new. A project without a brief has none of this.
    pub(super) async fn read_brief(&self) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        let (store, project) = (&ctx.store, &ctx.settings.project);
        let Some(brief) = brief::of(store, project).await? else { return Ok(()) };
        let _one = LOOK.lock().await;
        let mut look = load(store, project).await?;
        if look.keeping.is_some() {
            replace(ctx, &brief, &mut look).await?;
        }
        let rows = rows(store, project).await?;
        if look.read == 0 && look.reading.is_none() && !rows.is_empty() {
            // The owner made the list by hand. Only what they change in the brief from now on is new.
            look.read = brief.version;
            look.lines = Look::lines_of(&Passages::of(&brief.text), &List::default());
            return save(store, project, &look).await;
        }
        self.ask_owner(&mut look, &rows).await?;
        let due = look.due(&brief);
        for task in store.open_tasks(ctx.run_id).await?.iter().filter(|t| t.writes_list()) {
            let stale = !due || look.reading.as_ref().is_none_or(|r| r.version != brief.version);
            if task.state != TaskState::Paused && !stale {
                return Ok(());
            }
            let reason = if stale { "the owner changed the brief meanwhile".to_owned() } else { why(task) };
            give_up(ctx, task, &reason).await?;
        }
        if !due || (look.stuck && look.reading.as_ref().is_some_and(|r| r.version == brief.version)) {
            return Ok(());
        }
        let answers = || look.questions.iter().filter(|q| q.answer.is_some() && !q.followed);
        let answers: Vec<String> = answers().map(|q| q.question.asks.clone()).collect();
        let reading = match look.reading.take().filter(|r| r.version == brief.version) {
            Some(reading) => reading,
            None => Reading { version: brief.version, since: now_ms(), answers, ..Reading::default() },
        };
        look.stuck = false;
        let since = reading.since;
        look.reading = Some(reading);
        save(store, project, &look).await?;
        let mut ended = store.tasks(ctx.run_id).await?;
        ended.retain(|t| t.writes_list() && !t.state.is_open() && t.updated_at >= since);
        if ended.len() < TRIES {
            return self.add_reader(look.read > 0).await;
        }
        if keep_best(&mut look) {
            save(store, project, &look).await?;
            return replace(ctx, &brief, &mut look).await;
        }
        self.no_list(&mut look, &ended).await
    }

    /// Adds the task that makes or changes the list.
    async fn add_reader(&self, again: bool) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        let Some(cluster) = staffed(ctx) else { return Ok(()) };
        let title = match again {
            false => "Read the brief and list what the product must do",
            true => "Bring the list of what the product must do up to the brief",
        };
        let task = NewTask {
            key: "list".into(),
            cluster,
            title: title.into(),
            kind: "research".into(),
            priority: "path".into(),
            deps: Vec::new(),
            data: TaskData {
                files: vec![format!("{}/**", list::FOLDER)],
                created_by: FOR_OUTCOMES.into(),
                ..TaskData::default()
            },
        };
        super::add_task(ctx, task).await.map(drop)
    }
}

/// Whether nothing was made of the brief of `project` yet, and nobody made its list by hand.
///
/// # Errors
/// The store failed.
pub(super) async fn is_new(store: &Store, project: &str) -> Result<bool, StoreError> {
    Ok(load(store, project).await?.read == 0 && rows(store, project).await?.is_empty())
}

/// What the brief left open, each question with what holds.
///
/// # Errors
/// The store failed.
pub(super) async fn asked(store: &Store, project: &str) -> Result<Vec<String>, StoreError> {
    Ok(load(store, project).await?.questions.iter().map(Asked::holds).collect())
}

/// Whether the project's main holds nothing but what its owner put there, and documents.
pub(super) async fn bare(ctx: &RunCtx) -> bool {
    let project = &ctx.settings.project;
    let Ok(Some(main)) = ctx.repos.rev(project, MAIN).await else { return true };
    let known = |name: &String| [brief::FILE, "docs"].contains(&name.as_str());
    ctx.repos.top(project, &main).await.is_ok_and(|names| names.iter().all(known))
}

/// What is being made of the brief, for the Overview.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Shown {
    /// `reading` for the first time, `again` because the owner said something new, or `stuck`.
    pub state: &'static str,
    pub since: i64,
    /// The task whose agent reads it.
    pub task: Option<String>,
}

/// Whether the outcomes do not follow the owner's brief yet.
///
/// # Errors
/// The store failed.
pub(super) async fn pending(store: &Store, project: &str) -> Result<bool, StoreError> {
    let Some(brief) = brief::of(store, project).await? else { return Ok(false) };
    let look = load(store, project).await?;
    // A list the owner made by hand is taken as it is.
    let by_hand = look.read == 0 && look.reading.is_none() && !rows(store, project).await?.is_empty();
    Ok(look.due(&brief) && !by_hand)
}

/// What is being made of the brief of `project` now. `None`: nothing, or it has none.
///
/// # Errors
/// The store failed.
pub async fn shown(store: &Store, project: &str, run_id: i64) -> Result<Option<Shown>, StoreError> {
    if !pending(store, project).await? {
        return Ok(None);
    }
    let look = load(store, project).await?;
    let state = match (look.stuck, look.read) {
        (true, _) => "stuck",
        (_, 0) => "reading",
        _ => "again",
    };
    let task = store.open_tasks(run_id).await?.into_iter().find(TaskRow::writes_list).map(|t| t.id);
    Ok(Some(Shown { state, since: look.reading.map_or(0, |r| r.since), task }))
}

#[cfg(test)]
#[path = "look_tests.rs"]
mod tests;
