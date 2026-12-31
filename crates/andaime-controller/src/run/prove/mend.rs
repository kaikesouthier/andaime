//! Somebody used the product and found a fault, and a builder mends it: the machine runs the same scripts on the
//! builder's work, when they call `prove` and once more at `finish`.
//!
//! It happens as when the fault was found, in a copy without a network ([`trial::tried`]). A script shows what
//! happens, not that it is wrong, so nobody is held up by one more than once.

use super::Recipe;
use super::critic::{Faults, faults_of};
use super::round::idle_first;
use super::trial::{self, Again, At, Probe, Still};
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateError, GateExec, HubExec};
use crate::run::host::WorkerLink;
use crate::run::tools::{Committed, commit_work};
use crate::run::{Caller, RunCtx, repo};
use andaime_agent::HostResult;
use andaime_store::{StoreError, TaskRow};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::sync::Arc;

/// How often a task may have its scripts run before `finish`.
pub(super) const TRIES: u32 = 8;

/// The most shown of a command of the recipe, in characters.
const COMMAND: usize = 300;

/// What is kept of a task that mends such faults.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    tries: u32,
    /// The commit on which nothing of it happened any more.
    gone_at: String,
    /// `finish` refused once.
    refused: bool,
    /// Something of it was gone at the last `prove`, and something still happened.
    partly: bool,
    /// Its builder wanted to give it back all the same, and heard what would be lost.
    held: bool,
}

fn key(ctx: &RunCtx, task: &TaskRow) -> String {
    format!("mend.{}.{}", ctx.run_id, task.id)
}

async fn kept(ctx: &RunCtx, task: &TaskRow) -> Result<Kept, StoreError> {
    let text = ctx.store.meta(&key(ctx, task)).await?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default())
}

async fn keep(ctx: &RunCtx, task: &TaskRow, kept: &Kept) -> Result<(), StoreError> {
    let text = serde_json::to_string(kept).map_err(|_| StoreError::Encode("what came of a repair"))?;
    ctx.store.set_meta(&key(ctx, task), &text).await
}

/// Whether `task` mends what the machine can try again.
///
/// # Errors
/// The store failed.
pub(crate) async fn mends(ctx: &RunCtx, task: &TaskRow) -> Result<bool, StoreError> {
    Ok(faults_of(ctx, task).await?.is_some())
}

/// What `prove` answers for a task without an outcome.
pub(super) async fn prove(
    ctx: &RunCtx,
    link: &dyn WorkerLink,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
) -> Result<HostResult, StoreError> {
    let refuse = |why: &str| Ok(HostResult::error(format!("Error: {why}")));
    let Some(faults) = faults_of(ctx, task).await? else {
        return refuse("this task belongs to no outcome. Run your own tests, then call `finish`.");
    };
    if kept(ctx, task).await?.tries >= TRIES {
        return refuse(&format!("this task used its {TRIES} runs. Call `finish` when your own tests pass."));
    }
    let Committed { sha, note, .. } = match commit_work(link, ctx, caller, exec_id, task, "").await {
        Ok(done) => done,
        Err(why) => return refuse(&format!("{why}\nFix this, then call `prove` again.")),
    };
    let exec: Arc<dyn GateExec> = Arc::new(HubExec::of_run(ctx));
    let mut said = answer(ctx, &exec, (task, &sha, exec_id), &faults).await?;
    said.content += &note;
    Ok(said)
}

/// What `prove` says of the pushed `commit`.
async fn answer(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    (task, commit, exec_id): (&TaskRow, &str, &str),
    faults: &Faults,
) -> Result<HostResult, StoreError> {
    let refuse = |why: &str| Ok(HostResult::error(format!("Error: {why}")));
    let seen = match on(ctx, exec, (task, commit, exec_id), faults).await {
        Ok(Again::Seen(seen)) => seen,
        Ok(Again::NotStarted(why) | Again::NotBuilt(why)) => {
            return refuse(&format!("the product does not come up with your work. Mend that first:\n{why}"));
        }
        Ok(Again::Later) => return refuse("it could not be tried now. That costs no run: try once more."),
        Err(error) => {
            return refuse(&format!(
                "it could not be tried ({error}). That is not your work's fault and costs no run. Try once more, or \
                 call `finish` when your own tests pass."
            ));
        }
    };
    let mut kept = kept(ctx, task).await?;
    kept.tries += 1;
    if seen.iter().all(|(_, still)| *still == Still::Gone) {
        commit.clone_into(&mut kept.gone_at);
    }
    kept.partly = seen.iter().any(|(_, still)| *still == Still::Gone) && kept.gone_at != commit;
    keep(ctx, task, &kept).await?;
    let next = if seen.iter().any(|(_, still)| *still == Still::There) {
        let how = super::recipe(ctx).await?.map(|(_, recipe)| starts(&recipe)).unwrap_or_default();
        let left = TRIES.saturating_sub(kept.tries);
        format!("{how}Mend what still happens, then call `prove` again: {left} runs are left.")
    } else {
        "See that a test of your own covers each of them, then call `finish`.".to_owned()
    };
    Ok(HostResult::ok(format!("The machine ran the scripts of your task on your work:\n{}\n{next}", told(&seen))))
}

