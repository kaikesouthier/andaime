//! What is built before all it stands on is there: the next step of an outcome while the last one is in the
//! merge gate, and with a plan what nobody can try yet.
//!
//! A piece of work stands in the gate, with what is mended there, longer than it took to build. Once
//! its builder saw its step work (`prove`), the next piece starts from that work
//! ([`andaime_store::TaskData::builds_on`]): its branch begins where the other ends, and the gate takes
//! it when the other is on main. The gate makes real merges, so what both branches have is there once,
//! and what was mended meanwhile comes in like any other change of main.
//!
//! Where a plan says how the parts fit, nobody waits for what is made at the same time: an outcome is begun
//! though what it needs is still being built, and though its own test is still being written or mended. Its
//! steps are built one after the other ([`andaime_store::TaskData::in_advance`]), each shown by its builder's
//! own tests and judged by the gate like any other work, for the machine cannot get that far yet. As soon as
//! it can, the test says what is left to do, and only the test says that the outcome works.
//!
//! Where it can already, it is asked, though what the outcome needs does not work as a whole: on one night the
//! tests of twenty outcomes named a fault for hours, few of them had to do with what they waited for, and sixty
//! agents had nothing to do. The step it stops at is mended before more is built on it, a few times at most.

use super::next::{Case, Extra, builders_to_have, lost, step_has_what_it_needs, tries};
use super::round::Prover;
use super::write::{give_up, pieces, why};
use super::{needed, wave};
use crate::git::MAIN;
use crate::run::control::quote;
use crate::run::{RunCtx, repo};
use andaime_store::{OutcomeRow, OutcomeState, ProofResult, ProofRunRow, StoreError, TaskRow, TaskState, now_ms};
use std::fmt::Write as _;

/// So many pieces of an outcome may be in the gate, each on the one before, while the next is built.
/// More would all have to be mended after the lowest is sent back.
const IN_THE_GATE: usize = 2;
/// So many builders may give a step up that nobody can try yet. Then it waits until the machine can.
const TRIES_IN_ADVANCE: usize = 2;
/// So many pieces of work mend what the test of an outcome stops at while what it needs does not work. More of
/// them would look for the same fault, which may be the other one's.
pub(super) const TRIES_BEFORE_NEEDS: usize = 2;
/// A piece of work that ended longer ago does not count for that: main is another one by now.
const LATELY_MS: i64 = 4 * 3_600_000;
/// Why a task was handed back whose agent says that main does it already, where nothing can show that.
pub(in crate::run) const FOUND_DONE: &str = "satisfied_unproven";

/// Whether whoever had `task` says that main does it already.
fn found_done(task: &TaskRow) -> bool {
    task.data.last_failure.as_ref().is_some_and(|f| f.cause == FOUND_DONE)
}

/// Whether the merge gate must leave `task` until the piece it builds on, one of the tasks `open`, has
/// ended.
pub(crate) fn waits(task: &TaskRow, open: &[TaskRow]) -> bool {
    task.data.builds_on.as_ref().is_some_and(|below| open.iter().any(|t| t.id == *below && t.state.is_open()))
}

async fn below(ctx: &RunCtx, task: &TaskRow) -> Result<Option<TaskRow>, StoreError> {
    match &task.data.builds_on {
        Some(id) => ctx.store.task(id).await,
        None => Ok(None),
    }
}

/// The branch that the work on `task` starts from: main, or that of the piece it builds on while main
/// does not have it.
///
/// # Errors
/// The store failed.
pub(in crate::run) async fn starts_from(ctx: &RunCtx, task: &TaskRow) -> Result<String, StoreError> {
    let Some(below) = below(ctx, task).await?.filter(|t| t.state.is_open()) else { return Ok(MAIN.to_owned()) };
    let branch = repo::task_branch(&below);
    Ok(match ctx.repos.rev(&ctx.settings.project, &branch).await {
        Ok(Some(_)) => branch,
        Ok(None) => MAIN.to_owned(),
        Err(error) => {
            tracing::warn!(task = %task.id, %branch, %error, "could not look for the work a task builds on");
            MAIN.to_owned()
        }
    })
}

