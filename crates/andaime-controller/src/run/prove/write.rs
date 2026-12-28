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

use super::again::End;
use super::beside::{self, Given};
use super::brief;
use super::doubt::Doubt;
use super::draft::{self, Draft};
use super::exam::{self, Exam, Other, Paper, Past};
use super::look;
use super::next::{Case, Width, free_seats, has_what_it_needs, working};
use super::round::{Prover, Site};
use super::script;
use super::wave;
use super::words::Place;
use super::{Proof, Recipe, Standing, needed, standing};
use crate::git::MAIN;
use crate::run::gate::audit::{Audit, Question, judge};
use crate::run::gate::settle::enqueue_dir_clean;
use crate::run::gate::{GateError, GateExec, HubExec};
use crate::run::host::WorkerLink;
use crate::run::preflight::LinkExec;
use crate::run::tools::{Committed, commit_work, lay_beside};
use crate::run::{Caller, ControllerTool, RunCtx, RunEvent, repo};
use andaime_agent::{HostResult, Role};
use andaime_core::ToolSpec;
use andaime_store::{
    FOR_OUTCOMES, FinishOutcome, Level, NewEvent, NewTask, OutcomeData, OutcomeRow, OutcomeState, OutcomeStep,
    ProofResult, ProofRunRow, StoreError, TaskData, TaskRow, TaskState,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub(crate) const TRY_TEST: &str = "try_test";
/// So many tests are written at once, and so many mended, in a small team ([`Width::tests`]).
const WRITERS: usize = 4;
/// So many tasks that brought no usable test, and it is given up for a while.
pub(super) const WRITE_TRIES: usize = 3;
/// So many times the auditor may send one task's test back.
const REVIEWS: usize = 5;
/// So many times a finished test is fitted to what others kept in the same minutes.
const FITS: u32 = 4;
/// What an exam may take beyond the times its recipe and proof give, for the checkout and waiting.
const AROUND: Duration = Duration::from_secs(900);
/// No exam takes longer.
const EXAM_AT_MOST: Duration = Duration::from_secs(2 * 3600);
/// The auditor has so long for one test.
const REVIEW_BUDGET: Duration = Duration::from_secs(900);
/// While the audit model cannot be used, it is asked again this often, for so long.
const AUDIT_AGAIN: Duration = Duration::from_secs(60);
const AUDIT_WAITS: u32 = 60;

/// One proof is kept at a time: each may add to the recipe that all of them share.
static KEEP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
/// the other, for who builds must not know the test. Nobody, where all agents of `cluster` did.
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
    all.retain(|a| a.cluster == cluster);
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
        let starts = |c: &Case| c.last.as_ref().is_some_and(|l| l.run.result == ProofResult::NotStarted);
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
        let reasons: Vec<String> = tried.iter().map(|t| format!("- {}: {}", t.id, why(t))).collect();
        let end = End {
            why: format!("its test could not be written in {} tries", tried.len()),
            title: format!("Nobody could write a test for \"{}\" yet", row.data.says),
            details: reasons.join("\n"),
            waiting: String::new(),
        };
        self.rest(row, end).await
    }
}

/// An outcome, the recipe and its version, the proof it has, and the other outcomes with theirs.
struct Desk {
    row: OutcomeRow,
    recipe: Option<(u32, Recipe)>,
    /// The recipe of the plan, where nothing works by it yet: a new test only adds to it.
    fixed: Option<Recipe>,
    proof: Option<Proof>,
    /// What the proof it has said the last time it ran, where it is to be mended.
    said: String,
    /// Why it was found wrong beside the product. Empty: it failed by itself.
    wrong: Vec<String>,
    /// That is about how the product is built and started.
    starts: bool,
    /// The step that is to be written anew instead of mended.
    anew: Option<u32>,
    others: Vec<(OutcomeRow, Proof)>,
    /// Those of them that work today.
    work: Vec<String>,
    /// How many steps of each its test found working the last time, where any did.
    green: BTreeMap<String, u32>,
    /// What an earlier task left, where there is no proof yet.
    begun: Option<Begun>,
}

