//! Proving outcomes: the machine builds the finished product, starts it and uses it as a
//! customer would.
//!
//! A project's outcomes ([`andaime_store::OutcomeRow`]) say in a customer's words what must be
//! true. For each there is a **proof**: a program that carries the steps out from outside and
//! prints one line for every step. The project's **recipe** says how to build and start the whole
//! product. Both are kept in the store, outside the repository, so no change of the project can
//! weaken them.
//!
//! - [`run_prover`] runs the proofs on main, in a clean checkout, when something landed. It never
//!   holds a merge back.
//! - A batch that is about to land is tried with the proofs of what works on main, beside its checks, and one
//!   that breaks some of it does not land ([`kept`]).
//! - Each outcome that does not work and has what it needs gets one piece of work at a time, straight
//!   from the machine ([`next`]), again and again, until it works or is stuck. Work that got further
//!   and is in the merge gate has the next piece built on it meanwhile ([`ahead`]).
//! - The builder of that piece runs the same proof on its own branch ([`tool`]).
//! - An outcome without a proof gets one written ([`write`]): by an agent that builds none of it,
//!   tried on a small pretend product and on that product with each of its faults ([`exam`]), and
//!   approved by the auditor. With a plan all of them are written at the same time ([`beside`]).
//! - Before the auditor reads it, it is tried on products of somebody who knows only the outcome's words
//!   ([`outsider`]).
//! - Before the first work with a test, and when work brought an outcome no further, the auditor
//!   compares the test with the product before anybody builds ([`doubt`]): a test that is wrong is
//!   mended. Work that only moved the place where the test stops got further too ([`stop`]). At the third piece of
//!   work without a new step somebody looks for the cause alone, and builds nothing ([`cause`]).
//! - A product is kept from the addresses that are only there for tests ([`doors`]).
//! - Whoever judges a test is told where the recipe seems to start a program that only plays the product ([`played`]).
//! - What worked once and broke is repaired first, and whoever repairs it reads what landed since
//!   ([`broke`]).
//! - What was given up is tried again after a pause ([`again`]).
//! - Before all that, many agents find things out and plan at once, and one makes one plan of it
//!   ([`wave`]): until that is there no test is written and nothing is built. Then many build its first
//!   slice at once, and as many outcomes as the team can carry are worked on.
//! - The outcomes themselves come from the owner's brief ([`look`]): an agent reads it and writes
//!   the list, code and the auditor check it, and what the owner says later changes it.
//! - Whether something looks and feels right no test says: the owner is shown it and asked ([`yours`]).
//!
//! # What a proof can count on
//!
//! It runs in the checkout with `PROOF` (the folder with its files and the recipe's), `RUN` (a
//! new, empty folder for the product's data), `SEED` (a text that is new in every run) and
//! `RESTART` (`sh "$RESTART"` stops the product, starts it with the same data and waits until it
//! is ready). For step 1, 2, … it prints `STEP 1 ok`, or `STEP 2 wrong <what it found>` (carried
//! out, but not true) or `STEP 2 stuck <what it looked for>` (it could not be carried out), and
//! ends there. `NOTE <text>` is for the owner alone, and `WENT <text>` before a step that did not
//! work says what was asked last and what came back. Beside its files lies `robot.py` ([`robot`]), which reads
//! pages and fills in forms as a person does, for proofs written in Python. What is hard to play for the pretend product
//! that a proof is tried on is there ready to use ([`ready`]).

mod again;
pub(crate) mod ahead;
mod apart;
mod beside;
mod brief;
mod broke;
mod brought;
mod cause;
pub(crate) mod claim;
mod clock;
pub(crate) mod critic;
pub(crate) mod doors;
mod doubt;
mod draft;
mod exam;
pub(crate) mod kept;
mod left;
pub mod look;
pub(crate) mod mend;
pub(crate) mod next;
mod outcome;
mod outsider;
mod places;
pub(super) mod played;
pub(crate) mod pleasing;
mod proof;
mod ready;
mod recipe;
mod robot;
mod round;
mod script;
mod session;
mod shaky;
pub mod shown;
mod standing;
mod stop;
mod took;
pub(crate) mod tool;
mod travel;
mod trial;
mod walk;
pub mod wave;
pub(crate) mod words;
pub(crate) mod write;
pub(crate) mod yours;

