//! Work that builds on other waiting work is checked on top of it.
//!
//! The piece below ([`andaime_store::TaskData::builds_on`]) stands in the gate itself, and what builds
//! on it would stand behind it unlooked at. So an attempt at the upper piece is merged onto the branch
//! of the lower one: the diff, the audit and the checks are about what it changes itself, and what is
//! wrong with it is known early. It lands after the lower one, for only then its base is on main's
//! history; the landing lane checks it on main like anything else that passed on a main of before.
//!
//! What was found holds as long as the lower piece is in the gate as it was. When that is sent back,
//! the upper one waits, and is checked again on what becomes of it.
//!
//! Only with a landing lane ([`super::pooled`]). Without one an attempt lands on the very main it was
//! checked on, so the upper piece waits until the lower one is there.

use super::GateError;
use super::attempt::base_on_main;
use crate::git::MAIN;
use crate::run::{RunCtx, repo};
use andaime_store::{TaskRow, TaskState};

/// The cause of an attempt whose lower piece left the gate or changed.
pub(super) const MOVED: &str = "below_moved";
/// The cause of an attempt with a check that fails on the lower piece alone too.
pub(super) const FAILS: &str = "below_fails";

/// The branch and the commit an attempt is merged onto when it is not main.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Lower {
    pub branch: String,
    pub head: String,
}

/// What the commit an attempt was merged onto is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Ground {
    /// Main, or a main of before.
    Main,
    /// The work it builds on, as it stands in the gate.
    Lower(Lower),
    /// Neither: what was found on it holds no more.
    Gone,
}

/// Where an attempt at a task starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Start {
    Main,
    Lower(Lower),
    /// Nowhere: what it builds on is open and cannot be built on.
    Not,
}

/// Where an attempt at `task` starts now.
pub(super) async fn start(ctx: &RunCtx, task: &TaskRow) -> Result<Start, GateError> {
    let Some(id) = &task.data.builds_on else { return Ok(Start::Main) };
    let Some(lower) = ctx.store.task(id).await?.filter(|t| t.state.is_open()) else { return Ok(Start::Main) };
    if lower.state != TaskState::Gate || !super::pooled(ctx).await {
        return Ok(Start::Not);
    }
    let branch = repo::task_branch(&lower);
    let head = ctx.repos.rev(&ctx.settings.project, &branch).await?;
    Ok(head.map_or(Start::Not, |head| Start::Lower(Lower { branch, head })))
}

/// What `base`, which an attempt at `task` was merged onto, is now.
pub(super) async fn ground(ctx: &RunCtx, task: &TaskRow, base: &str) -> Result<Ground, GateError> {
    let project = &ctx.settings.project;
    // Asked before main is read: the lower piece may land in between, and then main has it.
    let start = start(ctx, task).await?;
    let main = ctx.repos.rev(project, MAIN).await?;
    if base_on_main(&ctx.repos, project, main.as_deref(), base).await? {
        return Ok(Ground::Main);
    }
    Ok(match start {
        Start::Lower(lower) if lower.head == base => Ground::Lower(lower),
        _ => Ground::Gone,
    })
}

/// Whether the gate leaves `task` for later: what it builds on cannot be built on now, or is still at
/// the commit `failed`, on which a check fails without it.
pub(super) async fn waits(ctx: &RunCtx, task: &TaskRow, failed: Option<&String>) -> Result<bool, GateError> {
    Ok(match start(ctx, task).await? {
        Start::Main => false,
        Start::Lower(lower) => failed == Some(&lower.head),
        Start::Not => true,
    })
}

/// Why an attempt at `task` ends whose ground is [`Ground::Gone`], if it was the work of another.
pub(super) fn moved(task: &TaskRow) -> Option<(&'static str, String)> {
    let lower = task.data.builds_on.as_ref()?;
    Some((MOVED, format!("{lower}, which {} builds on, left the gate or changed after the merge", task.id)))
}

/// Why an attempt ends whose check `name` fails on the work of `lower` alone too.
pub(super) fn fails(name: &str, lower: &Lower, detail: &str) -> String {
    format!(
        "The check `{name}` fails on {} at {} too, which this work builds on: {}",
        lower.branch,
        repo::short_commit(&lower.head),
        super::failure::clip(detail, 1024)
    )
}