/// A draft that noticed every wrong product and still was not kept, or the test of an outcome that says
/// something else since.
struct Begun {
    /// Whose it is: a task, in most cases.
    task: String,
    files: BTreeMap<String, String>,
    why: String,
    /// What the auditor asked for so far.
    asked: Vec<String>,
}

impl Begun {
    /// The last one of `row`, if any.
    async fn of(ctx: &RunCtx, row: &OutcomeRow) -> Result<Option<Self>, StoreError> {
        let mut tasks = ctx.store.outcome_tasks(ctx.run_id, &row.id).await?;
        tasks.retain(|t| t.writes_test().is_some() && !t.state.is_open());
        tasks.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        let dropped = ctx.store.dropped_proof(&row.project, &row.id).await?;
        for task in tasks {
            if dropped.as_ref().is_some_and(|(at, _)| *at > task.updated_at) {
                break;
            }
            let Tried { files, asked, .. } = tried(ctx, &task.id).await?;
            if !files.is_empty() {
                return Ok(Some(Self { why: why(&task), task: task.id, files, asked }));
            }
        }
        let Some((_, body)) = dropped else { return Ok(None) };
        let proof: Proof = serde_json::from_value(body).map_err(|_| StoreError::Encode("a proof"))?;
        Ok(Some(Self {
            task: "an earlier writer".to_owned(),
            files: draft::given(None, &[], Some((row, &proof))),
            why: "The outcome says something else since then. Compare every step above with what the test does."
                .to_owned(),
            asked: Vec::new(),
        }))
    }
}

impl Desk {
    async fn of(ctx: &RunCtx, outcome: &str) -> Result<Option<Self>, StoreError> {
        let (mut found, mut others, mut work, mut green) = (None, Vec::new(), Vec::new(), BTreeMap::new());
        let doubt = Doubt::of(ctx, outcome).await?;
        for (row, last) in super::list(ctx).await? {
            let proof = super::proof(ctx, &row.id).await?;
            if row.id == outcome {
                let wrong = proof.as_ref().is_some_and(|(version, _)| doubt.holds(*version));
                let said = last.filter(|l| wrong || l.run.result == ProofResult::Broken).map(|l| l.run.detail);
                let wrong = if wrong { doubt.wrong.clone() } else { Vec::new() };
                found = Some((row, proof.map(|(_, proof)| proof), said.unwrap_or_default(), wrong));
            } else if let Some((version, proof)) = proof {
                if standing(&row, last.as_ref()) == Standing::Works {
                    work.push(row.id.clone());
                }
                if let Some(last) = last.filter(|l| l.run.proof == version && l.run.green > 0) {
                    green.insert(row.id.clone(), last.run.green);
                }
                others.push((row, proof));
            }
        }
        let Some((row, proof, said, wrong)) = found else { return Ok(None) };
        // What does a part of the same comes first: that is what it has to do again.
        let kin = beside::kin(&row, &others);
        others.sort_by_key(|(o, _)| {
            (!kin.contains(&o.id), !row.data.all_needs().any(|need| needed(need).0 == o.id), o.rank)
        });
        let begun = if proof.is_none() { Begun::of(ctx, &row).await? } else { None };
        let anew = doubt.anew().filter(|_| !wrong.is_empty());
        let starts = doubt.starts && !wrong.is_empty();
        let recipe = super::recipe(ctx).await?;
        let fixed = if proof.is_none() && work.is_empty() { wave::says_start(ctx).await? } else { None };
        Ok(Some(Self { row, recipe, fixed, proof, said, wrong, starts, anew, others, work, green, begun }))
    }

    fn recipe(&self) -> Option<&Recipe> {
        self.recipe.as_ref().map(|(_, recipe)| recipe)
    }

    /// The version of the recipe; 0 where there is none.
    fn version(&self) -> u32 {
        self.recipe.as_ref().map_or(0, |(version, _)| *version)
    }