pub use apart::run_apart;
pub(crate) use critic::is_through;
pub use critic::run_critic;
pub(in crate::run) use doubt::{is_wrong, owner_decided, waiting_mend, wrong_tests};
pub(crate) use round::ask_now;
pub use round::run_prover;
pub(crate) use script::lay_over;
pub use walk::run_walker;
pub(crate) use write::words;
pub use yours::run_yours;

use super::{RunCtx, RunEvent};
use andaime_store::{NewTask, OutcomeRow, OutcomeState, ProofRunRow, Store, StoreError, TaskRow};
use futures::try_join;
pub use outcome::{check_words, valid_id};
pub(crate) use outcome::{needed, unfit};
pub use proof::{Fault, Pretend, Proof};
use proof::{MAX_PACKED_BYTES, check_size};
use recipe::{PRETEND, START_SECS, check_files};
pub use recipe::{Recipe, Service};
use robot::{HEARS, HEARS_TEXT, ROBOT, ROBOT_TEXT};
pub use standing::{Standing, standing};
pub(crate) use standing::{Tally, asks, is_there};

/// The most outcomes a project may have at once.
pub(crate) const MAX_OUTCOMES: usize = 40;

/// The variables that give the tests of this project whole machines of their own.
pub(crate) fn machines(ctx: &RunCtx) -> Vec<String> {
    ctx.hub.services().map(|all| all.with_places(&ctx.settings.project)).unwrap_or_default()
}

/// The worker for a try of all `proofs` that an agent on the worker `own` asked for: another one where `own` does
/// not reach the machines that one of them makes.
pub(crate) fn where_to_try<'a>(
    ctx: &RunCtx,
    exec: &dyn super::gate::GateExec,
    proofs: impl IntoIterator<Item = &'a Proof>,
    own: &str,
) -> String {
    let from = ctx.hub.services().and_then(|all| all.place_workers(&ctx.settings.project));
    let Some(from) = from.filter(|from| !from.contains(own)) else {
        return own.to_owned();
    };
    let machines = machines(ctx);
    if !proofs.into_iter().any(|proof| proof.makes_machines(&machines)) {
        return own.to_owned();
    }
    round::idle_first(ctx, exec).into_iter().find(|w| from.contains(w)).unwrap_or_else(|| own.to_owned())
}

/// The project's outcomes that count, in order, with their last runs on main.
///
/// # Errors
/// The store failed.
pub(crate) async fn list(ctx: &RunCtx) -> Result<Vec<(OutcomeRow, Option<ProofRunRow>)>, StoreError> {
    list_of(&ctx.store, &ctx.settings.project).await
}

/// Whether `task` is a piece of an outcome that is worked on now and does not work on main: the product, or its test.
///
/// # Errors
/// The store failed.
pub(crate) async fn is_missing(ctx: &RunCtx, task: &TaskRow) -> Result<bool, StoreError> {
    let Some(id) = task.data.outcome.as_ref().filter(|_| !task.data.in_advance) else { return Ok(false) };
    let of = |(row, last): &(OutcomeRow, Option<ProofRunRow>)| {
        row.id == *id && row.state == OutcomeState::Active && standing(row, last.as_ref()) != Standing::Works
    };
    Ok(list(ctx).await?.iter().any(of))
}

/// [`list`], for a project that may not run.
///
/// # Errors
/// The store failed.
pub(crate) async fn list_of(
    store: &Store,
    project: &str,
) -> Result<Vec<(OutcomeRow, Option<ProofRunRow>)>, StoreError> {
    let (mut rows, mut last) = try_join!(store.outcomes(project), store.last_proof_runs(project))?;
    rows.retain(|o| o.state != OutcomeState::Retired);
    Ok(rows
        .into_iter()
        .map(|o| {
            let run = last.remove(&o.id);
            (o, run)
        })
        .collect())
}

/// Whether the project is steered by outcomes, or will be once its brief is read. A store that
/// cannot be read says no: the caller's own reads fail next.
pub(crate) async fn steers(ctx: &RunCtx) -> bool {
    has_outcomes(&ctx.store, &ctx.settings.project).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "could not read the project's outcomes");
        false
    })
}

