//! How an outcome without a proof gets one.
//!
//! The prover adds a task for it like any other, so an agent, its sandbox, its journal and its
//! place on the panel come with it. Such a task ([`TaskRow::writes_test`]) never reaches the
//! merge gate and leaves nothing in the product: at `finish` the machine reads the draft from the
//! task's branch, tries it ([`exam`](super::exam)), has the auditor read it, and keeps it. A draft
//! that passed its exam and was not kept is where the next writer goes on. A test that is there is
//! mended the same way: when it failed by itself, or was found wrong beside the product
//! ([`doubt`](super::doubt)).
//!
//! Without a plan the first test decides how the product starts, so the others wait for it, and each waits
//! for the tests of what its outcome needs. With one all of them are written at the same time
//! ([`beside`](super::beside)).

mod around;
mod desk;
mod hand_in;
mod handed;
mod measures;
mod one_by_one;
mod review;
mod try_test;
mod which_form;

pub(super) use desk::tests_that_work;
pub(super) use hand_in::end_without;
pub(crate) use hand_in::{HandIn, hand_in};
pub(super) use handed::Stop;
pub(crate) use review::words;
pub(super) use review::{Reading, read_by_auditor};
pub(crate) use try_test::{TRY_TEST, TryTestTool};

use super::again::End;
use super::beside::Given;
use super::doubt::Doubt;
use super::next::{Case, Width, free_seats, has_what_it_needs, working};
use super::round::Prover;
use super::words::Place;
use super::{beside, brief, draft, look, needed, script, wave};
use crate::run::plan::CONTROL_CLUSTER;
use crate::run::{RunCtx, RunEvent};
use andaime_agent::Role;
use andaime_store::{
    FOR_OUTCOMES, NewTask, OutcomeRow, OutcomeState, ProofResult, ProofRunRow, StoreError, TaskData, TaskRow, TaskState,
};
use desk::Desk;
use std::collections::{BTreeMap, BTreeSet};
use try_test::{Tried, remember, tried};

/// So many tests are written at once, and so many mended, in a small team ([`Width::tests`]).
const WRITERS: usize = 4;
/// So many tasks that brought no usable test, and it is given up for a while.
pub(super) const WRITE_TRIES: usize = 3;

/// The pieces of work on the product among `tasks`: all but those that write its test.
pub(crate) fn pieces(mut tasks: Vec<TaskRow>) -> Vec<TaskRow> {
    tasks.retain(|t| t.writes_test().is_none());
    tasks
}

/// The tasks for the test of `row` that ended since it was changed or a step of it worked.
fn ended<'a>(row: &OutcomeRow, tasks: &'a [TaskRow]) -> Vec<&'a TaskRow> {
    let ended = |t: &&TaskRow| t.writes_test().is_some() && !t.state.is_open() && t.updated_at > row.mark_at;
    tasks.iter().filter(ended).collect()
}

/// Why a task brought no test, in its writer's or the machine's words.
pub(super) fn why(task: &TaskRow) -> String {
    let said = task.data.last_failure.as_ref().map(|f| f.reason.trim()).filter(|r| !r.is_empty());
    said.unwrap_or("it ended without one").to_owned()
}

/// Whether the test of an outcome has to be mended: the last time it failed by itself, with the `recipe` of
/// today. What another test added to that since may have mended it.
fn fails_by_itself(case: &Case, recipe: u32) -> bool {
    let now = |l: &ProofRunRow| (l.run.proof, l.run.recipe) == (case.version, recipe);
    case.last.as_ref().is_some_and(|l| l.run.result == ProofResult::Broken && now(l))
}

/// The [`shared_cause`] of all outcomes that wait because the product cannot start as the recipe says. No
/// stand-in has such a name.
const THE_START: &str = "the start";

