//! A test is handed in: it is kept once it noticed every fault and the auditor agrees.

use super::desk::{AROUND, Desk, FITS};
use super::handed::{Handed, Stop, handed_and_told, handed_with_news};
use super::review::{review, words};
use super::try_test::{TRY_TEST, Tried, examine, remember, tried};
use super::wanted;
use crate::git::MAIN;
use crate::run::gate::GateExec;
use crate::run::host::WorkerLink;
use crate::run::preflight::LinkExec;
use crate::run::prove::draft::Draft;
use crate::run::prove::outsider::Shown;
use crate::run::prove::{brief, exam, look, outsider};
use crate::run::{Caller, RunCtx, RunEvent, repo};
use andaime_store::{FinishOutcome, Level, NewEvent, StoreError, TaskRow};
use serde_json::Value;
use std::sync::Arc;
use std::time::Instant;

/// So many times the auditor may send one task's test back.
const REVIEWS: usize = 5;

/// One proof is kept at a time: each may add to the recipe that all of them share.
static KEEP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What came of a test its writer calls finished.
pub(crate) enum HandIn {
    /// The writer goes on.
    Refused(String),
    /// It is kept: the task is done. What the writer is told.
    Kept(String),
    /// It cannot be written as the outcome is worded, or not by this agent: the task ended.
    Ended(String),
}

/// Ends the task of a writer without what it was to write, for `reason`. The next one reads it.
pub(in crate::run::prove) async fn end_without(
    ctx: &RunCtx,
    caller: &Caller,
    task: &TaskRow,
    reason: &str,
) -> Result<HandIn, StoreError> {
    let result = task.data.result.clone().unwrap_or_default();
    let back = ctx.store.hand_back_task(ctx.run_id, &task.id, &caller.agent, &result, "blocked", reason).await?;
    if matches!(back, FinishOutcome::Done(_)) {
        if let Err(problem) = ctx.store.retire_task(ctx.run_id, &task.id, reason).await? {
            tracing::warn!(task = %task.id, %problem, "a test's task could not be ended");
        }
        let what = match task.writes_test() {
            Some(outcome) => format!("test for {outcome}"),
            None if task.plans() => format!("document ({})", task.title),
            None => "list of outcomes".to_owned(),
        };
        let event = NewEvent {
            level: Level::Info,
            kind: "outcome",
            subject: task.writes_test().unwrap_or_default().to_owned(),
            title: format!("{} brought no {what}", caller.agent),
            detail: reason.to_owned(),
            link: "overview",
        };
        ctx.store.add_event(event).await?;
        ctx.emit(RunEvent::Task { id: task.id.clone() });
    }
    Ok(HandIn::Ended("Finished: the machine has your reason.".into()))
}

/// Sees to `finish` of the task that writes a test or the list of outcomes. `blocked`: its agent's reason why it cannot.
///
/// # Errors
/// The store failed.
pub(crate) async fn hand_in(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    blocked: Option<&str>,
) -> Result<HandIn, StoreError> {
    if task.writes_list() {
        return look::hand_in(link, ctx, (caller, exec_id), task, blocked).await;
    }
    if let Some(reason) = blocked {
        return match would_be_lost(ctx, task).await? {
            Some(why) => Ok(HandIn::Refused(why)),
            None => end_without(ctx, caller, task, reason).await,
        };
    }
    match hand_in_draft(link, ctx, (caller, exec_id), task).await {
        Ok(done) => Ok(done),
        Err(Stop::Tell(why)) => Ok(HandIn::Refused(why)),
        Err(Stop::Store(error)) => Err(error),
    }
}

/// What a writer is told once who wants to give a good test back.
///
/// Seen live: of 130 tasks that brought no test in four days, 74 had one that noticed every wrong product. Often its
/// reader had said that the product does not have something yet, and the writer took that for the end of it.
async fn would_be_lost(ctx: &RunCtx, task: &TaskRow) -> Result<Option<String>, StoreError> {
    let before = tried(ctx, &task.id).await?;
    if before.digest.is_empty() || before.changed == Some(false) || before.warned {
        return Ok(None);
    }
    let asked = match before.asked.last() {
        Some(asked) => format!("Its reader asked for this last:\n- {asked}\n\n"),
        None => String::new(),
    };
    remember(ctx, &task.id, &Tried { warned: true, ..before }).await?;
    Ok(Some(format!(
        "the test you made is good: it noticed every wrong product. Given back it does not count, and the outcome goes on \
         without it.\n\n{asked}That the product does not have something yet is no fault of a test: \
         builders work until it passes. Where its reader is mistaken, leave the test as it is, call `finish` as done, \
         and say why in `done`: whoever reads it next gets your words. Only if the outcome cannot be tested as it is \
         worded, or the test that was there before is the right one, call `finish` with `blocked` once more."
    )))
}