/// The run that the builder of `task` goes on from: `last`, the last on main, or that of the piece it
/// builds on until main was tried with it.
pub(super) async fn goes_on_from(
    ctx: &RunCtx,
    task: &TaskRow,
    last: Option<ProofRunRow>,
) -> Result<Option<ProofRunRow>, StoreError> {
    let Some(below) = below(ctx, task).await? else { return Ok(last) };
    let on_main = below.state == TaskState::Merged;
    if last.as_ref().is_some_and(|l| on_main && l.run.began > below.updated_at) || !(on_main || below.state.is_open()) {
        return Ok(last);
    }
    let further =
        |r: &ProofRunRow| last.as_ref().is_none_or(|l| r.run.proof >= l.run.proof && r.run.green > l.run.green);
    let run = ctx.store.proof_runs_of_task(&below.id).await?.pop().filter(further);
    Ok(run.or(last))
}

/// What a builder is told whose branch starts from the work of `below`.
pub(super) fn told(below: &TaskRow) -> String {
    format!(
        "\n### Your branch starts from the work of {0}\n\n{0} made the step before yours work. It is in the merge gate \
         and not on main yet, so your branch has its changes: build on them, and leave them as they are. If the gate \
         sends it back, its own builder mends it. Your work goes to main after it.\n",
        below.id
    )
}

/// What of `row` does not work yet though a step of it from `step` on needs it, in words.
pub(super) fn missing(row: &OutcomeRow, step: u32, all: &[(OutcomeRow, Option<ProofRunRow>)]) -> Vec<String> {
    let needs = (step..=row.steps().max(step)).flat_map(|step| row.data.needs_of(step));
    let mut missing: Vec<String> = Vec::new();
    for need in needs.filter(|need| !super::is_there(need, all)) {
        let (id, steps) = needed(need);
        let says = all.iter().find(|(o, _)| o.id == id).map_or("", |(o, _)| o.data.says.as_str());
        let first = steps.map_or_else(String::new, |n| format!(", its first {n} steps"));
        let one = format!("{id} ({}{first})", quote(says, 160));
        if !missing.contains(&one) {
            missing.push(one);
        }
    }
    missing
}

/// What the builder of a piece in advance is told, and the one who judges it. `missing`: what it stands on
/// that does not work yet. `tested`: the outcome has a test. `planned`: the project has a plan.
pub(super) fn told_in_advance(missing: &[String], tested: bool, planned: bool) -> String {
    let mut s = String::from("\n### Built in advance\n\n");
    if !missing.is_empty() {
        let _ = write!(
            s,
            "This outcome stands on {}, which others build at the same time and which does not work on main yet. It is \
             not part of this task: do not build it too, and put nothing in its place that stays in the product. ",
            missing.join(" and ")
        );
    }
    if !tested {
        s.push_str(
            "Its test is written at the same time by somebody who builds none of it: go by the words of the outcome. ",
        );
    }
    if planned {
        let _ = write!(
            s,
            "`{}` says how the parts fit, so build against the names, addresses and stored data it gives, and leave the \
             work on each part in its folder, for others build beside you. ",
            wave::PLAN_FILE
        );
    } else {
        s.push_str(
            "Build on what the repository has, with its names and forms, and stay out of what belongs to another \
             outcome, for others build beside you. ",
        );
    }
    s.push_str(
        "`prove` will most \
         likely stop before the step this task is for, so what is said about it above does not hold here: show with \
         tests of your own that the step works, call `finish`, and say in your report what could not be tried. As soon \
         as the machine can try the outcome that far it does, and the next piece of work goes on from this one.\n",
    );
    s
}