/// Why a test fails by itself that is no more its own than any other's: all of them share the stand-ins, and
/// one that does not start stops them all. One agent mends that.
fn shared_cause(case: &Case) -> Option<&str> {
    let detail = case.last.as_ref()?.run.detail.as_str();
    let (name, _) = detail.strip_prefix(script::STAND_IN)?.split_once('`')?;
    Some(name)
}

/// Whether a writer kept a test for `outcome` after `known`, the version it had when the look at all of them
/// began: their task is closed by now, and the test they wrote was not there yet.
pub(super) async fn kept_since(ctx: &RunCtx, outcome: &str, known: Option<u32>) -> Result<bool, StoreError> {
    Ok(super::proof(ctx, outcome).await?.map(|(version, _)| version) != known)
}

/// The cluster whose agents write tests and the list of outcomes.
pub(super) fn staffed(ctx: &RunCtx) -> Option<String> {
    let of = |role: Role| ctx.settings.clusters.iter().find(|c| c.role == role && c.agents > 0);
    of(Role::Researcher).or_else(|| of(Role::Builder)).map(|c| c.id.clone())
}

/// Takes a task out that its agent handed back or gave up on, or that nobody needs any more.
pub(super) async fn give_up(ctx: &RunCtx, task: &TaskRow, reason: &str) -> Result<(), StoreError> {
    match ctx.store.retire_task(ctx.run_id, &task.id, reason).await? {
        Ok(_) => {
            let why: String = reason.chars().take(200).collect();
            tracing::info!(task = %task.id, outcome = ?task.data.outcome, state = %task.state, %why, "a task was taken out");
            ctx.emit(RunEvent::Task { id: task.id.clone() });
        }
        Err(problem) => tracing::warn!(task = %task.id, %problem, "a task for the outcomes could not be ended"),
    }
    Ok(())
}

/// The agents that worked on the test of `outcome` (`tests`), or on the product for it: none of them does
/// the other, for who builds must not know the test. Nobody, where all agents of `cluster` did, or of all clusters
/// where agents move between them: those who were sent away for now help nobody.
pub(super) async fn strangers(
    ctx: &RunCtx,
    outcome: &str,
    cluster: &str,
    tests: bool,
) -> Result<Vec<String>, StoreError> {
    let mut of = ctx.store.outcome_tasks(ctx.run_id, outcome).await?;
    of.retain(|t| t.writes_test().is_some() == tests);
    let had = ctx.store.outcome_agents(ctx.run_id, outcome).await?;
    let mut had: BTreeSet<String> =
        had.into_iter().filter(|(task, _)| of.iter().any(|t| t.id == *task)).map(|(_, agent)| agent).collect();
    // One that was just given it has not begun yet.
    had.extend(of.into_iter().filter_map(|t| t.owner));
    let mut all = ctx.store.agents(ctx.run_id).await?;
    let moves = ctx.settings.pool.moves;
    all.retain(|a| !a.is_retired() && a.cluster != CONTROL_CLUSTER && (moves || a.cluster == cluster));
    let left = all.iter().any(|a| !had.contains(&a.id));
    Ok(if left { had.into_iter().collect() } else { Vec::new() })
}

impl Prover {
    /// Ends the open tasks for outcomes that are not on the list any more: what they make counts for
    /// nothing, and that is nobody's failure. What is in the merge gate already is let through.
    pub(super) async fn take_off(&self) -> Result<(), StoreError> {
        let ctx = &self.ctx;
        let mut on = ctx.store.outcomes(&ctx.settings.project).await?;
        on.retain(|row| row.state != OutcomeState::Retired);
        let open = ctx.store.open_tasks(ctx.run_id).await?;
        let off = |t: &&TaskRow| {
            let outcome = t.data.outcome.as_ref().filter(|_| t.writes_test().is_some() || t.own_piece());
            t.state != TaskState::Gate && outcome.is_some_and(|id| !on.iter().any(|row| row.id == *id))
        };
        for task in open.iter().filter(off) {
            let reason = "the outcome it was for is not on the list any more";
            for helper in open.iter().filter(|t| t.data.parent.as_ref() == Some(&task.id)) {
                give_up(ctx, helper, reason).await?;
            }
            give_up(ctx, task, reason).await?;
        }
        Ok(())
    }