    /// Whether `call` began an exam of `task` before the controller started again. Then the recipe is as it was for
    /// that: the exam goes on, and is fitted to what others changed since when it is over.
    async fn goes_on(&mut self, ctx: &RunCtx, task: &str, call: &str) -> Result<bool, StoreError> {
        let Some(begun) = tried(ctx, task).await?.begun.filter(|begun| begun.call == call) else { return Ok(false) };
        if begun.recipe != self.version()
            && let Some(recipe) = super::recipe_at(ctx, begun.recipe).await?
        {
            self.recipe = Some((begun.recipe, recipe));
        }
        Ok(true)
    }

    /// The tests that were perhaps written beside this one. One that is mended was there before them, and they
    /// agree with it.
    fn beside(&self) -> &[(OutcomeRow, Proof)] {
        if self.proof.is_some() { &[] } else { &self.others }
    }

    /// What is laid into the writer's folder, with as many of the other proofs as one command
    /// can carry, and the outcomes they are of.
    fn given(&self) -> (BTreeMap<String, String>, Vec<String>) {
        let mend = self.proof.as_ref().map(|proof| (&self.row, proof));
        let size = |files: &BTreeMap<String, String>| files.values().map(|t| script::pack(t).len()).sum::<usize>();
        let mut n = self.others.len();
        loop {
            let shown = self.others.get(..n).unwrap_or_default();
            let mut files = draft::given(self.recipe(), shown, mend);
            files.extend(self.begun.iter().flat_map(|begun| begun.files.clone()));
            if n == 0 || size(&files) <= super::MAX_PACKED_BYTES {
                return (files, shown.iter().map(|(row, _)| row.id.clone()).collect());
            }
            n -= 1;
        }
    }
}

/// The tests of other outcomes that work today, what `outcome` needs first, as many as one command
/// can carry beside its own.
pub(super) async fn tests_that_work(ctx: &RunCtx, outcome: &str) -> Result<Vec<(OutcomeRow, Proof)>, StoreError> {
    let Some(mut desk) = Desk::of(ctx, outcome).await? else { return Ok(Vec::new()) };
    desk.others.retain(|(row, _)| desk.work.contains(&row.id));
    let shown = desk.given().1.len();
    desk.others.truncate(shown);
    Ok(desk.others)
}

/// What the owner wants, in their words: the brief, or the goal of a project that has none.
async fn wanted(ctx: &RunCtx) -> Result<String, StoreError> {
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

/// What the machine remembers of a task that writes a test.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Tried {
    /// The draft that passed its exam, and the recipe it was tried with.
    digest: String,
    recipe: u32,
    report: String,
    /// How often the auditor sent the test back.
    reviews: usize,
    /// The files of that draft, for the next writer if this one brings no test.
    files: BTreeMap<String, String>,
    /// What the auditor asked for each time, the newest last.
    asked: Vec<String>,
    /// The draft the auditor approved.
    approved: String,
    /// What its writer knows of the recipe and the other tests.
    given: Option<Given>,
    /// What its exams found out about the other outcomes.
    past: BTreeMap<String, Past>,
    /// The exam that was begun last.
    begun: Option<Sitting>,
}

/// Where an exam takes place. Some take more than an hour. After a restart of the controller the same call is made
/// once more, and goes on where it was as long as it asks the same worker for the same: main may have moved, and
/// another test may have changed the recipe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Sitting {
    /// The call that asked for it.
    call: String,
    main: String,
    worker: String,
    /// The version of the recipe.
    #[serde(default)]
    recipe: u32,
}

fn tried_key(task: &str) -> String {
    format!("test.{task}")
}

async fn tried(ctx: &RunCtx, task: &str) -> Result<Tried, StoreError> {
    let text = ctx.store.meta(&tried_key(task)).await?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
}

async fn remember(ctx: &RunCtx, task: &str, tried: &Tried) -> Result<(), StoreError> {
    let text = serde_json::to_string(tried).map_err(|_| StoreError::Encode("a test's exam"))?;
    ctx.store.set_meta(&tried_key(task), &text).await
}

