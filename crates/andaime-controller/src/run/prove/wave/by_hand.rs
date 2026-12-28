//! A wave that somebody made by hand: tasks of the owner's that write documents in `docs/research/` and
//! `docs/plan/`, those that join these in `docs/parts/`, and one that makes [`PLAN`] of all of it, or a
//! repository that brought all that along.
//!
//! None of its tasks is touched and no second wave begins, also not when the brief is replaced. What
//! comes after a plan goes on as for a wave of the machine's own: every later task is told where the plan
//! is, the questions it leaves open become documents, and what the owner says later is brought into it.
//! Its form is its writer's, so little is asked of it.

use super::{PLAN, Wave, brief_key, is_there, parts, save};
use crate::brief::Brief;
use crate::run::RunCtx;
use andaime_store::{StoreError, TaskRow, TaskState, now_ms};

/// Where the documents of a wave are.
const FOLDERS: [&str; 3] = ["docs/research", "docs/plan", parts::FOLDER];
/// So many tasks for documents are a wave though none makes a plan of them yet.
const ENOUGH: usize = 3;

/// Whether `task` writes a document, or the plan, and the machine did not think of it.
pub(super) fn writes(task: &TaskRow) -> bool {
    !task.plans() && (writes_plan(task) || writes_document(task))
}

fn writes_plan(task: &TaskRow) -> bool {
    !task.plans() && task.data.files.iter().any(|f| f == PLAN)
}

fn writes_document(task: &TaskRow) -> bool {
    let is_one =
        |file: &String| FOLDERS.iter().any(|folder| file.strip_prefix(folder).is_some_and(|f| f.starts_with('/')));
    !task.plans() && !writes_plan(task) && task.data.files.iter().any(is_one)
}

/// Whether main has a plan with documents beside it. A plan alone may be about anything.
async fn has_all(ctx: &RunCtx) -> bool {
    if !is_there(ctx, PLAN).await {
        return false;
    }
    for folder in FOLDERS {
        if is_there(ctx, folder).await {
            return true;
        }
    }
    false
}

/// Takes up the wave that somebody made by hand for the project. `None`: there is none. `begins`: the
/// machine would begin one of its own now, so all tasks are looked at and not only the open ones.
pub(super) async fn take_up(ctx: &RunCtx, brief: &Brief, most: u32, begins: bool) -> Result<Option<Wave>, StoreError> {
    let (store, run) = (&ctx.store, ctx.run_id);
    let mut tasks = if begins { store.tasks(run).await? } else { store.open_tasks(run).await? };
    tasks.retain(|t| t.state != TaskState::Replaced);
    let many = begins && tasks.iter().filter(|t| writes_document(t)).count() >= ENOUGH;
    if !many && !tasks.iter().any(writes_plan) && !has_all(ctx).await {
        return Ok(None);
    }
    let now = now_ms();
    // What is built meanwhile does not wait: whoever made the tasks said what waits for what.
    let wave =
        Wave { by_hand: true, free: true, version: brief.version, most, began: now, seen: now, ..Wave::default() };
    store.set_meta(&brief_key(&ctx.settings.project), &brief.text).await?;
    save(store, &ctx.settings.project, &wave).await?;
    tracing::info!(project = %ctx.settings.project, "the documents and the plan are written by hand");
    Ok(Some(wave))
}

/// Looks how far those tasks are. Returns whether the plan is on main.
pub(super) async fn follow(ctx: &RunCtx, wave: &mut Wave, tasks: &[TaskRow]) -> bool {
    let documents = || tasks.iter().filter(|t| t.state != TaskState::Replaced && writes_document(t));
    wave.theirs = documents().count();
    wave.theirs_there = documents().filter(|t| t.state == TaskState::Merged).count();
    // An older plan may be there while somebody writes the one that is meant.
    !tasks.iter().any(|t| writes_plan(t) && t.state.is_open()) && is_there(ctx, PLAN).await
}