/// What the builder is told who mends what a test stops at while `missing`, which the outcome needs, does not work.
pub(super) fn told_before_needs(missing: &[String]) -> String {
    if missing.is_empty() {
        return String::new();
    }
    format!(
        "\n### What it stands on is not finished\n\nThis outcome stands on {}, which others build at the same time. Its \
         test gets as far as is said above, so that is what you mend. What the others lack is not part of this task: do \
         not build it too, and put nothing in its place that stays in the product. If nothing gets further before one of \
         them works, call `finish` with `blocked` and say which and why: then this waits for it.\n",
        missing.join(" and ")
    )
}

/// An outcome that nobody can try as far as its next step now, though a plan says how to build it.
pub(super) struct Early<'a> {
    row: &'a OutcomeRow,
    /// What its test said last on main, if that says anything.
    last: Option<&'a ProofRunRow>,
    /// So many of its steps are seen to.
    seen_to: u32,
}

impl<'a> Early<'a> {
    /// What it needs does not work yet.
    pub(super) fn before_its_needs(case: &'a Case) -> Self {
        let said = |l: &&ProofRunRow| l.run.proof == case.version && l.run.result != ProofResult::Broken;
        let last = case.last.as_ref().filter(said);
        Self { row: &case.row, last, seen_to: last.map_or(case.row.best, |l| l.run.green) }
    }

    /// Its test is mended. Where that was found wrong at a step, nobody knows whether the product is.
    pub(super) fn mended(case: &'a Case) -> Self {
        let early = Self::before_its_needs(case);
        Self { seen_to: early.seen_to + u32::from(early.last.is_some()), ..early }
    }

    /// It has no test yet.
    fn untested(row: &'a OutcomeRow) -> Self {
        Self { row, last: None, seen_to: row.best }
    }

    /// The step that its next piece is for, after those in `tasks`: one after the other. `None`: all of them
    /// are seen to, or nobody got on with this one.
    fn next_step(&self, tasks: &[TaskRow]) -> Option<u32> {
        let step = self.seen_to.max(built_early(tasks)) + 1;
        (step <= self.row.steps() && !given_up(tasks, step)).then_some(step)
    }
}

/// Whether nobody builds `step` in advance any more: enough of `tasks` tried it and gave up.
fn given_up(tasks: &[TaskRow], step: u32) -> bool {
    let early = tasks.iter().filter(|t| t.data.in_advance && t.state == TaskState::Replaced);
    early.filter(|t| t.data.step.unwrap_or(1) == step).count() >= TRIES_IN_ADVANCE
}

/// The last step that was built in advance, among `tasks`.
fn built_early(tasks: &[TaskRow]) -> u32 {
    // Whoever looks for it next would find the same. If it is not so, the test says it once it is there.
    let there = |t: &&TaskRow| t.data.in_advance && (t.state == TaskState::Merged || found_done(t));
    tasks.iter().filter(there).map(|t| t.data.step.unwrap_or(1)).max().unwrap_or(0)
}

impl Prover {
    /// Whether what the test of `case` stops at is mended though what the outcome needs does not work yet: that
    /// step was built, or those who built it in advance gave up, the test says what is wrong with it, and it was not
    /// looked for often lately. `recipe`: its version.
    ///
    /// Seen live: four builders in advance said that the test of a goal looked for what its test site did not have.
    /// Nobody heard them for a day, for the goal waited for another one, and nothing more was begun on it.
    pub(super) async fn goes_on_before_needs(&self, case: &Case, recipe: u32) -> Result<bool, StoreError> {
        let Some(last) = case.said(recipe) else { return Ok(false) };
        if !matches!(last.run.result, ProofResult::Wrong | ProofResult::CouldNotAct) {
            return Ok(false);
        }
        let tasks = pieces(self.ctx.store.outcome_tasks(self.ctx.run_id, &case.row.id).await?);
        if built_early(&tasks) <= last.run.green && !given_up(&tasks, last.run.green + 1) {
            return Ok(false);
        }
        let now = now_ms();
        let lately: Vec<_> = tasks.into_iter().filter(|t| now.saturating_sub(t.updated_at) < LATELY_MS).collect();
        Ok(tries(&case.row, &lately) < TRIES_BEFORE_NEEDS)
    }