/// A draft that can be tried: what it is, and the recipe it makes of the one that holds.
struct Handed {
    draft: Draft,
    recipe: Recipe,
    digest: String,
    worker: String,
    files: BTreeMap<String, String>,
    /// What the writer is told with whatever comes of it.
    note: String,
}

/// Why something came to no answer about a test or a list.
pub(super) enum Stop {
    /// What the writer is told.
    Tell(String),
    Store(StoreError),
}

impl From<StoreError> for Stop {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// Makes the writer's own what it changed in the stand-ins that lie in its folder to be read: in `files`, and in
/// the folder itself. Returns what it is told of that.
async fn own_stand_ins(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    (task, desk): (&TaskRow, &Desk),
    files: &mut BTreeMap<String, Vec<u8>>,
) -> String {
    let over = draft::takes_over(files, desk.recipe());
    let (at, own) = (draft::GIVEN, draft::STAND_INS);
    let mut said = String::new();
    for name in &over.names {
        let _ = write!(
            said,
            "\n\nYou changed `{at}{own}{name}`, which lies there to be read. Your copy is `{own}{name}` now and takes the \
             place of that one: go on with it there."
        );
    }
    for name in &over.idle {
        let _ = write!(said, "\n\nYou changed `{at}{own}{name}`. That counts for nothing: change your `{own}{name}`.");
    }
    if !over.files.is_empty() {
        let command = script::lay_over(&draft::folder(&desk.row.id), &over.files);
        if let Err(why) = lay_beside(link, ctx, caller, &format!("{exec_id}.own"), (task, &command)).await {
            tracing::warn!(task = %task.id, %why, "a writer's stand-in could not be put into its place");
        }
    }
    said
}

/// Commits what the writer has and reads its draft from there.
async fn handed(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    desk: &Desk,
) -> Result<Handed, Stop> {
    let done = commit_work(link, ctx, caller, exec_id, task, "").await.map_err(Stop::Tell)?;
    let Committed { sha: commit, worker, mut note } = done;
    let folder = draft::folder(&desk.row.id);
    let read = ctx.repos.files(&ctx.settings.project, &commit, &folder, draft::MAX_BYTES).await;
    let mut files = read.map_err(|e| Stop::Tell(format!("your folder could not be read: {e}")))?;
    note += &own_stand_ins(link, ctx, (caller, exec_id), (task, desk), &mut files).await;
    let list = |wrong: Vec<String>| {
        let lines: Vec<String> = wrong.iter().map(|w| format!("- {w}")).collect();
        Stop::Tell(format!("the test in `{folder}/` cannot be tried yet:\n{}{note}", lines.join("\n")))
    };
    files.retain(|name, _| !name.starts_with(draft::GIVEN));
    let mut draft = Draft::read(&files).map_err(list)?;
    draft.installs = draft.proof.installs(&super::machines(ctx));
    let recipe = draft.check(&desk.row, desk.recipe(), (desk.fixed.as_ref(), desk.starts)).map_err(list)?;
    if draft.installs {
        draft.proof.goes_past(&recipe);
    }
    let whole: Vec<String> = files
        .iter()
        .map(|(name, bytes)| format!("{name}\0{}\0{}", bytes.len(), String::from_utf8_lossy(bytes)))
        .collect();
    let digest = repo::fingerprint(&whole.join("\0"));
    let files = files.into_iter().filter_map(|(name, bytes)| Some((name, String::from_utf8(bytes).ok()?))).collect();
    Ok(Handed { draft, recipe, digest, worker, files, note })
}

/// Tells the writer of `task` once what other tests brought since it was told last, and lays it into its
/// folder. `more`: what its own draft adds to the recipe. Returns what it is told, and whether it has to
/// look at its test for it.
async fn hear(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    (task, desk): (&TaskRow, &Desk),
    more: Option<&Recipe>,
) -> Result<(String, bool), StoreError> {
    let before = tried(ctx, &task.id).await?;
    let Some(given) = &before.given else { return Ok(Default::default()) };
    let news = given.news(&desk.row, desk.recipe(), more, desk.beside());
    if news.told.is_empty() {
        return Ok(Default::default());
    }
    let mut shown = desk.others.clone();
    shown.retain(|(row, _)| news.tests.contains(&row.id));
    let mut files = draft::given(desk.recipe(), &shown, None);
    // One command carries only so much: the tests can do without the rest of what is new.
    if files.values().map(|text| script::pack(text).len()).sum::<usize>() > super::MAX_PACKED_BYTES {
        files = draft::given(None, &shown, None);
    }
    let command = script::lay_over(&draft::folder(&desk.row.id), &files);
    let version = desk.version();
    let ids = format!("{exec_id}.news{version}.{}", given.tests.len());
    if let Err(why) = lay_beside(link, ctx, caller, &ids, (task, &command)).await {
        tracing::warn!(task = %task.id, %why, "a writer could not be given what is new");
        return Ok(Default::default());
    }
    let mut now = Given::of(desk.recipe(), &news.tests);
    now.tests.extend(given.tests.iter().cloned());
    remember(ctx, &task.id, &Tried { given: Some(now), ..before }).await?;
    Ok((news.told, news.weighs))
}

/// Reads the draft of `task` and what is new for its writer. An exam that this call began before a restart goes on
/// first ([`Desk::goes_on`]): what is new since would only end it.
async fn handed_with_news(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    desk: &mut Desk,
) -> Result<(Handed, String, bool), Stop> {
    if desk.goes_on(ctx, &task.id, exec_id).await? {
        return Ok((handed(link, ctx, (caller, exec_id), task, desk).await?, String::new(), false));
    }
    handed_and_told(link, ctx, (caller, exec_id), task, desk).await
}

/// Reads the draft of `task` and what is new for its writer, who is told that also where the draft cannot be
/// tried yet.
async fn handed_and_told(
    link: &dyn WorkerLink,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    desk: &Desk,
) -> Result<(Handed, String, bool), Stop> {
    let handed = handed(link, ctx, (caller, exec_id), task, desk).await;
    let more = handed.as_ref().ok().map(|handed| &handed.draft.more);
    let (told, weighs) = hear(link, ctx, (caller, exec_id), (task, desk), more).await?;
    match handed {
        Ok(handed) => Ok((handed, told, weighs)),
        Err(Stop::Tell(why)) if !told.is_empty() => Err(Stop::Tell(format!("{why}\n\n{told}"))),
        Err(stop) => Err(stop),
    }
}

/// Tries a draft in a clean checkout of main on its writer's worker.
async fn examine(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    (desk, handed): (&Desk, &Handed),
    only: Option<&str>,
) -> Result<Exam, Stop> {
    let project = &ctx.settings.project;
    let pretend = handed.draft.proof.pretend.clone().unwrap_or_default();
    if let Some(only) = only
        && ![exam::GOOD, exam::MAIN].contains(&only)
        && !pretend.faults.iter().any(|f| f.name == only)
    {
        let names: Vec<&str> = pretend.faults.iter().map(|f| f.name.as_str()).collect();
        return Err(Stop::Tell(format!("there is no fault `{only}`; there are `good`, `main`, {}", names.join(", "))));
    }
    // What works must go on working, whatever this test changes about how the product starts.
    let changed = desk.recipe().is_some_and(|now| *now != handed.recipe);
    let others: Vec<Other> = desk
        .others
        .iter()
        .filter(|_| changed)
        .filter_map(|(row, proof)| {
            Some(Other { green: *desk.green.get(&row.id)?, row: row.clone(), proof: proof.clone() })
        })
        .collect();
    let task = caller.task.as_deref().unwrap_or_default();
    let before = tried(ctx, task).await?;
    let runs = pretend.faults.len() + handed.draft.proof.through.len() + others.len() + 3;
    let each = script::prove_secs(&handed.recipe, &handed.draft.proof);
    let time = Duration::from_secs(u64::from(handed.recipe.build_secs))
        + Duration::from_secs(u64::from(each)).saturating_mul(u32::try_from(runs).unwrap_or(u32::MAX));
    let until = Instant::now() + (time + AROUND).min(EXAM_AT_MOST);
    let sitting = if let Some(begun) = before.begun.clone().filter(|b| b.call == exec_id) {
        begun
    } else {
        let main = ctx.repos.rev(project, MAIN).await;
        let main = main.map_err(|e| Stop::Tell(format!("main could not be read: {e}")))?;
        let Some(main) = main else { return Err(Stop::Tell("the project has nothing on main yet".into())) };
        let proofs = others.iter().map(|other| &other.proof).chain([&handed.draft.proof]);
        let worker = super::where_to_try(ctx, &HubExec::new(Arc::clone(&ctx.hub)), proofs, &handed.worker);
        let new = Sitting { call: exec_id.to_owned(), main, worker, recipe: desk.version() };
        remember(ctx, task, &Tried { begun: Some(new.clone()), ..before.clone() }).await?;
        new
    };
    let Sitting { main, worker, .. } = sitting;
    let exec = LinkExec::new(ctx, link, caller, &worker, until);
    let dir =
        repo::preflight_dir(project, caller.task.as_deref().unwrap_or("test"), &main, &repo::fingerprint(exec_id));
    let (cancel, ids) = (CancellationToken::new(), format!("{exec_id}.exam"));
    let site = Site { exec: &exec, cancel: &cancel, worker: &worker, dir: &dir, ids: &ids };
    let paper = Paper {
        row: &desk.row,
        proof: &handed.draft.proof,
        recipe: &handed.recipe,
        before: desk.recipe(),
        others: &others,
        past: before.past.clone(),
        only,
    };
    let done: Result<Exam, GateError> = async {
        site.checkout(project, &main).await?;
        exam::examine(&site, &paper, &pretend).await
    }
    .await;
    if let Err(error) = enqueue_dir_clean(ctx, &worker, &dir).await {
        tracing::warn!(%worker, %error, "could not queue an exam's checkout for cleanup");
    }
    let exam = done.map_err(|error| {
        tracing::warn!(outcome = %desk.row.id, %error, "a test could not be tried");
        let said = error.to_string();
        let next = if said.contains(script::BROKE) {
            "If that program is one of your files, mend it before you call it again"
        } else {
            "That is not its fault: call it once more"
        };
        Stop::Tell(format!("the test could not be tried ({said}). {next}"))
    })?;
    tracing::info!(outcome = %desk.row.id, bad = exam.bad, only, "a test was tried");
    let mut now = Tried { past: exam.past.clone(), ..tried(ctx, task).await? };
    if exam.bad == 0 && only.is_none() {
        let (digest, files) = (handed.digest.clone(), handed.files.clone());
        now = Tried { digest, recipe: desk.version(), report: exam.report.clone(), files, ..now };
    }
    remember(ctx, task, &now).await?;
    Ok(exam)
}

/// `try_test`: its writer has a draft tried.
pub(crate) struct TryTestTool {
    link: Arc<dyn WorkerLink>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TryArgs {
    only: Option<String>,
}

impl TryTestTool {
    #[must_use]
    pub(crate) fn new(link: Arc<dyn WorkerLink>) -> Self {
        Self { link }
    }