async fn hand_in_draft(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
) -> Result<HandIn, Stop> {
    let gone = || Stop::Tell("the outcome does not exist any more: call `finish` with `blocked`".to_owned());
    let outcome = task.writes_test().ok_or_else(gone)?;
    for turn in 1..=FITS {
        let mut desk = Desk::of(ctx, outcome).await?.ok_or_else(gone)?;
        // The same work: a second commit of it is answered from the worker's journal.
        let calls = (caller, exec_id);
        let (handed, news, weighs) = if turn == 1 {
            handed_with_news(link.as_ref(), ctx, calls, task, &mut desk).await?
        } else {
            handed_and_told(link.as_ref(), ctx, calls, task, &desk).await?
        };
        if weighs {
            return Err(Stop::Tell(format!(
                "others were quicker.\n\n{news}\nLook whether your test agrees with that, mend it where it does not, then \
                 finish again. If nothing has to change, it is not tried or read a second time."
            )));
        }
        let ids = if turn == 1 { exec_id.to_owned() } else { format!("{exec_id}.{turn}") };
        let before = passed(link, ctx, (caller, &ids), task, (&desk, &handed)).await?;
        if before.approved != handed.digest
            && let Some(done) = approved(link, ctx, (caller, &ids), task, (&desk, &handed), before).await?
        {
            return Ok(done);
        }
        if let Some(kept) = keep(ctx, caller, task, &desk, handed).await? {
            return Ok(kept);
        }
    }
    Err(Stop::Tell("other tests are kept faster than this one can be fitted to them: finish once more".to_owned()))
}

/// Sees that a draft passes its exam with the recipe as it is now. One that passed before is only tried again
/// where it adds to a recipe that changed since, and then only on the honest product: whether all of it still
/// starts together is the one thing that nobody has seen.
async fn passed(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    (desk, handed): (&Desk, &Handed),
) -> Result<Tried, Stop> {
    let version = desk.version();
    let before = tried(ctx, &task.id).await?;
    let same = before.digest == handed.digest;
    if same && before.recipe == version {
        return Ok(before);
    }
    if !(same && desk.recipe() == Some(&handed.recipe)) {
        let only = same.then_some(exam::GOOD);
        let exam = examine(link, ctx, (caller, exec_id), (desk, handed), only).await?;
        if exam.bad > 0 {
            return Err(Stop::Tell(format!(
                "the test is not right yet:\n{}\nMend it, then finish again.",
                exam.report
            )));
        }
    }
    let now = Tried { recipe: version, ..tried(ctx, &task.id).await? };
    remember(ctx, &task.id, &now).await?;
    Ok(now)
}

/// Has the auditor read a draft that passed. `Some`: it sent the test back once too often, and its task ended.
async fn approved(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    (desk, handed): (&Desk, &Handed),
    mut before: Tried,
) -> Result<Option<HandIn>, Stop> {
    let shown = Box::pin(shown_elsewhere(link, ctx, (caller, exec_id), task, (desk, handed))).await;
    let heard = (&before, shown.as_ref());
    let Err(reasons) = review(link, ctx, (caller, exec_id), task, (desk, handed), heard).await? else {
        before.approved.clone_from(&handed.digest);
        remember(ctx, &task.id, &before).await?;
        if let Some(shown) = shown {
            shown.settle(ctx, &desk.row.id).await?;
        }
        return Ok(None);
    };
    before.reviews += 1;
    before.asked.extend(reasons.iter().cloned());
    remember(ctx, &task.id, &before).await?;
    let list: Vec<String> = reasons.iter().map(|r| format!("- {r}")).collect();
    let list = list.join("\n");
    if before.reviews >= REVIEWS {
        return Ok(Some(end_without(ctx, caller, task, &format!("the auditor sent the test back:\n{list}")).await?));
    }
    let seen = shown.filter(Shown::is_disputed).map_or_else(String::new, |shown| {
        format!(
            "\nIt also saw what your test says of products that somebody made from the outcome's words and your names \
             alone:\n{}",
            shown.report()
        )
    });
    Err(Stop::Tell(format!(
        "another agent read the test and sends it back:\n{list}\n{seen}\nMend that, call `{TRY_TEST}`, then finish again. \
         Where a reason is mistaken, leave the test as it is there and say why in `done`: whoever reads it next gets that."
    )))
}

