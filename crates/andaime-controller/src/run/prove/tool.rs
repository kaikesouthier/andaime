//! `prove`: a builder tries its outcome on the product built from its own work.
//!
//! What it says never counts as the outcome working: only main does. It is there so that a
//! builder finds out before the merge what a customer would find after it. `finish` tries it too
//! ([`at_finish`]): work that does not bring its outcome further would wait for all checks and an
//! audit, and the next builder would then begin where this one did.

use super::ahead;
use super::claim;
use super::doubt::Doubt;
use super::mend;
use super::next;
use super::round::Site;
use super::stop::{at_one_place, counts, same_place};
use super::took;
use super::words::{Place, Told};
use super::write::pieces;
use super::{Proof, Recipe};
use crate::git::MAIN;
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateError, HubExec};
use crate::run::host::WorkerLink;
use crate::run::preflight::LinkExec;
use crate::run::tools::{Committed, commit_work};
use crate::run::{Caller, ControllerTool, RunCtx, repo};
use andaime_agent::HostResult;
use andaime_core::ToolSpec;
use andaime_store::{NewProofRun, OutcomeRow, ProofResult, ProofRunRow, StoreError, TaskRow, TaskState, now_ms};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub(crate) const PROVE: &str = "prove";
/// How often one task may try its outcome while the runs stop at the same place. One that stops
/// somewhere new starts the count again, and those that say nothing about the product are free.
pub(crate) const RUNS: usize = 6;
/// How often in all.
pub(crate) const MOST_RUNS: usize = 20;
/// What a run may take beyond the times its recipe and proof give, for the checkout and waiting.
pub(super) const AROUND: Duration = Duration::from_secs(600);

/// How often `finish` tries one and the same commit before it believes that it gets no further.
const SURE: usize = 2;

/// The runs of a task that count for how often it may try again: those since its work last came back
/// from the gate, for what is asked of it then is new.
pub(super) async fn runs_of(ctx: &RunCtx, task: &str) -> Result<Vec<ProofRunRow>, StoreError> {
    let back = ctx.store.last_sent_back(task).await?.unwrap_or(0);
    let mut runs = ctx.store.proof_runs_of_task(task).await?;
    runs.retain(|r| r.at > back);
    Ok(runs)
}

/// How often a task with these `runs`, oldest first, may still try its outcome.
pub(super) fn left(runs: &[ProofRunRow]) -> usize {
    let all = runs.iter().filter(|r| counts(r)).count();
    RUNS.saturating_sub(at_one_place(runs)).min(MOST_RUNS.saturating_sub(all))
}

/// See the module's docs.
pub(crate) struct ProveTool {
    link: Arc<dyn WorkerLink>,
}

impl ProveTool {
    #[must_use]
    pub(crate) fn new(link: Arc<dyn WorkerLink>) -> Self {
        Self { link }
    }

    async fn prove(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str) -> Result<HostResult, StoreError> {
        let refuse = |why: &str| Ok(HostResult::error(format!("Error: {why}")));
        let Some(task_id) = caller.task.as_deref() else { return refuse("you have no task.") };
        let Some(task) = ctx.store.task(task_id).await? else { return refuse("your task does not exist any more.") };
        if task.owner.as_deref() != Some(&caller.agent) || task.state != TaskState::Running {
            return refuse("your task is not running under you any more. Call `finish`.");
        }
        let Some((row, last)) = outcome_of(ctx, &task).await? else {
            return Box::pin(mend::prove(ctx, self.link.as_ref(), (caller, exec_id), &task)).await;
        };
        let Some(how) = How::of(ctx, &row.id).await? else {
            return refuse("there is no proof of this outcome yet. Run your own tests, then call `finish`.");
        };
        let mut runs = runs_of(ctx, task_id).await?;
        if left(&runs) == 0 {
            let all = runs.iter().filter(|r| counts(r)).count();
            return refuse(&format!(
                "this task used its {all} runs, the last ones without getting further. Call `finish` when your own \
                 tests pass: the machine tries the outcome on main after the merge."
            ));
        }
        let done = commit_work(self.link.as_ref(), ctx, caller, exec_id, &task, "").await;
        let Committed { sha: commit, worker, note } = match done {
            Ok(done) => done,
            Err(why) => return refuse(&format!("{why}\nFix this, then call `prove` again.")),
        };
        let run = match how.try_on(ctx, &self.link, (caller, exec_id), (&row, &commit, &worker)).await? {
            Ok(run) => run,
            Err(error) => {
                return refuse(&format!(
                    "the outcome could not be tried ({error}). That is not your work's fault and costs no run. Try \
                     once more, or call `finish` when your own tests pass."
                ));
            }
        };
        runs.push(run.clone());
        let place = Place::of(ctx).await?;
        let told = Told { place: &place, row: &row, last: last.as_ref(), earlier: &[], step: task.data.step };
        let mut text = told.for_prover(&run, left(&runs));
        if run.run.result != ProofResult::Green && Doubt::of(ctx, &row.id).await?.holds(how.proof.0) {
            text += claim::PROVES_NOTHING;
        }
        Ok(HostResult::ok(text + &note))
    }
}