    /// Has tests written for the outcomes that have none, in the order they are ranked, and those mended
    /// that are wrong: as many at once as there are agents without work. Returns whether one is on its way.
    pub(super) async fn write(&self) -> Result<bool, StoreError> {
        let ctx = &self.ctx;
        let cases = self.cases().await?;
        let of = |id: &str| cases.iter().find(|c| c.row.id == id);
        let recipe = super::recipe(ctx).await?.map(|(version, _)| version);
        let doubted = self.doubted(&cases, recipe.unwrap_or_default()).await?;
        let by_itself = |c: &Case| recipe.is_some_and(|recipe| fails_by_itself(c, recipe));
        let wrong = |c: &Case| by_itself(c) || doubted.contains(&c.row.id);
        let starts = |c: &Case| {
            c.last.as_ref().is_some_and(|l| l.run.result == ProofResult::NotStarted && !script::too_slow(&l.run))
        };
        let shared = |c: &Case| match shared_cause(c).filter(|_| by_itself(c)) {
            None if doubted.contains(&c.row.id) && starts(c) => Some(THE_START.to_owned()),
            cause => cause.map(str::to_owned),
        };
        // Without a plan the first test also says how the product is built and started: two would say it
        // twice. And nobody guesses at what another outcome gives where no plan says it.
        let first = recipe.is_none();
        let width = Width::of(ctx).await?;
        let together = width.planned && !first;
        let (mut open, mut mending) = (0, 0);
        let mut wanted = Vec::new();
        let mut mended = BTreeSet::new();
        for (row, _) in super::list(ctx).await? {
            let tasks = ctx.store.outcome_tasks(ctx.run_id, &row.id).await?;
            if let Some(task) = tasks.iter().find(|t| t.writes_test().is_some() && t.state.is_open()) {
                // Nobody works on it any more: the next one starts with what this one says.
                let moot = |c: &Case| recipe.is_some_and(|recipe| c.said(recipe).is_some()) && !wrong(c);
                if task.state == TaskState::Paused {
                    give_up(ctx, task, &why(task)).await?;
                } else if of(&row.id).is_some_and(moot) {
                    // What it stopped at was mended for all, or was no fault of its own.
                    give_up(ctx, task, "its test was tried since, and did not fail by itself").await?;
                    continue;
                } else {
                    *(if of(&row.id).is_some() { &mut mending } else { &mut open }) += 1;
                    mended.extend(of(&row.id).and_then(shared));
                    continue;
                }
            }
            let lacks = of(&row.id).is_none_or(wrong);
            let ready = together || row.data.all_needs().all(|need| of(needed(need).0).is_some());
            if row.state == OutcomeState::Active && row.data.kind != "approval" && lacks && ready {
                wanted.push((of(&row.id).is_some(), row));
            }
        }
        if wanted.is_empty() {
            return Ok(open + mending > 0);
        }
        // Until a wrong test is mended, builders work for nothing.
        wanted.sort_by_key(|(mends, row)| (!mends, row.rank));
        let mut seats = self.seats(&cases, width, wrong).await?.into_iter();
        let most = width.tests(WRITERS);
        for (mends, row) in wanted {
            let on = if mends { &mut mending } else { &mut open };
            if *on >= most || of(&row.id).and_then(shared).is_some_and(|cause| !mended.insert(cause)) {
                continue;
            }
            if first && !mends && *on > 0 {
                continue;
            }
            if kept_since(ctx, &row.id, of(&row.id).map(|c| c.version)).await? {
                continue;
            }
            let tasks = ctx.store.outcome_tasks(ctx.run_id, &row.id).await?;
            let tried = ended(&row, &tasks);
            if tried.len() >= WRITE_TRIES {
                self.no_test(&row, &tried).await?;
                continue;
            }
            // While nobody is free, they wait in the line of those who write tests before all else.
            let Some(cluster) = seats.next().or_else(|| staffed(ctx)) else { continue };
            if self.start(&row, mends, cluster).await? {
                *on += 1;
            }
        }
        Ok(open + mending > 0)
    }