    async fn try_it(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> Result<String, Stop> {
        let tell = |why: &str| Err(Stop::Tell(why.to_owned()));
        let args: TryArgs = match serde_json::from_value(args.clone()) {
            Ok(args) => args,
            Err(why) => return tell(&why.to_string()),
        };
        let task = match caller.task.as_deref() {
            Some(id) => ctx.store.task(id).await?,
            None => None,
        };
        let Some(task) = task.filter(|t| t.owner.as_deref() == Some(&caller.agent) && t.state == TaskState::Running)
        else {
            return tell("your task is not running under you any more. Call `finish`.");
        };
        let Some(outcome) = task.writes_test() else { return tell("this task writes no test.") };
        let Some(mut desk) = Desk::of(ctx, outcome).await? else {
            return tell("the outcome does not exist any more.");
        };
        let (handed, news, _) = handed_with_news(self.link.as_ref(), ctx, (caller, exec_id), &task, &mut desk).await?;
        let only = args.only.as_deref().map(str::trim).filter(|o| !o.is_empty());
        let exam = examine(&self.link, ctx, (caller, exec_id), (&desk, &handed), only).await?;
        let next = match (exam.bad, only) {
            (0, None) => "All of it is right. Call `finish`: another agent reads the test before it counts.",
            (0, Some(_)) => "That one is right. Before you finish, call `try_test` without `only`.",
            _ => "Mend what is not right, then try again. What could not be tried because of it is not listed.",
        };
        let news = if news.is_empty() { news } else { format!("\n\n{news}") };
        Ok(format!("{}\n{next}{news}{}", exam.report, handed.note))
    }
}

#[async_trait]
impl ControllerTool for TryTestTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: TRY_TEST.into(),
            description: "Try the test you write: the machine commits your folder as it is now and runs the test on \
                          your pretend product, on each of its faults, without each stand-in in `through`, and on the \
                          real product as it is on main. It answers with a line for each and with what was printed \
                          where one did not end as it must. All of it takes some minutes."
                .into(),
            parameters: json!({"type": "object", "properties": {
                "only": {"type": "string", "description": "Only this one: `good`, `main` or the name of a fault."}
            }}),
        }
    }