#[async_trait]
impl ControllerTool for ProveTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: PROVE.into(),
            description: format!(
                "Try your task's outcome on the whole product, as a customer would use it, and see the first step \
                 that does not work. If your task came with scripts of what goes wrong, it runs those. Call it before \
                 `finish`. It takes a few minutes and you have {RUNS} runs for each place where it stops, so test the \
                 parts yourself first."
            ),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, _args: &Value) -> HostResult {
        self.prove(ctx, caller, exec_id).await.unwrap_or_else(|error| {
            tracing::warn!(agent = %caller.agent, %error, "an outcome could not be tried");
            HostResult::error(format!("Error: the outcome could not be tried: {error}. Try again."))
        })
    }
}

/// How an outcome is tried: the recipe of the product and the outcome's proof, with their versions.
pub(super) struct How {
    pub recipe: (u32, Recipe),
    pub proof: (u32, Proof),
}

impl How {
    /// Nothing while one of the two is missing.
    pub(super) async fn of(ctx: &RunCtx, outcome: &str) -> Result<Option<Self>, StoreError> {
        let both = (super::recipe(ctx).await?, super::proof(ctx, outcome).await?);
        Ok(if let (Some(recipe), Some(proof)) = both { Some(Self { recipe, proof }) } else { None })
    }

    /// Whether `run` was made in this way.
    pub(super) fn made(&self, run: &NewProofRun) -> bool {
        (run.recipe, run.proof) == (self.recipe.0, self.proof.0)
    }

    /// Whether a run made in this way can be compared with `run`.
    pub(super) fn compares(&self, run: &NewProofRun) -> bool {
        next::holds(run, self.recipe.0, self.proof.0)
    }

    /// Tries the outcome `row` on the product built from the pushed `commit`, and keeps the run with the
    /// caller's task. An error of the inner kind: it could not be tried, which says nothing of the work.
    async fn try_on(
        &self,
        ctx: &RunCtx,
        link: &Arc<dyn WorkerLink>,
        (caller, exec_id): (&Caller, &str),
        (row, commit, worker): (&OutcomeRow, &str, &str),
    ) -> Result<Result<ProofRunRow, GateError>, StoreError> {
        let (recipe, proof) = (&self.recipe.1, &self.proof.1);
        let task = caller.task.as_deref().unwrap_or_default();
        let worker = &super::where_to_try(ctx, &HubExec::of_run(ctx), [proof], worker);
        let began = now_ms();
        let times = 1 + u64::try_from(proof.through.len()).unwrap_or(0);
        let time = u64::from(recipe.build_secs) + times * u64::from(super::script::prove_secs(recipe, proof));
        let exec = LinkExec::new(ctx, link, caller, worker, Instant::now() + Duration::from_secs(time) + AROUND);
        let project = ctx.settings.project.clone();
        // The same call after a restart asks for the same execs in the same folder.
        let dir = repo::preflight_dir(&project, task, commit, &repo::fingerprint(exec_id));
        let cancel = CancellationToken::new();
        let site = Site { exec: &exec, cancel: &cancel, worker, dir: &dir, ids: &format!("{exec_id}.prove") };
        let tried = async {
            site.checkout(&project, commit).await?;
            if let Some(unbuilt) = site.build(recipe).await? {
                return Ok(unbuilt);
            }
            let what = (row.id.as_str(), proof, row.steps());
            let seen = site.prove_first(recipe, what).await?;
            let green = seen.result == ProofResult::Green;
            let hollow = if green { site.unplugged(recipe, what, 2, &seen).await? } else { None };
            Ok(took::judged(ctx, row, self.proof.0, hollow.unwrap_or(seen)).await?)
        };
        let seen: Result<_, GateError> = tried.await;
        if let Err(error) = enqueue_dir_clean(ctx, worker, &dir).await {
            tracing::warn!(task, %worker, %error, "could not queue a proof's checkout for cleanup");
        }
        let seen = match seen {
            Ok(seen) => seen,
            Err(error) => {
                tracing::warn!(task, %worker, %error, "an outcome could not be tried on a branch");
                return Ok(Err(error));
            }
        };
        let run = NewProofRun {
            project,
            outcome: row.id.clone(),
            proof: self.proof.0,
            recipe: self.recipe.0,
            commit: commit.to_owned(),
            worker: worker.to_owned(),
            task: Some(task.to_owned()),
            result: seen.result,
            green: seen.green,
            detail: seen.detail,
            log: seen.log,
            began,
            ms: now_ms().saturating_sub(began),
        };
        let id = ctx.store.add_proof_run(run.clone()).await?;
        tracing::info!(task, outcome = %row.id, result = %run.result, green = run.green, "a branch was tried");
        Ok(Ok(ProofRunRow { id, run, at: now_ms() }))
    }
}

