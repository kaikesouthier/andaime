//! What agents are told of the first wave: whoever writes a document or the plan, and everybody after them.

use super::paper::PLAN;
use super::plan::plan_on_main;
use super::state::{State, load};
use super::told::{self, Wish};
use super::{by_hand, is_there, parts, slice};
use crate::brief;
use crate::run::RunCtx;
use crate::run::prove::look;
use crate::run::prove::script;
use andaime_store::{StoreError, TaskRow};
use std::collections::BTreeMap;

/// The folder and the file of a brief that is not in the repository, in an agent's checkout.
pub(super) const BESIDE: &str = ".andaime";
const BRIEF_BESIDE: &str = "brief.md";

/// What the packet of a task of the wave says.
///
/// # Errors
/// The store failed.
pub(crate) async fn tell(ctx: &RunCtx, task: &TaskRow) -> Result<Option<String>, StoreError> {
    if task.builds_slice() {
        return slice::tell(ctx, task).await;
    }
    if !task.plans() {
        return Ok(None);
    }
    let (store, project) = (&ctx.store, &ctx.settings.project);
    let (Some(wave), Some(brief)) = (load(store, project).await?, brief::of(store, project).await?) else {
        return Ok(None);
    };
    let mut asked = look::asked(store, project).await?;
    asked.extend(wave.owner());
    let beside = format!("{BESIDE}/{BRIEF_BESIDE}");
    let file = if brief.laid && !brief.outside { brief::FILE } else { beside.as_str() };
    let wish = Wish { brief: &brief.text, file, asked: &asked };
    let Some(name) = task.data.files.first() else { return Ok(None) };
    let there = is_there(ctx, name).await;
    if name == PLAN {
        return Ok(Some(told::for_planner(&wave, &wish, there)));
    }
    if let Some(part) = wave.parts.iter().find(|p| p.doc.file == *name) {
        return Ok(Some(told::for_joiner(&wave, part, &wish, there)));
    }
    let doc = wave.docs.iter().find(|d| d.file == *name);
    Ok(doc.map(|doc| told::for_writer(&wave, doc, &wish, there)))
}

/// The commands that lay the brief into the checkout of a task of the wave, where the repository has
/// none.
///
/// # Errors
/// The store failed.
pub(crate) async fn lay(ctx: &RunCtx, task: &TaskRow) -> Result<Vec<String>, StoreError> {
    let brief = if task.plans() { brief::of(&ctx.store, &ctx.settings.project).await? } else { None };
    let Some(brief) = brief.filter(|b| !b.laid || b.outside) else { return Ok(Vec::new()) };
    let mut parts = script::split(BRIEF_BESIDE, &brief.text);
    // The folder ignores itself: no commit takes it.
    parts.push((".gitignore".into(), "*\n".into()));
    Ok(parts.into_iter().map(|part| script::lay_over(BESIDE, &BTreeMap::from([part]))).collect())
}

/// Where every other task finds what was planned and found out. `None`: there is nothing yet, or `task`
/// is one of those that write it.
///
/// # Errors
/// The store failed.
pub(crate) async fn pointer(ctx: &RunCtx, task: &TaskRow) -> Result<Option<String>, StoreError> {
    let writes = task.plans() || by_hand::writes(task);
    let Some(wave) = load(&ctx.store, &ctx.settings.project).await?.filter(|_| !writes) else { return Ok(None) };
    if wave.there {
        let plan = plan_on_main(ctx).await;
        let mut part = parts::part_for(&plan, &task.data.files);
        if let Some(file) = &part
            && !is_there(ctx, file).await
        {
            part = None;
        }
        return Ok(Some(parts::where_to_read(&plan, part.as_deref())));
    }
    let any = wave.count(&[State::There]) + wave.theirs_there > 0;
    Ok(any.then(|| {
        format!(
            "What others found out and planned for the whole project is in `docs/research/` and `docs/plan/`, and one \
             plan is made of it: `{PLAN}`, as soon as it is there. Read what your task touches before you begin."
        )
    }))
}