/// Has a draft that passed its exam tried on products of somebody who saw nothing of it, before it is read. `None`:
/// nobody could, and it is read without.
async fn shown_elsewhere(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    (desk, handed): (&Desk, &Handed),
) -> Option<Shown> {
    let commit = ctx.repos.rev(&ctx.settings.project, MAIN).await.ok().flatten()?;
    let goal = wanted(ctx).await.unwrap_or_default();
    let until = Instant::now() + outsider::BUDGET + AROUND;
    let exec: Arc<dyn GateExec> = Arc::new(LinkExec::new(ctx, link, caller, &handed.worker, until));
    // The same folder where a restart has the call made once more.
    let place = repo::fingerprint(&format!("{exec_id} outsider"));
    let asked = outsider::Asked {
        ctx,
        exec,
        worker: &handed.worker,
        dir: &repo::preflight_dir(&ctx.settings.project, &task.id, &commit, &place),
        ids: format!("{exec_id}.made.{}", repo::new_ulid()),
        commit: &commit,
        row: &brief::with_names(&desk.row, &handed.draft.names),
        proof: &handed.draft.proof,
        recipe: &handed.recipe,
        goal: &goal,
        asker: Some(&caller.agent),
    };
    outsider::shown(asked, &ctx.shutdown).await
}

/// Keeps an approved test: what it adds to the recipe, the names for the builders, and the proof. `None`:
/// another was kept since, and this one has to be fitted to it first.
async fn keep(
    ctx: &RunCtx,
    caller: &Caller,
    task: &TaskRow,
    desk: &Desk,
    handed: Handed,
) -> Result<Option<HandIn>, Stop> {
    let _one = KEEP.lock().await;
    let (project, id, store) = (&ctx.settings.project, &desk.row.id, &ctx.store);
    let again = |what: &str| Err(Stop::Tell(format!("{what} changed meanwhile. Read your task again, then finish.")));
    let Some(now) = Desk::of(ctx, id).await? else { return again("the outcome") };
    if now.recipe != desk.recipe {
        return Ok(None);
    }
    if let Some(given) = tried(ctx, &task.id).await?.given
        && given.news(&now.row, now.recipe(), Some(&handed.draft.more), now.beside()).weighs
    {
        return Ok(None);
    }
    let mut row = now.row;
    if words(&row.data) != words(&desk.row.data) {
        return again("the words of the outcome");
    }
    let author = format!("{}, approved by the auditor", caller.agent);
    let as_json = |v: Result<Value, serde_json::Error>| v.map_err(|_| StoreError::Encode("a proof"));
    let Draft { proof, names, not_here, .. } = handed.draft;
    if desk.recipe() != Some(&handed.recipe) {
        store.put_proof(project, None, as_json(serde_json::to_value(&handed.recipe))?, &author).await?;
    }
    for (step, names) in row.data.steps.iter_mut().zip(names) {
        step.names = names;
    }
    for text in not_here {
        if !row.data.not_here.contains(&text) {
            row.data.not_here.push(text);
        }
    }
    let says = row.data.says.clone();
    store.put_outcome(project, id, row.rank, row.data).await?;
    let faults = proof.pretend.as_ref().map_or(0, |p| p.faults.len());
    store.put_proof(project, Some(id), as_json(serde_json::to_value(&proof))?, &author).await?;
    if desk.proof.is_some() {
        // Work that was measured with the test before says nothing about this one.
        store.outcome_reached(project, id, 0).await?;
    }
    tracing::info!(outcome = %id, faults, agent = %caller.agent, "an outcome has a test");
    let event = NewEvent {
        level: Level::Info,
        kind: "outcome",
        subject: id.clone(),
        title: format!("{id} has a test now: it noticed {faults} of {faults} wrong products"),
        detail: says,
        link: "overview",
    };
    store.add_event(event).await?;
    ctx.emit(RunEvent::Run);
    Ok(Some(HandIn::Kept(format!("Finished: the test of {id} is approved and counts from now on."))))
}