/// What `finish` does with a piece of work after its outcome was tried on it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Tried {
    /// It brings the outcome further, or nothing says that it does not.
    Further,
    /// It does not, and its builder may go on: what it is told.
    NoFurther(String),
    /// It does not, and its builder has no runs left: what the next one is told.
    GivenUp(String),
}

/// Whether the work on `task`, pushed as `commit`, brings its outcome further than the work it started
/// from. A run on this very commit counts; one that got no further is made once more, for chance may
/// have had a part in it. Work that cannot be tried is not held up.
///
/// # Errors
/// The store failed.
pub(crate) async fn at_finish(
    ctx: &RunCtx,
    link: &Arc<dyn WorkerLink>,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    (commit, worker): (&str, &str),
) -> Result<Tried, StoreError> {
    let Some((row, last)) = outcome_of(ctx, task).await?.filter(|_| task.own_piece()) else {
        return Ok(Tried::Further);
    };
    if task.data.in_advance {
        return Ok(Tried::Further); // what it needs was not there: the next piece is measured
    }
    let Some(how) = How::of(ctx, &row.id).await? else { return Ok(Tried::Further) };
    if Doubt::of(ctx, &row.id).await?.holds(how.proof.0) {
        return Ok(Tried::Further); // a test that was found wrong holds nobody up
    }
    // What was tried in another way cannot be compared with.
    let Some(from) = last.filter(|l| how.compares(&l.run)) else { return Ok(Tried::Further) };
    // It stops at what is broken on main, which is not this work's to repair: nothing can be seen of it.
    let place = Place::of(ctx).await?;
    if (Told { place: &place, row: &row, last: Some(&from), earlier: &[], step: None }).waits_for_repair() {
        return Ok(Tried::Further);
    }
    let on_main = ctx.store.proof_runs_on_main(&row.project, &row.id, row.mark_at).await?;
    let known: Vec<&ProofRunRow> = on_main.iter().filter(|r| how.compares(&r.run)).chain([&from]).collect();
    let further = |run: &ProofRunRow| {
        let (now, then) = (&run.run, &from.run);
        now.green > then.green || (now.green == then.green && !known.iter().any(|k| same_place(&k.run, now)))
    };
    let mut runs = runs_of(ctx, &task.id).await?;
    let here = |runs: &[ProofRunRow]| -> Vec<ProofRunRow> {
        runs.iter().filter(|r| r.run.commit == commit && how.made(&r.run) && counts(r)).cloned().collect()
    };
    let mut tries = here(&runs);
    while tries.len() < SURE && !tries.iter().any(further) {
        let ids = format!("{exec_id}.{}", tries.len());
        match how.try_on(ctx, link, (caller, &ids), (&row, commit, worker)).await? {
            Ok(run) if counts(&run) => runs.push(run),
            Ok(_) | Err(_) => return Ok(Tried::Further),
        }
        tries = here(&runs);
    }
    let Some(run) = tries.last().filter(|_| !tries.iter().any(further)) else { return Ok(Tried::Further) };
    let told = Told { place: &Place::default(), row: &row, last: Some(&from), earlier: &[], step: None };
    Ok(match left(&runs) {
        0 => Tried::GivenUp(told.no_further(run)),
        left => Tried::NoFurther(told.handed_in_too_early(run, left)),
    })
}

/// The outcome `task` works on, and the run it goes on from: the last on main, or on the work it
/// builds on.
pub(super) async fn outcome_of(
    ctx: &RunCtx,
    task: &TaskRow,
) -> Result<Option<(OutcomeRow, Option<ProofRunRow>)>, StoreError> {
    let Some(id) = task.data.outcome.as_ref().filter(|_| task.writes_test().is_none()) else { return Ok(None) };
    let Some((row, last)) = super::list(ctx).await?.into_iter().find(|(row, _)| row.id == *id) else { return Ok(None) };
    if row.data.is_approval() {
        return Ok(None); // no test says whether it works: its task says all there is to know
    }
    let last = ahead::goes_on_from(ctx, task, last).await?;
    // What a test said that failed by itself is for whoever mends it.
    let last = last.filter(|l| !(task.data.in_advance && l.run.result == ProofResult::Broken));
    Ok(Some((row, last)))
}