    async fn call(&self, ctx: &RunCtx, caller: &Caller, exec_id: &str, args: &Value) -> HostResult {
        match self.try_it(ctx, caller, exec_id, args).await {
            Ok(text) => HostResult::ok(text),
            Err(Stop::Tell(why)) => HostResult::error(format!("Error: {why}")),
            Err(Stop::Store(error)) => {
                tracing::warn!(agent = %caller.agent, %error, "a test could not be tried");
                HostResult::error(format!("Error: the test could not be tried: {error}. Try again."))
            }
        }
    }
}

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
pub(super) async fn end_without(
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
        return end_without(ctx, caller, task, reason).await;
    }
    match hand_in_draft(link, ctx, (caller, exec_id), task).await {
        Ok(done) => Ok(done),
        Err(Stop::Tell(why)) => Ok(HandIn::Refused(why)),
        Err(Stop::Store(error)) => Err(error),
    }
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
    let Err(reasons) = review(link, ctx, (caller, exec_id), task, (desk, handed), &before).await? else {
        before.approved.clone_from(&handed.digest);
        remember(ctx, &task.id, &before).await?;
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
    Err(Stop::Tell(format!(
        "another agent read the test and sends it back:\n{list}\nMend that, call `{TRY_TEST}`, then finish again."
    )))
}

