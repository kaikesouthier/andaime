//! What a task of the first wave committed is looked through before it may go to main: its form by code, and
//! the plan by the auditor as well.

use super::paper::{self, Ask};
use super::state::{Wave, load, save};
use super::{WAVE, parts, told};
use crate::brief;
use crate::git::GitError;
use crate::run::host::WorkerLink;
use crate::run::prove::write::{Reading, Stop, read_by_auditor};
use crate::run::{Caller, RunCtx};
use andaime_store::{StoreError, TaskRow};
use std::sync::Arc;

/// So many times the auditor may send a plan back. Then it is taken as it is, with what is missed.
const REVIEWS: u32 = 2;

/// Looks through what a task of the wave committed, before it may go to main. `Err`: what its agent has
/// to mend first.
///
/// # Errors
/// The store failed.
pub(crate) async fn check(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    (sha, worker): (&str, &str),
) -> Result<Result<(), String>, StoreError> {
    match check_file(link, ctx, (caller, exec_id), task, (sha, worker)).await {
        Ok(()) => Ok(Ok(())),
        Err(Stop::Tell(why)) => Ok(Err(why)),
        Err(Stop::Store(error)) => Err(error),
    }
}

async fn check_file(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    (sha, worker): (&str, &str),
) -> Result<(), Stop> {
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let Some(file) = task.data.files.first() else { return Ok(()) };
    let unread = |file: &str, error: GitError| Stop::Tell(format!("`{file}` could not be read: {error}"));
    let text = match ctx.repos.text(project, sha, file, paper::READ_BYTES).await {
        Ok(Some(text)) => text,
        Ok(None) => return Err(Stop::Tell(format!("`{file}` is not there: write it, then finish again"))),
        Err(error) => return Err(unread(file, error)),
    };
    let Some(wave) = load(store, project).await? else { return Ok(()) };
    let is_plan = wave.plan.task.as_deref() == Some(task.id.as_str());
    // What needed more room than one file: each has its line in the document it belongs to.
    let folder = if is_plan { parts::FOLDER } else { file.trim_end_matches(".md") };
    let beside = ctx.repos.files(project, sha, folder, paper::READ_BYTES).await.map_err(|e| unread(folder, e))?;
    let (read, own) = if is_plan {
        let asks = if wave.by_hand { paper::read_any_plan(&text) } else { paper::read_plan(&text, wave.parted) };
        (asks.map(|asks| (asks, Vec::new())), !wave.by_hand)
    } else if wave.parts.iter().any(|p| p.doc.file == *file) {
        (paper::read_part(&text).map(|()| Default::default()), true)
    } else {
        (paper::read_doc(&text).map(|leads| (Vec::new(), leads)), true)
    };
    let mut wrong = read.as_ref().err().cloned().unwrap_or_default();
    // Everybody begins by it at once. A plan from before that is asked for it where it still helps.
    if is_plan && (!wave.there || wave.form_asked && !wave.cut) {
        wrong.extend(paper::read_form(&text).err().unwrap_or_default());
        if paper::read_start(&text).is_none() {
            // Whoever began before the form was asked for was not told of it.
            wrong.push(told::lacks_form(wave.parted || parts::is_map(&text)));
        }
    }
    let unnamed = beside.keys().filter(|name| own && !text.contains(name.as_str()));
    wrong.extend(unnamed.map(|name| {
        format!(
            "it does not name `{folder}/{name}`: add a line that says what is in it, or delete the file if it is old"
        )
    }));
    let (Ok((asks, leads)), true) = (read, wrong.is_empty()) else {
        let wrong = wrong.join("\n- ");
        return Err(Stop::Tell(format!("`{file}` is not right yet:\n- {wrong}\nMend all of it, then finish again.")));
    };
    let mut sizes = vec![(file.clone(), text.chars().count())];
    if !is_plan {
        let size = |(name, text): (&String, &Vec<u8>)| {
            (format!("{folder}/{name}"), String::from_utf8_lossy(text).chars().count())
        };
        sizes.extend(beside.iter().map(size));
    }
    let remark = paper::remark(&sizes, folder).filter(|_| own);
    {
        let _one = WAVE.lock().await;
        let Some(mut wave) = load(store, project).await? else { return Ok(()) };
        let told = if is_plan {
            &mut wave.plan.remarked
        } else {
            let Some(doc) = wave.written_by(&task.id) else { return Ok(()) };
            (doc.leads, doc.chars) = (leads, sizes.iter().map(|(_, chars)| chars).sum());
            &mut doc.remarked
        };
        // It is said once: whoever wrote it knows best.
        let remark = remark.filter(|_| !std::mem::replace(told, true));
        save(store, project, &wave).await?;
        if let Some(remark) = remark {
            return Err(Stop::Tell(remark));
        }
    }
    if is_plan { check_plan(link, ctx, (caller, exec_id), task, (sha, worker), (&text, asks)).await } else { Ok(()) }
}

/// Has the auditor compare the plan `text` with the brief and what it was made of. `asks`: what it leaves
/// to the owner.
async fn check_plan(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    (sha, worker): (&str, &str),
    (text, asks): (&str, Vec<Ask>),
) -> Result<(), Stop> {
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let of_task = |wave: &Wave| wave.plan.task.as_deref() == Some(task.id.as_str());
    let Some(wave) = load(store, project).await?.filter(of_task) else { return Ok(()) };
    let brief = brief::of(store, project).await?.unwrap_or_default();
    let reading = Reading {
        what: "the plan of the whole project".to_owned(),
        asked: told::for_reviewer(&wave, &brief.text, text),
        worker: worker.to_owned(),
        files: None,
        web: false,
        // Main has the plan as it was, and the documents before they were mended with it.
        commit: Some(sha.to_owned()),
    };
    // It was sent back often enough: it is taken as it is.
    let missed = match wave.plan.reviews < REVIEWS {
        true => read_by_auditor(link, ctx, (caller, exec_id), task, reading).await?.err().unwrap_or_default(),
        false => wave.missed,
    };
    let _one = WAVE.lock().await;
    let Some(mut wave) = load(store, project).await?.filter(of_task) else { return Ok(()) };
    let again = !missed.is_empty() && wave.plan.reviews < REVIEWS;
    wave.plan.reviews += u32::from(again);
    (wave.plan.asks, wave.missed) = (asks, missed);
    save(store, project, &wave).await?;
    if again {
        return Err(Stop::Tell(format!(
            "another agent compared the plan with the brief and the documents, and sends it back:\n- {}\nMend that, \
             then finish again.",
            wave.missed.join("\n- ")
        )));
    }
    Ok(())
}