    /// The cluster of each agent that is free to write a test: the researchers, then the builders whom no
    /// outcome with a test needs now, also not to begin on it in advance. `width`: so many outcomes may be
    /// worked on. `wrong`: whether an outcome's test is to be mended first.
    async fn seats(
        &self,
        cases: &[Case],
        width: Width,
        wrong: impl Fn(&Case) -> bool,
    ) -> Result<Vec<String>, StoreError> {
        let ctx = &self.ctx;
        let most = width.outcomes(working(cases));
        let open = ctx.store.open_tasks(ctx.run_id).await?;
        let mut begun = BTreeSet::new();
        for case in cases.iter().filter(|c| !has_what_it_needs(&c.row, cases)) {
            let all = ctx.store.outcome_tasks(ctx.run_id, &case.row.id).await?;
            if !width.in_advance() || all.iter().any(|t| t.data.in_advance) {
                begun.insert(case.row.id.clone());
            }
        }
        let can =
            |c: &&Case| c.row.state == OutcomeState::Active && !c.works() && !wrong(c) && !begun.contains(&c.row.id);
        let built =
            |c: &&Case| open.iter().any(|t| t.writes_test().is_none() && t.data.outcome.as_ref() == Some(&c.row.id));
        let (going, due): (Vec<&Case>, Vec<&Case>) = cases.iter().filter(can).partition(built);
        let kept = due.len().min(most.saturating_sub(going.len()));
        let of = |role: Role| {
            let free = free_seats(ctx, &open, role).into_iter();
            free.flat_map(|(cluster, seats)| std::iter::repeat_n(cluster, seats)).collect::<Vec<String>>()
        };
        let mut seats = of(Role::Researcher);
        seats.extend(of(Role::Builder).into_iter().skip(kept));
        Ok(seats)
    }

    /// Adds the task that writes or mends the test of `row`, for an agent of `cluster`.
    async fn start(&self, row: &OutcomeRow, mends: bool, cluster: String) -> Result<bool, StoreError> {
        let ctx = &self.ctx;
        let what = match Doubt::of(ctx, &row.id).await?.anew().filter(|_| mends) {
            Some(step) => format!("Write step {step} anew in the test of {}", row.id),
            None if mends => format!("Mend the test of {}", row.id),
            None => format!("Write the test of {}", row.id),
        };
        let says: String = row.data.says.chars().take(80).collect();
        let task = NewTask {
            key: "test".into(),
            title: format!("{what}: {says}"),
            kind: "research".into(),
            priority: "path".into(),
            deps: Vec::new(),
            data: TaskData {
                outcome: Some(row.id.clone()),
                files: vec![format!("{}/**", draft::folder(&row.id))],
                not_by: strangers(ctx, &row.id, &cluster, false).await?,
                created_by: FOR_OUTCOMES.into(),
                ..TaskData::default()
            },
            cluster,
        };
        super::add_task(ctx, task).await
    }

    /// Ends the attempts at a test for now, and the owner reads so.
    async fn no_test(&self, row: &OutcomeRow, tried: &[&TaskRow]) -> Result<(), StoreError> {
        let reason = |t: &TaskRow| match t.state {
            TaskState::Merged => "its test came, and was found wrong since".to_owned(),
            _ => why(t),
        };
        let reasons: Vec<String> = tried.iter().map(|t| format!("- {}: {}", t.id, reason(t))).collect();
        let end = End {
            why: format!("its test could not be written in {} tries", tried.len()),
            title: format!("Nobody could write a test for \"{}\" yet", row.data.says),
            details: reasons.join("\n"),
            waiting: String::new(),
        };
        self.rest(row, end).await
    }
}