/// Has the auditor read a test that passed its exam. `Err`: what it wants changed.
async fn review(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    (desk, handed): (&Desk, &Handed),
    before: &Tried,
) -> Result<Result<(), Vec<String>>, Stop> {
    let begun = desk.begun.iter().flat_map(|begun| &begun.asked);
    let asked: Vec<&str> = desk.wrong.iter().chain(begun).chain(&before.asked).map(String::as_str).collect();
    // It reads the test where it lies, beside the project.
    let mut files = draft::given(desk.recipe(), &[], None);
    files.extend(handed.files.clone());
    let kin = beside::kin(&desk.row, &desk.others);
    let kin: Vec<&OutcomeRow> = desk.others.iter().map(|(row, _)| row).filter(|row| kin.contains(&row.id)).collect();
    let reading = Reading {
        what: format!("the test of {}", desk.row.id),
        asked: brief::for_reviewer(
            &desk.row,
            &handed.draft,
            (desk.recipe(), &super::machines(ctx)),
            (&before.report, &asked),
        ) + &beside::for_reviewer(desk.fixed.as_ref(), &handed.draft.more, &kin),
        worker: handed.worker.clone(),
        files: Some((draft::folder(&desk.row.id), files)),
        web: !desk.row.data.stand_ins.is_empty(),
        commit: None,
    };
    read_by_auditor(link, ctx, (caller, exec_id), task, reading).await
}