/// What the packet of a builder says about the outcome of its task.
///
/// # Errors
/// The store failed.
pub(crate) async fn tell_builder(ctx: &RunCtx, task: &TaskRow) -> Result<Option<String>, StoreError> {
    let Some((row, last)) = outcome_of(ctx, task).await? else { return Ok(None) };
    let mut earlier = pieces(ctx.store.outcome_tasks(ctx.run_id, &row.id).await?);
    let below = |t: &TaskRow| task.data.builds_on.as_ref() == Some(&t.id);
    earlier.retain(|t| t.id != task.id && (!t.state.is_open() || below(t)));
    let runs = left(&runs_of(ctx, &task.id).await?);
    let (place, step) = (Place::of(ctx).await?, task.data.step);
    let told = Told { place: &place, row: &row, last: last.as_ref(), earlier: &earlier, step };
    let mut text = told.for_builder(runs);
    if let Some(below) = earlier.iter().find(|t| below(t) && t.state.is_open()) {
        text += &ahead::told(below);
    }
    text += &in_advance(ctx, task, &row, last.as_ref()).await?;
    if let Some((version, _)) = super::proof(ctx, &row.id).await?
        && Doubt::of(ctx, &row.id).await?.holds(version)
    {
        text += claim::PROVES_NOTHING;
    }
    if let Some(left) = earlier.last().filter(|t| t.state == TaskState::Replaced) {
        text += &left_behind(ctx, left).await;
    }
    Ok(Some(text))
}

/// What is said about a piece of work that is built before anybody can try it.
async fn in_advance(
    ctx: &RunCtx,
    task: &TaskRow,
    row: &OutcomeRow,
    last: Option<&ProofRunRow>,
) -> Result<String, StoreError> {
    if !task.data.in_advance {
        return Ok(String::new());
    }
    let missing = ahead::missing(row, last.map_or(0, |l| l.run.green) + 1, &super::list(ctx).await?);
    let (tested, planned) = (super::proof(ctx, &row.id).await?.is_some(), super::wave::ground(ctx).await?.planned);
    Ok(ahead::told_in_advance(&missing, tested, planned))
}

/// Where the work on `task` is, which was given up: nothing if it left none.
pub(super) async fn left_behind(ctx: &RunCtx, task: &TaskRow) -> String {
    let branch = repo::task_branch(task);
    let changed = ctx.repos.changed_files(&ctx.settings.project, MAIN, &branch).await.unwrap_or_default();
    if changed.is_empty() {
        return String::new();
    }
    format!(
        "\nWhat {} wrote is pushed and not on main, {} file(s) of it. Read it before you write anything (`git diff \
         origin/main...origin/{branch}`), and take from it what is right, change by change: never a whole file over one \
         of main.\n",
        task.id,
        changed.len()
    )
}

/// What the packet of an auditor says about the outcome of the task it reviews, and about what the
/// tries of it found.
///
/// # Errors
/// The store failed.
pub(crate) async fn tell_auditor(ctx: &RunCtx, task: &TaskRow) -> Result<Option<(String, String)>, StoreError> {
    let Some((row, last)) = outcome_of(ctx, task).await? else { return Ok(None) };
    let mut runs = ctx.store.proof_runs_of_task(&task.id).await?;
    runs.sort_by_key(|r| std::cmp::Reverse(r.id));
    let head = ctx.repos.rev(&ctx.settings.project, &repo::task_branch(task)).await.unwrap_or_else(|error| {
        tracing::warn!(task = %task.id, %error, "could not read the head of a task's branch");
        None
    });
    let (this, before): (Vec<_>, Vec<_>) = runs.iter().partition(|r| head.as_deref() == Some(&r.run.commit));
    let (place, step) = (Place::of(ctx).await?, task.data.step);
    let told = Told { place: &place, row: &row, last: last.as_ref(), earlier: &[], step };
    let mut asked = told.for_auditor() + &in_advance(ctx, task, &row, last.as_ref()).await?;
    let version = super::proof(ctx, &row.id).await?.map(|(version, _)| version);
    if let (Some(version), doubt) = (version, Doubt::of(ctx, &row.id).await?)
        && doubt.holds(version)
    {
        asked += claim::FOUND_WRONG;
    }
    Ok(Some((asked, told.tried(this.first().copied(), &before))))
}