/// What `finish` answers, once, to whoever gives `task` back although they mended a part of it. Seen live: three
/// builders in a row closed the same hole and gave their work back for the script of another one, so none of it landed.
///
/// # Errors
/// The store failed.
pub(crate) async fn gives_up(ctx: &RunCtx, task: &TaskRow) -> Result<Option<HostResult>, StoreError> {
    let mut kept = kept(ctx, task).await?;
    if kept.held || !kept.partly {
        return Ok(None);
    }
    kept.held = true;
    keep(ctx, task, &kept).await?;
    Ok(Some(HostResult::error(
        "Error: a part of what this task is to mend is gone with your work, and all of that would be lost. A script \
         that still shows its fault holds nobody up. See that your own tests pass, then call `finish` with `outcome` = \
         `done`, and say in `done` what is mended, what is not, and why a script does not say what it should. Give the \
         task back only if what you have must not land.",
    )))
}

/// Whether the builder of `task` handed it in though they had heard that some of it still happens: they say that it
/// has to be so, or that the script does not tell.
///
/// # Errors
/// The store failed.
pub(super) async fn stands_by_it(ctx: &RunCtx, task: &TaskRow) -> Result<bool, StoreError> {
    Ok(kept(ctx, task).await?.refused)
}

/// What `finish` answers, once, when the work on `task`, pushed as `commit`, still has a fault that it is to mend.
/// What cannot be tried holds nobody up.
///
/// # Errors
/// The store failed.
pub(crate) async fn at_finish(
    ctx: &RunCtx,
    exec_id: &str,
    task: &TaskRow,
    commit: &str,
) -> Result<Option<HostResult>, StoreError> {
    let exec: Arc<dyn GateExec> = Arc::new(HubExec::of_run(ctx));
    refused(ctx, &exec, (task, commit, exec_id)).await
}

async fn refused(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    (task, commit, exec_id): (&TaskRow, &str, &str),
) -> Result<Option<HostResult>, StoreError> {
    let Some(faults) = faults_of(ctx, task).await? else { return Ok(None) };
    let mut kept = kept(ctx, task).await?;
    if kept.refused || kept.gone_at == commit {
        return Ok(None);
    }
    let seen = match on(ctx, exec, (task, commit, exec_id), &faults).await {
        Ok(Again::Seen(seen)) => seen,
        Ok(Again::NotStarted(_) | Again::NotBuilt(_) | Again::Later) => return Ok(None),
        Err(error) => {
            tracing::info!(task = %task.id, %error, "what was found could not be tried on the work that mends it");
            return Ok(None);
        }
    };
    if !seen.iter().any(|(_, still)| *still == Still::There) {
        return Ok(None);
    }
    kept.refused = true;
    keep(ctx, task, &kept).await?;
    Ok(Some(HostResult::error(format!(
        "Error: the machine ran the scripts of your task on your work, and what it is to mend still happens. The task \
         is not finished.\n{}\nMend it, then call `finish` again. Does the brief want it so, or does a script no longer \
         say what it should? Call `finish` again as it is, and say so in `done`.",
        told(&seen)
    ))))
}

/// Runs the scripts of `faults`, each for so many seconds, on the pushed `commit`.
async fn on(
    ctx: &RunCtx,
    exec: &Arc<dyn GateExec>,
    (task, commit, exec_id): (&TaskRow, &str, &str),
    Faults { probes, secs }: &Faults,
) -> Result<Again, GateError> {
    let Some((_, recipe)) = super::recipe(ctx).await? else { return Ok(Again::Later) };
    // The same call after a restart asks for the same execs in the same folder.
    let dir = repo::preflight_dir(&ctx.settings.project, &task.id, commit, &repo::fingerprint(exec_id));
    let workers = idle_first(ctx, exec.as_ref());
    let Some(worker) = workers.into_iter().find(|w| exec.seals(w, &dir)) else { return Err(GateError::NoWorker) };
    let _kept = exec.keep(&worker);
    let at = At { worker: &worker, main: commit, dir: &dir, court: &dir, ids: &format!("{exec_id}.mend") };
    let seen = Box::pin(trial::tried(ctx, exec, &recipe, at, (None, probes, *secs))).await;
    if let Err(error) = enqueue_dir_clean(ctx, &worker, &dir).await {
        tracing::warn!(task = %task.id, %worker, %error, "could not queue a checkout for cleanup");
    }
    seen
}

/// How the machine makes and starts the product. Seen live: a builder mended four faults in one of two copies of the
/// same program, had them tried eight times and gave up, for the machine starts the other copy.
fn starts(recipe: &Recipe) -> String {
    let of = |command: &str| repo::first_line(command.trim()).chars().take(COMMAND).collect::<String>();
    let mut s = String::from("The machine ");
    if !recipe.build.trim().is_empty() {
        let _ = write!(s, "builds it with `{}` and ", of(&recipe.build));
    }
    let all: Vec<String> = recipe.start.iter().map(|service| format!("`{}`", of(&service.start))).collect();
    let _ = writeln!(
        s,
        "starts {}. Does something still happen that you see gone in your own copy? Then follow these to the file that \
         really runs: another copy of what you changed may be the one.",
        all.join(", ")
    );
    s
}

/// What became of each fault, one line each.
fn told(seen: &[(Probe, Still)]) -> String {
    seen.iter().zip(1..).fold(String::new(), |mut s, ((probe, still), n)| {
        let says = repo::first_line(&probe.says);
        let _ = match still {
            Still::Gone => writeln!(s, "\n{n}. Gone: {says}"),
            Still::There => writeln!(s, "\n{n}. STILL HAPPENS: {says}"),
            Still::Unclear(why) => writeln!(s, "\n{n}. The script does not tell any more: {says}\n   {why}"),
        };
        s
    })
}

#[cfg(test)]
#[path = "mend_tests.rs"]
mod tests;