/// What the owner wants, in their words: the brief, or the goal of a project that has none.
pub(super) async fn wanted(ctx: &RunCtx) -> Result<String, StoreError> {
    let brief = crate::brief::of(&ctx.store, &ctx.settings.project).await?;
    Ok(brief.map_or_else(|| ctx.settings.goal.clone(), |b| b.text))
}

/// What the packet of the agent that writes a test or the list of outcomes says.
///
/// # Errors
/// The store failed.
pub(crate) async fn tell_writer(ctx: &RunCtx, task: &TaskRow) -> Result<Option<String>, StoreError> {
    if task.writes_list() {
        return look::tell(ctx).await;
    }
    let Some(outcome) = task.writes_test() else { return Ok(None) };
    let Some(desk) = Desk::of(ctx, outcome).await? else { return Ok(None) };
    let (_, others) = desk.given();
    let mend = brief::Mend { said: &desk.said, wrong: &desk.wrong, starts: desk.starts, anew: desk.anew };
    let mend = desk.proof.is_some().then_some(mend);
    let (place, goal) = (Place::of(ctx).await?, wanted(ctx).await?);
    let begun = desk.begun.as_ref().map(|begun| (begun.task.as_str(), begun.why.as_str()));
    let mut told = brief::for_writer(&desk.row, &place, &others, &goal, (mend, begun));
    let all = super::list(ctx).await?;
    let untested = |id: &str| *id != *outcome && !desk.others.iter().any(|(o, _)| o.id == id);
    let open: Vec<&OutcomeRow> = all
        .iter()
        .map(|(o, _)| o)
        .filter(|o| untested(&o.id) && desk.row.data.all_needs().any(|need| needed(need).0 == o.id))
        .collect();
    let mut kin = beside::kin(&desk.row, &desk.others);
    kin.retain(|id| others.contains(id));
    told += &beside::for_writer(&desk.row, desk.fixed.is_some(), &open, &kin, wave::PLAN_FILE);
    let tasks = ctx.store.outcome_tasks(ctx.run_id, outcome).await?;
    let earlier: Vec<String> = ended(&desk.row, &tasks)
        .into_iter()
        .filter(|t| t.id != task.id && t.state != TaskState::Merged && begun.is_none_or(|(id, _)| id != t.id))
        .map(|t| format!("- {}: {}\n", t.id, why(t).replace('\n', "\n  ")))
        .collect();
    if !earlier.is_empty() {
        told += &format!("\n### Others tried before you and brought no test\n\n{}", earlier.concat());
    }
    Ok(Some(told))
}

/// The commands that lay into a writer's checkout what it starts from. What it has made of it since
/// stays. The machine remembers what it was, to tell its writer what is new later.
///
/// # Errors
/// The store failed.
pub(crate) async fn lay(ctx: &RunCtx, task: &TaskRow) -> Result<Vec<String>, StoreError> {
    if task.writes_list() {
        return look::lay(ctx).await;
    }
    let Some(outcome) = task.writes_test() else { return Ok(Vec::new()) };
    let Some(desk) = Desk::of(ctx, outcome).await? else { return Ok(Vec::new()) };
    let folder = draft::folder(outcome);
    let (files, tests) = desk.given();
    let mut commands = vec![script::lay(&folder, &files)];
    // One that goes on with its work has its folder from before, and hears of what is new since that was laid.
    let before = tried(ctx, &task.id).await?;
    if before.given.is_none() {
        let given = Some(Given::of(desk.recipe(), &tests));
        remember(ctx, &task.id, &Tried { given, ..before }).await?;
    }
    let goal = wanted(ctx).await?;
    if brief::shortened(&goal) && !Place::of(ctx).await?.brief {
        let parts = script::split(brief::GOAL_FILE, &goal);
        commands.extend(parts.into_iter().map(|part| script::lay_over(&folder, &BTreeMap::from([part]))));
    }
    Ok(commands)
}