    /// Has pieces of work begun on what nobody can try yet: the outcomes `early`, and those that have no test,
    /// which are none of `cases`. One at a time for each, and a first for all before one has its second; at
    /// most `room`, and no more than the team can have builders. Returns how many outcomes are worked on.
    pub(super) async fn in_advance(
        &self,
        mut early: Vec<Early<'_>>,
        cases: &[Case],
        room: usize,
    ) -> Result<usize, StoreError> {
        let ctx = &self.ctx;
        let mut rows = ctx.store.outcomes(&ctx.settings.project).await?;
        rows.retain(|row| row.state == OutcomeState::Active && !row.data.is_approval());
        early.extend(rows.iter().filter(|row| !cases.iter().any(|c| c.row.id == row.id)).map(Early::untested));
        early.sort_by_key(|e| e.row.rank);
        let (mut going, mut due) = (0, Vec::new());
        for early in early {
            let all = ctx.store.outcome_tasks(ctx.run_id, &early.row.id).await?;
            // Nobody who built for it may write its test, and who writes it is not known yet.
            let unclaimed = all.iter().any(|t| t.writes_test().is_some() && t.state.is_open() && t.owner.is_none());
            let tasks = pieces(all);
            if let Some(task) = tasks.iter().find(|t| lost(t, now_ms())) {
                give_up(ctx, task, &why(task)).await?; // the next look goes on from there
            } else if tasks.iter().any(|t| t.state.is_open()) {
                going += 1;
            } else if let Some(step) = early.next_step(&tasks).filter(|_| !unclaimed) {
                due.push((step, early, tasks));
            }
        }
        due.sort_by_key(|(step, ..)| *step);
        let builders = builders_to_have(ctx, &ctx.store.open_tasks(ctx.run_id).await?);
        for (step, early, tasks) in due.into_iter().take(builders) {
            if going >= room {
                break;
            }
            let extra = Extra { in_advance: Some(step), ..Extra::default() };
            going += usize::from(self.begin(early.row, early.last, &tasks, extra).await?);
        }
        Ok(going)
    }

    /// Hands out the next piece of work on an outcome whose open ones, among `tasks`, are all in the merge
    /// gate, if the machine saw the last of them get further than what it started from. `last`: the last
    /// run on main.
    pub(super) async fn ahead(
        &self,
        case: &Case,
        last: &ProofRunRow,
        tasks: &[TaskRow],
        cases: &[Case],
    ) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        let open: Vec<&TaskRow> = tasks.iter().filter(|t| t.state.is_open()).collect();
        let Some(below) = open.last() else { return Ok(()) };
        if open.len() > IN_THE_GATE || !open.iter().all(|t| t.own_piece() && t.state == TaskState::Gate) {
            return Ok(());
        }
        let Some(run) = ctx.store.proof_runs_of_task(&below.id).await?.pop() else { return Ok(()) };
        let from = goes_on_from(ctx, below, Some(last.clone())).await?;
        let further = run.run.green > from.map_or(0, |r| r.run.green);
        let same_test = (run.run.proof, run.run.recipe) == (last.run.proof, last.run.recipe);
        let says_what_next = matches!(run.run.result, ProofResult::Wrong | ProofResult::CouldNotAct);
        if further && same_test && says_what_next && step_has_what_it_needs(&case.row, run.run.green + 1, cases) {
            let extra = Extra { builds_on: Some(below.id.clone()), ..Extra::default() };
            self.begin(&case.row, Some(&run), tasks, extra).await?;
        }
        Ok(())
    }
}
