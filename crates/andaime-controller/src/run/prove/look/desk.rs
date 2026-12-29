//! The agent that makes the list: what it starts from, and what becomes of the list it hands in.

use super::keep::{keep_best, replace};
use super::list::{self, List, Now};
use super::passages::Passages;
use super::state::{Look, load, rows, save};
use super::told::{self, Again};
use super::{LOOK, bare};
use crate::brief::{self, Brief};
use crate::run::host::WorkerLink;
use crate::run::prove::write::{HandIn, Reading as Read, Stop, end_without, read_by_auditor};
use crate::run::prove::{self, script};
use crate::run::tools::{Committed, commit_work};
use crate::run::{Caller, RunCtx};
use andaime_store::{StoreError, TaskRow};
use std::collections::BTreeMap;
use std::sync::Arc;

/// So many times the auditor may send a list back. Then the best one is kept, and the owner reads
/// what is still open.
const REVIEWS: usize = 3;

/// What the agent of a list task works from.
pub(super) struct Desk {
    brief: Brief,
    passages: Passages,
    look: Look,
    /// The list that holds, for one that is changed.
    pub(super) held: Option<(List, Now, Again)>,
}

impl Desk {
    pub(super) async fn of(ctx: &RunCtx) -> Result<Option<Self>, StoreError> {
        let (store, project) = (&ctx.store, &ctx.settings.project);
        let Some(brief) = brief::of(store, project).await? else { return Ok(None) };
        let look = load(store, project).await?;
        let passages = Passages::of(&brief.text);
        let answers = look.reading.as_ref().map(|r| r.answers.clone()).unwrap_or_default();
        let held = look.again(&rows(store, project).await?, &passages, &answers);
        Ok(Some(Self { brief, passages, look, held }))
    }

    fn best(&self) -> Option<&(List, Vec<String>)> {
        self.look.reading.as_ref().and_then(|r| r.best.as_ref())
    }

    /// The numbered brief in as many files as commands are needed to lay them down.
    fn parts(&self) -> Vec<(String, String)> {
        script::split("given/brief.md", &self.passages.numbered)
    }
}

/// What the packet of the agent that makes the list says.
///
/// # Errors
/// The store failed.
pub(in crate::run::prove) async fn tell(ctx: &RunCtx) -> Result<Option<String>, StoreError> {
    let Some(desk) = Desk::of(ctx).await? else { return Ok(None) };
    let files: Vec<String> = desk.parts().into_iter().map(|(name, _)| name).collect();
    let again = desk.held.as_ref().map(|(_, _, again)| again);
    let missed = desk.best().map(|(_, missed)| missed.as_slice()).unwrap_or_default();
    let stands = brief::of(&ctx.store, &ctx.settings.project).await?.is_some_and(|brief| brief.stands);
    let ground = match (stands, bare(ctx).await) {
        (true, _) => told::Ground::Stands,
        (false, true) => told::Ground::Bare,
        (false, false) => told::Ground::Begun,
    };
    let mut packet = told::for_writer(&desk.passages.numbered, &files, ground, again, missed);
    if !prove::machines(ctx).is_empty() {
        packet.push_str(told::REAL_SERVERS);
    }
    Ok(Some(packet))
}

/// The commands that lay into its checkout what it starts from.
///
/// # Errors
/// The store failed.
pub(in crate::run::prove) async fn lay(ctx: &RunCtx) -> Result<Vec<String>, StoreError> {
    let Some(desk) = Desk::of(ctx).await? else { return Ok(Vec::new()) };
    let list = desk.best().map(|(list, _)| list).or(desk.held.as_ref().map(|(list, ..)| list));
    let mut files = list.map(List::files).unwrap_or_default();
    let mut commands = Vec::new();
    for (n, (name, text)) in desk.parts().into_iter().enumerate() {
        if n == 0 {
            files.insert(name, text);
            commands.push(script::lay(list::FOLDER, &std::mem::take(&mut files)));
        } else {
            commands.push(script::lay_over(list::FOLDER, &BTreeMap::from([(name, text)])));
        }
    }
    Ok(commands)
}