/// Whether `project` has an outcome that is not retired, or a brief they are made from.
///
/// # Errors
/// The store failed.
pub(crate) async fn has_outcomes(store: &Store, project: &str) -> Result<bool, StoreError> {
    let some = store.outcomes(project).await?.iter().any(|o| o.state != OutcomeState::Retired);
    Ok(some || crate::brief::of(store, project).await?.is_some())
}

/// Whether every outcome works on `main`, one and the same commit, and they are what the owner's
/// brief asks for: that is what the project is done by. One that only waits for the owner's look holds
/// nothing up. `None`: it has no outcomes.
///
/// # Errors
/// The store failed.
pub(crate) async fn all_work(ctx: &RunCtx, main: &str) -> Result<Option<Result<Tally, String>>, StoreError> {
    let all = list(ctx).await?;
    if all.is_empty() {
        return Ok(None);
    }
    if look::pending(&ctx.store, &ctx.settings.project).await? {
        return Ok(Some(Err("the list of outcomes, which does not follow the owner's brief yet".into())));
    }
    let open: Vec<&str> = all
        .iter()
        .filter(|(row, last)| {
            let here = last.as_ref().filter(|l| l.run.commit == main);
            standing(row, here) != Standing::Works && !row.data.look.is_open()
        })
        .map(|(row, _)| row.id.as_str())
        .collect();
    Ok(Some(if open.is_empty() { Ok(Tally::of(&all)) } else { Err(open.join(", ")) }))
}

/// Adds a task that the machine thought of itself. Returns whether it is there now.
pub(super) async fn add_task(ctx: &RunCtx, task: NewTask) -> Result<bool, StoreError> {
    Ok(added(ctx, task).await?.is_some())
}

/// Adds a task that the machine thought of itself. Returns its id, if it is there now.
async fn added(ctx: &RunCtx, task: NewTask) -> Result<Option<String>, StoreError> {
    let title = task.title.clone();
    match ctx.store.add_tasks(ctx.run_id, vec![task]).await? {
        Ok(ids) => {
            tracing::info!(task = ?ids, %title, "the machine added a task");
            let id = ids.first().cloned();
            for id in ids {
                ctx.emit(RunEvent::Task { id });
            }
            ctx.emit(RunEvent::Plan);
            Ok(id)
        }
        Err(problem) => {
            tracing::warn!(%title, %problem, "a task of the machine's own could not be added");
            Ok(None)
        }
    }
}

/// The project's recipe and its version.
pub(crate) async fn recipe(ctx: &RunCtx) -> Result<Option<(u32, Recipe)>, StoreError> {
    let Some((version, body)) = ctx.store.proof(&ctx.settings.project, None).await? else { return Ok(None) };
    serde_json::from_value(body).map(|r| Some((version, r))).map_err(|_| StoreError::Encode("the recipe"))
}

/// The recipe as it was in `version`.
pub(super) async fn recipe_at(ctx: &RunCtx, version: u32) -> Result<Option<Recipe>, StoreError> {
    let Some(body) = ctx.store.recipe_at(&ctx.settings.project, version).await? else { return Ok(None) };
    serde_json::from_value(body).map(Some).map_err(|_| StoreError::Encode("an earlier recipe"))
}

/// An outcome's proof and its version.
pub(crate) async fn proof(ctx: &RunCtx, outcome: &str) -> Result<Option<(u32, Proof)>, StoreError> {
    let Some((version, body)) = ctx.store.proof(&ctx.settings.project, Some(outcome)).await? else { return Ok(None) };
    let mut proof: Proof = serde_json::from_value(body).map_err(|_| StoreError::Encode("a proof"))?;
    if !proof.through.is_empty()
        && proof.installs(&machines(ctx))
        && let Some((_, recipe)) = recipe(ctx).await?
    {
        proof.goes_past(&recipe);
    }
    Ok(Some((version, proof)))
}

#[cfg(test)]
#[path = "prove/tests.rs"]
pub(crate) mod loop_tests;

#[cfg(test)]
#[path = "prove_tests.rs"]
mod tests;