/// What the auditor is to read, and where it looks around.
pub(super) struct Reading {
    pub what: String,
    pub asked: String,
    pub worker: String,
    /// A folder of its checkout, and what the machine puts there: main has none of it.
    pub files: Option<(String, BTreeMap<String, String>)>,
    /// Whether it needs what others say on the web.
    pub web: bool,
    /// What it looks around in, where that is not main: the commit with what it judges.
    pub commit: Option<String>,
}

/// Has the auditor read what the agent of `task` wrote, in a clean checkout. `Err`: what it
/// wants changed. While the audit model cannot be used, it is waited for.
pub(super) async fn read_by_auditor(
    link: &Arc<dyn WorkerLink>,
    ctx: &RunCtx,
    (caller, exec_id): (&Caller, &str),
    task: &TaskRow,
    reading: Reading,
) -> Result<Result<(), Vec<String>>, Stop> {
    let (project, worker) = (&ctx.settings.project, &reading.worker);
    let commit = match &reading.commit {
        Some(commit) => commit.clone(),
        None => ctx.repos.rev(project, MAIN).await.ok().flatten().unwrap_or_default(),
    };
    let dir = repo::preflight_dir(project, &task.id, &commit, &repo::fingerprint(&format!("{exec_id} review")));
    let mut answer = Err(Stop::Tell(format!("nobody could read {} now. Call `finish` again in a while", reading.what)));
    let cancel = CancellationToken::new();
    for turn in 1..=AUDIT_WAITS {
        let until = Instant::now() + REVIEW_BUDGET + AROUND;
        let exec: Arc<dyn GateExec> = Arc::new(LinkExec::new(ctx, link, caller, worker, until));
        let ids = format!("{exec_id}.review.{}", repo::new_ulid());
        let site = Site { exec: exec.as_ref(), cancel: &cancel, worker, dir: &dir, ids: &ids };
        let ready = async {
            site.checkout(project, &commit).await?;
            match &reading.files {
                Some((folder, files)) => site.lay(folder, files.clone()).await,
                None => Ok(()),
            }
        };
        if let Err(error) = ready.await {
            tracing::warn!(task = %task.id, %error, "the auditor got no checkout");
            break;
        }
        let question = Question {
            what: reading.what.clone(),
            task: &task.id,
            asked: reading.asked.clone(),
            worker,
            cwd: &dir,
            exec_prefix: ids.clone(),
            session: turn,
            pages: Vec::new(),
            can_look: false,
            must_see: false,
            web: reading.web,
            standards: crate::run::skills::standards_of(ctx, task, &[]).await,
            budget: REVIEW_BUDGET,
            asker: Some(&caller.agent),
        };
        match judge(ctx, &exec, question, &ctx.shutdown).await {
            Audit::Approve => answer = Ok(Ok(())),
            Audit::Skipped(why) => {
                tracing::warn!(task = %task.id, %why, what = %reading.what, "it counts on the checks of code alone");
                answer = Ok(Ok(()));
            }
            Audit::SendBack(reasons) => answer = Ok(Err(reasons)),
            Audit::Unavailable(why) => {
                tracing::info!(task = %task.id, %why, "the auditor is waited for");
                tokio::select! {
                    () = ctx.shutdown.cancelled() => break,
                    () = tokio::time::sleep(AUDIT_AGAIN) => continue,
                }
            }
            Audit::NoVerdict(why) if turn < 3 => {
                tracing::warn!(task = %task.id, %why, what = %reading.what, "it is read once more");
                continue;
            }
            Audit::NoVerdict(why) | Audit::WorkerGone(why) => {
                tracing::warn!(task = %task.id, %why, what = %reading.what, "nobody read it to the end");
            }
            Audit::Stopped => {}
        }
        break;
    }
    if let Err(error) = enqueue_dir_clean(ctx, worker, &dir).await {
        tracing::warn!(%worker, %error, "could not queue a review's checkout for cleanup");
    }
    answer
}

/// What an outcome says, without the names its builders are told.
pub(crate) fn words(data: &OutcomeData) -> (&str, Vec<(&str, bool, bool)>) {
    (&data.says, data.steps.iter().map(OutcomeStep::asks).collect())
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