/// Sees to `finish` of the task that makes the list. `blocked`: its agent's reason why it cannot.
///
/// # Errors
/// The store failed.
pub(in crate::run::prove) async fn hand_in(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    blocked: Option<&str>,
) -> Result<HandIn, StoreError> {
    if let Some(reason) = blocked {
        return end_without(ctx, caller, task, reason).await;
    }
    match hand_in_list(link, ctx, (caller, exec_id), task).await {
        Ok(done) => Ok(done),
        Err(Stop::Tell(why)) => Ok(HandIn::Refused(why)),
        Err(Stop::Store(error)) => Err(error),
    }
}

async fn hand_in_list(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
) -> Result<HandIn, Stop> {
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let kept = || Ok(HandIn::Kept("Finished: the list is kept, and the work on it begins.".into()));
    let Some(desk) = Desk::of(ctx).await? else {
        return Err(Stop::Tell("the project has no brief any more: call `finish` with `blocked`".into()));
    };
    if !desk.look.due(&desk.brief) {
        return kept(); // the controller stopped between keeping it and saying so
    }
    let version = desk.brief.version;
    if desk.look.reading.as_ref().is_none_or(|r| r.version != version) {
        return Ok(end_without(ctx, caller, task, "the owner changed the brief meanwhile").await?);
    }
    let done = commit_work(link.as_ref(), ctx, caller, exec_id, task, "").await.map_err(Stop::Tell)?;
    let Committed { sha: commit, worker, .. } = done;
    let read = ctx.repos.files(project, &commit, list::FOLDER, list::MAX_BYTES).await;
    let mut files = read.map_err(|e| Stop::Tell(format!("your folder could not be read: {e}")))?;
    files.retain(|name, _| !name.starts_with("given/"));
    let tell = |wrong: Vec<String>| {
        let lines: Vec<String> = wrong.iter().map(|w| format!("- {w}")).collect();
        Stop::Tell(format!(
            "the list in `{}/` is not right yet:\n{}\nMend all of it, then finish again.",
            list::FOLDER,
            lines.join("\n")
        ))
    };
    let list = List::read(&files).map_err(tell)?;
    let faults = list.faults(&desk.passages, desk.held.as_ref().map(|(_, now, _)| now));
    if !faults.is_empty() {
        return Err(tell(faults));
    }
    let again = desk.held.as_ref().map(|(_, _, again)| again);
    let reading = Read {
        what: "the list of what the product must do".to_owned(),
        asked: told::for_reviewer(&desk.passages.numbered, &list, again),
        worker,
        files: None,
        web: false,
        commit: None,
    };
    let answer = read_by_auditor(link, ctx, (caller, exec_id), task, reading).await?;

    let _one = LOOK.lock().await;
    let mut look = load(store, project).await?;
    let current = brief::of(store, project).await?.unwrap_or_default();
    let Some(reading) = look.reading.as_mut().filter(|r| r.version == version && current.version == version) else {
        return Ok(end_without(ctx, caller, task, "the owner changed the brief meanwhile").await?);
    };
    let missed = answer.err().unwrap_or_default();
    let approved = missed.is_empty();
    reading.reviews += 1;
    if reading.best.as_ref().is_none_or(|(_, best)| missed.len() <= best.len()) {
        reading.best = Some((list, missed.clone()));
    }
    if !approved && reading.reviews < REVIEWS {
        save(store, project, &look).await?;
        return Err(Stop::Tell(format!(
            "another agent compared the list with the brief and sends it back:\n- {}\nMend that, then finish again.",
            missed.join("\n- ")
        )));
    }
    keep_best(&mut look);
    save(store, project, &look).await?;
    replace(ctx, &current, &mut look).await?;
    kept()
}
