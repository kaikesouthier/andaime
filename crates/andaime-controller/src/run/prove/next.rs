//! What an outcome that does not work leads to: one piece of work at a time, another approach,
//! or an end to it for a while ([`again`](super::again)). Several outcomes are worked on at once, as many
//! as [`Width`] says.
//!
//! The machine makes each piece itself, from what the test found, and its builder looks for the
//! cause. A planner in between would read the same code first, and its builder once more after it.

use super::again::End;
use super::ahead::{Early, TRIES_BEFORE_NEEDS, missing, told_before_needs};
use super::broke::{self, Broke, Fallen, Repair, holds_up, in_the_way, mends, next_step, one_cause, together, untried};
use super::doubt::{Doubt, Verdict};
use super::round::Prover;
use super::stop::moves;
use super::wave::{self, Ground};
use super::words::{Place, Told};
use super::write::{give_up, pieces, strangers, why};
use super::{Proof, Standing, needed, standing};
use crate::run::dispatch::priority_of;
use crate::run::{Cluster, RunCtx};
use andaime_agent::{Priority, Role};
use andaime_store::{
    FOR_OUTCOMES, Level, NewProofRun, NewTask, OutcomeRow, OutcomeState, ProofResult, ProofRunRow, StoreError,
    TaskData, TaskRow, TaskState, now_ms,
};
use std::cmp::Reverse;
use std::collections::HashSet;

/// So many pieces of work without a new step, and the approach is wrong.
pub(crate) const TRIES: usize = 3;
/// So many outcomes are worked on at once in a team that is no larger.
const AT_ONCE: usize = 24;
/// At least so many where a plan was built side by side and no outcome works as a whole yet.
const AT_FIRST: usize = 8;
/// One of so many agents may be at a test ([`Width::tests`]).
const TESTS_OF: usize = 4;
/// A piece of work that was sent back so often is one of those that show that too much is built at once, and
/// so many pieces have to be on their way before they show anything.
const SENT_BACK: u32 = 2;
const SHOWS: usize = 4;
/// So many approaches, and the outcome is stuck.
const APPROACHES: u32 = 2;
/// So many where other outcomes wait for it: agents without work cost less than all that stands still.
pub(super) const APPROACHES_WAITED_FOR: u32 = 6;
/// So many more pieces of work, at most, where they got further without making a whole step work.
const MORE_TRIES: usize = 6;
/// A piece of work that is paused so long is given up, and the next one goes on from there.
const PAUSED_MS: i64 = 45 * 60_000;

/// An outcome with a proof.
#[derive(Clone, Debug)]
pub(super) struct Case {
    pub row: OutcomeRow,
    /// Its last run on main.
    pub last: Option<ProofRunRow>,
    pub version: u32,
    pub proof: Proof,
}

impl Case {
    pub(super) fn works(&self) -> bool {
        standing(&self.row, self.last.as_ref()) == Standing::Works
    }

    /// Whether all of it works or did once.
    pub(super) fn worked(&self) -> bool {
        self.works() || (self.row.steps() > 0 && self.row.best >= self.row.steps())
    }

    /// Its last run, if that says how it stands with the test it has and the recipe `recipe`.
    pub(super) fn said(&self, recipe: u32) -> Option<&ProofRunRow> {
        self.last.as_ref().filter(|l| holds(&l.run, recipe, self.version))
    }

    /// How many of its steps worked the last time.
    pub(super) fn green(&self) -> u32 {
        self.last.as_ref().map_or(0, |l| l.run.green)
    }

    /// What is broken of it, if more of it worked than does now.
    pub(super) fn fallen(&self) -> Option<Fallen> {
        Fallen::of(&self.row, self.last.as_ref())
    }
}

/// Whether `run` still says how an outcome stands, now that the recipe is `recipe` and its test `proof`. Every
/// test that brings a stand-in makes a new recipe, and what a step showed holds then too. What did not start
/// or failed by itself may be mended by it, and what worked is tried once more before it counts.
pub(super) fn holds(run: &NewProofRun, recipe: u32, proof: u32) -> bool {
    let of_a_step = matches!(run.result, ProofResult::Wrong | ProofResult::CouldNotAct);
    run.proof == proof && (run.recipe == recipe || of_a_step)
}

/// What an outcome that does not work needs now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Need {
    /// A piece of work is on its way, or the last one was not tried on main yet.
    Wait,
    /// The next piece of work.
    Slice,
    /// Nothing new worked: another approach.
    Another,
    /// Nor did the other approach.
    Stuck,
}

/// The pieces of work that ended since a new step worked last: what was split or made again
/// counts once.
pub(crate) fn tries(row: &OutcomeRow, tasks: &[TaskRow]) -> usize {
    // What was built in advance could not make a step work yet.
    let ended = tasks.iter().filter(|t| !t.state.is_open() && t.updated_at > row.mark_at && !t.data.in_advance);
    ended.map(|t| t.data.lineage_root.as_deref().unwrap_or(&t.id)).collect::<HashSet<_>>().len()
}

/// How much work an outcome gets without a new step.
#[derive(Clone, Copy, Debug)]
struct Room {
    /// So many pieces for one approach.
    tries: usize,
    approaches: u32,
}

impl Room {
    /// `runs`: those on main since its count began.
    fn of(row: &OutcomeRow, runs: &[ProofRunRow], cases: &[Case]) -> Self {
        Self {
            tries: TRIES + moves(runs, row.best).min(MORE_TRIES),
            approaches: if waited_for(row, cases) { APPROACHES_WAITED_FOR } else { APPROACHES },
        }
    }
}

/// Whether an outcome that does not work needs more of `row` than works today.
pub(super) fn waited_for(row: &OutcomeRow, cases: &[Case]) -> bool {
    let green = cases.iter().find(|c| c.row.id == row.id).map_or(0, Case::green);
    let unmet = |need: &String| {
        let (id, steps) = needed(need);
        id == row.id && steps.is_none_or(|steps| green < steps)
    };
    cases.iter().any(|c| c.row.id != row.id && !c.works() && c.row.data.all_needs().any(unmet))
}

/// What `row` needs after `last`, its last run on main, which is at `main` now.
fn need(row: &OutcomeRow, last: &ProofRunRow, tasks: &[TaskRow], main: &str, room: Room) -> Need {
    if tasks.iter().any(|t| t.state.is_open()) {
        return Need::Wait;
    }
    let landed = |t: &TaskRow| t.state == TaskState::Merged && t.updated_at > last.run.began;
    if last.run.commit != main && tasks.iter().any(landed) {
        return Need::Wait;
    }
    match tries(row, tasks) {
        n if n < room.tries => Need::Slice,
        _ if row.approach < room.approaches => Need::Another,
        _ => Need::Stuck,
    }
}

/// Whether nobody gets on with a piece of work of the machine's own: its builder handed it back, the
/// merge gate held it more often than it may be handed out again, or it has been paused for long.
pub(super) fn lost(task: &TaskRow, now: i64) -> bool {
    (task.own_piece() || task.builds_slice())
        && (paused_for(task, PAUSED_MS, now) || task.state == TaskState::Paused && task.data.recovery_escalated)
}

/// Whether `task` has been paused for `ms` at `now`.
fn paused_for(task: &TaskRow, ms: i64, now: i64) -> bool {
    task.state == TaskState::Paused && now.saturating_sub(task.updated_at) >= ms
}

/// The open one of two pieces of work for the same step, once the other is on main, and the id of that. What
/// is in the merge gate already is let through.
fn beaten(tasks: &[TaskRow]) -> Option<(&TaskRow, &str)> {
    let pair =
        |a: &TaskRow, b: &TaskRow| a.data.beside.as_ref() == Some(&b.id) || b.data.beside.as_ref() == Some(&a.id);
    let mut open = tasks.iter().filter(|t| t.state.is_open() && t.state != TaskState::Gate);
    open.find_map(|t| {
        let first = tasks.iter().find(|other| other.state == TaskState::Merged && pair(t, other))?;
        Some((t, first.id.as_str()))
    })
}

/// The piece of work among `tasks` that its builder has had for `ms` at `now`, if no other is open.
fn slow(tasks: &[TaskRow], ms: i64, now: i64) -> Option<&TaskRow> {
    let mut open = tasks.iter().filter(|t| t.state.is_open());
    let one = open.next().filter(|_| open.next().is_none())?;
    let built = matches!(one.state, TaskState::Running | TaskState::SentBack);
    (one.own_piece() && built && now.saturating_sub(one.updated_at) >= ms).then_some(one)
}

/// So many outcomes are worked on at once when `works` of them worked. The first is built alone: it
/// is what all the others stand on. Once it worked, only what an outcome needs holds it up.
pub(super) fn at_once(works: usize) -> usize {
    if works == 0 { 1 } else { AT_ONCE }
}

/// How much is done at the same time in a project: with a plan it follows the size of the team, what is on
/// main and how much of it is sent back; without one the first outcome is built alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Width {
    /// The plan is there: it says what each outcome gives the others.
    pub planned: bool,
    pub ground: Ground,
    pub team: usize,
    /// Half of what is on its way was sent back again and again.
    pub crowded: bool,
}

impl Width {
    pub(super) async fn of(ctx: &RunCtx) -> Result<Self, StoreError> {
        let mut open = ctx.store.open_tasks(ctx.run_id).await?;
        open.retain(TaskRow::own_piece);
        let back = open.iter().filter(|t| t.data.send_backs >= SENT_BACK).count();
        let slices = wave::ground(ctx).await?;
        Ok(Self {
            planned: slices.planned,
            ground: slices.ground,
            team: team(ctx),
            crowded: open.len() >= SHOWS && back * 2 >= open.len(),
        })
    }

    /// So many outcomes are worked on at once when `works` of them worked.
    pub(super) fn outcomes(self, works: usize) -> usize {
        let most = match (self.ground, works) {
            (Ground::Slice, _) => return 0,
            (Ground::Unplanned, 0) => return at_once(0),
            (Ground::There, 0) => (self.team / 2).max(AT_FIRST),
            (_, works) => self.team.max(at_once(works)),
        };
        if self.crowded && self.ground == Ground::There { most.div_ceil(2) } else { most }
    }

    /// So many tests are written at once, `least` in a small team. All agents share the turns the models
    /// have: with everybody at a test each took three times as long, and those who built waited with them.
    /// A few at a time bring the first tests soon, and always more of them than goals get done.
    pub(super) fn tests(self, least: usize) -> usize {
        least.max(self.team / TESTS_OF)
    }

    /// Whether builders with nothing else to do begin on outcomes whose needs do not work yet.
    pub(super) fn in_advance(self) -> bool {
        self.ground == Ground::There
    }
}

/// The most agents the project may have at work: its clusters, and those the pool may add to them.
pub(super) fn team(ctx: &RunCtx) -> usize {
    let settings = &ctx.settings;
    let extra = if settings.pool.autoscale { settings.pool.max_extra } else { 0 };
    let all = settings.clusters.iter().map(|c| c.agents).fold(extra, u32::saturating_add);
    usize::try_from(all).unwrap_or(usize::MAX)
}

/// How many of `cases` worked on main as a whole.
pub(super) fn working(cases: &[Case]) -> usize {
    cases.iter().filter(|c| c.worked()).count()
}

/// Those of `cases` of which more worked than does now.
pub(super) fn fallen(cases: &[Case]) -> Vec<Fallen> {
    cases.iter().filter_map(Case::fallen).collect()
}

/// Whether what `row` needs for its next step is there: outcomes that worked, or as many of their steps
/// as it names.
pub(super) fn has_what_it_needs(row: &OutcomeRow, cases: &[Case]) -> bool {
    let green = cases.iter().find(|c| c.row.id == row.id).map_or(0, Case::green);
    step_has_what_it_needs(row, next_step(row, green, &fallen(cases)), cases)
}

/// The same for its step `step`, from 1.
pub(super) fn step_has_what_it_needs(row: &OutcomeRow, step: u32, cases: &[Case]) -> bool {
    row.data.needs_of(step).all(|need| {
        let (id, steps) = needed(need);
        cases.iter().any(|c| c.row.id == id && (c.worked() || steps.is_some_and(|steps| c.row.best >= steps)))
    })
}

/// Whether an open task has an agent, or gets the next one that is free. One whose work waits for the merge
/// gate is free for another, and so is one that only an improvement waits for.
fn takes(task: &TaskRow) -> bool {
    match task.state {
        TaskState::Gate | TaskState::Paused => false,
        TaskState::Ready | TaskState::Waiting => priority_of(&task.priority) != Priority::Improve,
        _ => true,
    }
}

/// How many agents of the clusters with `role` have nothing to do, for each cluster. `open`: the run's
/// open tasks.
pub(super) fn free_seats(ctx: &RunCtx, open: &[TaskRow], role: Role) -> Vec<(String, usize)> {
    let of = |c: &Cluster| {
        let taken = open.iter().filter(|t| takes(t) && t.cluster == c.id).count();
        (c.id.clone(), usize::try_from(c.agents).unwrap_or(0).saturating_sub(taken))
    };
    ctx.settings.clusters.iter().filter(|c| c.role == role).map(of).collect()
}

/// So many more pieces of work find a builder: one that has nothing to do, or one that the pool adds. It
/// adds none before work waits for it, so whoever counts only those that are there keeps the team small.
pub(super) fn builders_to_have(ctx: &RunCtx, open: &[TaskRow]) -> usize {
    let free = free_seats(ctx, open, Role::Builder).into_iter().map(|(_, seats)| seats).sum();
    let grows = ctx.settings.pool.autoscale && !builders_of(ctx).is_empty();
    if grows { team(ctx).saturating_sub(open.iter().filter(|t| takes(t)).count()).max(free) } else { free }
}

/// The clusters whose agents build, each with how many it has.
pub(super) fn builders_of(ctx: &RunCtx) -> Vec<(String, u32)> {
    let builds = |c: &&Cluster| c.role == Role::Builder && c.agents > 0;
    ctx.settings.clusters.iter().filter(builds).map(|c| (c.id.clone(), c.agents)).collect()
}

/// The cluster that builds the next piece after `earlier`: the one that built the last, or the
/// largest.
pub(super) fn builders(ctx: &RunCtx, earlier: &[TaskRow]) -> Option<String> {
    let mut all: Vec<&Cluster> =
        ctx.settings.clusters.iter().filter(|c| c.role == Role::Builder && c.agents > 0).collect();
    all.sort_by_key(|c| std::cmp::Reverse(c.agents));
    let last = earlier.iter().rev().find_map(|t| all.iter().find(|c| c.id == t.cluster));
    last.or(all.first()).map(|c| c.id.clone())
}

/// What main is now, and how the outcomes stand on it.
struct Main<'a> {
    commit: &'a str,
    /// The recipe's version.
    recipe: u32,
    cases: &'a [Case],
    fallen: Vec<Fallen>,
    /// Builders with nothing else to do begin before what an outcome needs works.
    in_advance: bool,
}

/// What came of a look at an outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Came {
    /// It is worked on.
    Work,
    /// Its test is seen to first.
    Test,
    /// Nothing can be done about it now.
    Nothing,
}

/// What is particular about a piece of work.
#[derive(Debug, Default)]
pub(super) struct Extra {
    /// The one whose work it starts from, if that is not on main yet.
    pub builds_on: Option<String>,
    /// The one that another builder is at for long: this one goes another way to the same step.
    pub beside: Option<String>,
    /// It is built in advance, for this step: nobody can try the outcome that far yet.
    pub in_advance: Option<u32>,
    /// What the outcome needs does not work yet, so those that wait for nobody go first.
    pub before_needs: bool,
    /// So many outcomes that worked wait for it ([`mends`]).
    pub mends: u32,
    /// What its builder reads besides.
    pub told: String,
}

impl Prover {
    /// Sees to the outcomes that do not work, so many at once as [`Width`] says: first those that worked and
    /// broke, and that others stand on, then all in their order, and with a plan last those that nobody can try
    /// yet. Returns whether nothing can be done about any of them.
    pub(super) async fn next(&mut self, cases: &[Case], recipe: u32, main: &str) -> Result<bool, StoreError> {
        let width = Width::of(&self.ctx).await?;
        let most = width.outcomes(working(cases));
        if most == 0 {
            return Ok(false); // the first slice is built
        }
        let fallen = cases.iter().filter_map(|c| Some((c.fallen()?, c.version))).collect();
        let fallen = broke::by_the_product(&self.ctx, fallen).await?;
        let main = Main { commit: main, recipe, cases, fallen, in_advance: width.in_advance() };
        let mut ranked: Vec<&Case> = cases.iter().filter(|c| c.row.state == OutcomeState::Active).collect();
        let repaired = self.say_what_mends(cases).await?;
        // A repair that is on its way comes before those that may wait for it.
        ranked.sort_by_cached_key(|c| {
            let mends = mends(c, cases);
            (mends == 0, !repaired.contains(&c.row.id), Reverse(mends), !holds_up(c, cases), c.row.rank)
        });
        let (mut going, mut mended, mut repairs, mut early) = (0, false, Vec::new(), Vec::new());
        for case in ranked.iter().copied() {
            if going == most {
                break;
            }
            let came = Box::pin(self.see_to(case, &main, &mut repairs)).await?;
            if let Some(repair) = repairs.last_mut().filter(|r: &&mut Repair<'_>| r.case.row.id == case.row.id) {
                repair.goes_on &= came == Came::Work;
            }
            match came {
                Came::Work => going += 1,
                Came::Test => {
                    mended = true;
                    early.push(Early::mended(case));
                }
                Came::Nothing if !has_what_it_needs(&case.row, cases) => early.push(Early::before_its_needs(case)),
                Came::Nothing => {}
            }
        }
        if width.in_advance() {
            going += Box::pin(self.in_advance(early, cases, most.saturating_sub(going))).await?;
        }
        Ok(going == 0 && !mended)
    }

    /// Says of the open work on outcomes how many that worked wait for it, as they stand now: what was begun
    /// before one broke may be what repairs it, and what is repaired needs no hurry. Returns the outcomes that
    /// broke and are worked on. What nobody gets on with is ended where the outcome works without it.
    async fn say_what_mends(&self, cases: &[Case]) -> Result<HashSet<String>, StoreError> {
        let mut repaired = HashSet::new();
        for task in self.ctx.store.open_tasks(self.ctx.run_id).await? {
            let of = |c: &&Case| task.data.outcome.as_ref() == Some(&c.row.id);
            let Some(case) = cases.iter().find(of) else { continue };
            if case.works() && task.own_piece() && lost(&task, now_ms()) {
                give_up(&self.ctx, &task, "the outcome works without it").await?;
                continue;
            }
            if task.data.in_advance {
                continue;
            }
            let mends = mends(case, cases);
            if mends != task.data.mends {
                self.ctx.store.set_task_mends(&task.id, mends).await?;
            }
            if mends > 0 {
                repaired.insert(case.row.id.clone());
            }
        }
        Ok(repaired)
    }

    /// Hands out what `case` needs now. `repairs`: those of the outcomes before it that broke; its own is
    /// added to them if it did.
    async fn see_to<'a>(
        &mut self,
        case: &'a Case,
        main: &Main<'a>,
        repairs: &mut Vec<Repair<'a>>,
    ) -> Result<Came, StoreError> {
        let cases = main.cases;
        let before_needs = !has_what_it_needs(&case.row, cases);
        if before_needs && !(main.in_advance && self.goes_on_before_needs(case, main.recipe).await?) {
            return Ok(Came::Nothing);
        }
        let Some(last) = case.said(main.recipe) else {
            return Ok(Came::Work); // it is tried first
        };
        match last.run.result {
            ProofResult::Green => return Ok(Came::Nothing),
            ProofResult::Broken => return Ok(Came::Test), // the next look has its test written again
            _ => {}
        }
        let all = self.ctx.store.outcome_tasks(self.ctx.run_id, &case.row.id).await?;
        let tested_anew = all.iter().any(|t| t.writes_test().is_some() && t.state.is_open());
        let mut tasks = pieces(all);
        // All that waits for this one stands still as long as it does.
        let waited = waited_for(&case.row, cases);
        let gone = |t: &&TaskRow| {
            lost(t, now_ms()) || waited && t.own_piece() && paused_for(t, self.patience.paused, now_ms())
        };
        if let Some(task) = tasks.iter().find(gone) {
            give_up(&self.ctx, task, &why(task)).await?;
            return Ok(Came::Work); // the next look goes on from there
        }
        if let Some((task, first)) = beaten(&tasks) {
            give_up(&self.ctx, task, &format!("{first} brought the same step to main first")).await?;
            return Ok(Came::Work);
        }
        let mut row = case.row.clone();
        let runs = self.ctx.store.proof_runs_on_main(&row.project, &row.id, row.mark_at).await?;
        let room = Room::of(&row, &runs, cases);
        let need = need(&row, last, &tasks, main.commit, room);
        let broke = Broke::of(&self.ctx, case).await?;
        if let Some(broke) = &broke {
            if need != Need::Wait && repairs.iter().any(|r| r.helps(case, broke, now_ms())) {
                return Ok(Came::Nothing); // its cause is looked for already
            }
            let goes_on = !tasks.iter().any(|t| t.state == TaskState::Paused);
            repairs.push(Repair { case, broke: broke.clone(), goes_on });
        }
        if need == Need::Wait {
            if !tested_anew {
                if broke.is_none() && self.auditors_heard(case, last, &tasks).await? {
                    return Ok(Came::Test);
                }
                self.ahead(case, last, &tasks, cases).await?;
                if waited {
                    self.another_beside(case, last, &tasks, mends(case, cases)).await?;
                }
            }
            return Ok(Came::Work);
        }
        let step = next_step(&row, last.run.green, &main.fallen);
        let broken = in_the_way(&row, step, &main.fallen);
        if broken.is_empty() {
            let so_far = (tries(&row, &tasks), need != Need::Slice);
            match self.second_look(case, last, &tasks, so_far).await? {
                Verdict::Open => return Ok(Came::Work),
                Verdict::Test => return Ok(Came::Test),
                Verdict::Product => {}
            }
        } else if Doubt::of(&self.ctx, &row.id).await?.holds(case.version) {
            return Ok(Came::Test);
        } else {
            // Where its test stops at what is broken it says nothing of more work on it. Where it gets as far as
            // ever, it says what is wrong, and that may be the broken one's fault.
            let blind = step > last.run.green + 1 || tries(&row, &tasks) >= TRIES_BEFORE_NEEDS;
            if need != Need::Slice || blind && untried(&self.ctx, &row.project, &tasks, &broken).await? {
                return Ok(Came::Nothing);
            }
        }
        if need == Need::Stuck && before_needs {
            return Ok(Came::Nothing); // the cause may be what it waits for: the owner is not asked before that works
        }
        if need == Need::Stuck {
            self.stuck(&row, last, &tasks, cases).await?;
            return Ok(Came::Nothing);
        }
        tasks.retain(|t| !t.state.is_open());
        if need == Need::Another {
            self.ctx.store.outcome_new_approach(&row.project, &row.id).await?;
            row.approach += 1;
            let title = format!("{}: another approach after {} pieces of work", row.id, room.tries);
            self.tell(Level::Info, &row.id, title, row.data.says.clone()).await;
        }
        let mut extra = Extra { mends: mends(case, cases), before_needs, ..Extra::default() };
        if let Some(broke) = &broke {
            let with = |c: &&Case| c.row.id != row.id && c.row.state == OutcomeState::Active && c.fallen().is_some();
            let mut others = Vec::new();
            for other in cases.iter().filter(with) {
                let Some(theirs) = Broke::of(&self.ctx, other).await? else { continue };
                let alike = one_cause(case, other) || together((case, broke), (other, &theirs));
                if alike && theirs.waits_for(broke, true, now_ms()) {
                    others.push(other);
                }
            }
            extra.told = broke::told(&self.ctx, &row, broke, &others).await?;
        }
        if before_needs {
            let all: Vec<_> = cases.iter().map(|c| (c.row.clone(), c.last.clone())).collect();
            extra.told += &told_before_needs(&missing(&row, last.run.green + 1, &all));
        }
        Ok(if self.begin(&row, Some(last), &tasks, extra).await? { Came::Work } else { Came::Nothing })
    }

    /// Puts a second builder beside the one who has had the next piece of `case`, one of `tasks`, for long.
    /// `mends`: so many outcomes that worked wait for it.
    async fn another_beside(
        &self,
        case: &Case,
        last: &ProofRunRow,
        tasks: &[TaskRow],
        mends: u32,
    ) -> Result<(), StoreError> {
        let Some(one) = slow(tasks, self.patience.slow, now_ms()) else { return Ok(()) };
        let earlier: Vec<TaskRow> = tasks.iter().filter(|t| !t.state.is_open()).cloned().collect();
        let told = format!(
            "\n### Beside another builder, in another way\n\nSomebody has been at this step for long ({}), and other \
             outcomes wait for it. Build it from main as it is, without their work, and in the simplest way that does \
             what the step says. What is on main first counts, and the other one stops then.\n",
            one.id
        );
        let extra = Extra { beside: Some(one.id.clone()), mends, told, ..Extra::default() };
        self.begin(&case.row, Some(last), &earlier, extra).await.map(drop)
    }

    /// Hands the next piece of work on an outcome out. `last`: the run it goes on from, if there is one.
    /// `earlier`: the pieces before it. Returns whether it is on its way.
    pub(super) async fn begin(
        &self,
        row: &OutcomeRow,
        last: Option<&ProofRunRow>,
        earlier: &[TaskRow],
        extra: Extra,
    ) -> Result<bool, StoreError> {
        let ctx = &self.ctx;
        let Some(cluster) = builders(ctx, earlier) else { return Ok(false) };
        let told = Told { place: &Place::of(ctx).await?, row, last, earlier, step: extra.in_advance };
        let task = NewTask {
            key: "piece".into(),
            title: told.title(),
            kind: "build".into(),
            // Whoever waits for nobody goes first.
            priority: if extra.in_advance.is_some() || extra.before_needs { "normal" } else { "path" }.into(),
            deps: Vec::new(),
            data: TaskData {
                description: told.for_piece() + &extra.told,
                outcome: Some(row.id.clone()),
                not_by: strangers(ctx, &row.id, &cluster, true).await?,
                builds_on: extra.builds_on,
                beside: extra.beside,
                in_advance: extra.in_advance.is_some(),
                step: extra.in_advance,
                mends: extra.mends,
                lease_mode: ctx.settings.lease_policy.mode(),
                created_by: FOR_OUTCOMES.into(),
                ..TaskData::default()
            },
            cluster,
        };
        super::add_task(ctx, task).await
    }

    /// Ends the work on an outcome for now, and the owner reads so.
    async fn stuck(
        &self,
        row: &OutcomeRow,
        last: &ProofRunRow,
        tasks: &[TaskRow],
        cases: &[Case],
    ) -> Result<(), StoreError> {
        let step = last.run.green + 1;
        let n = tasks.iter().filter(|t| !t.state.is_open()).count();
        let says = row.data.steps.get(last.run.green as usize).map_or("", |s| s.says.as_str());
        let behind: Vec<&str> = cases
            .iter()
            .filter(|c| c.row.data.all_needs().any(|n| needed(n).0 == row.id))
            .map(|c| c.row.data.says.as_str())
            .collect();
        let end = End {
            why: format!("{} approaches did not make step {step} work", row.approach),
            title: format!("\"{}\" does not work yet after {n} tries", row.data.says),
            details: format!("It stops at step {step} of {}: {says}\n\n{}", row.steps(), last.run.detail),
            waiting: behind.join("; "),
        };
        self.rest(row, end).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use andaime_store::{OutcomeData, TaskData};

    const ROOM: Room = Room { tries: TRIES, approaches: APPROACHES };

    fn row(approach: u32, mark_at: i64) -> OutcomeRow {
        OutcomeRow {
            project: "p".into(),
            id: "A".into(),
            rank: 1,
            state: OutcomeState::Active,
            why: String::new(),
            data: OutcomeData::default(),
            best: 0,
            approach,
            mark_at,
            updated_at: 0,
        }
    }

    fn ran(commit: &str, began: i64) -> ProofRunRow {
        ProofRunRow {
            id: 1,
            at: began + 1,
            run: NewProofRun {
                project: "p".into(),
                outcome: "A".into(),
                proof: 1,
                recipe: 1,
                commit: commit.into(),
                worker: "w".into(),
                task: None,
                result: ProofResult::Wrong,
                green: 0,
                detail: String::new(),
                log: String::new(),
                began,
                ms: 1,
            },
        }
    }

    fn task(id: &str, state: TaskState, at: i64, root: Option<&str>) -> TaskRow {
        TaskRow {
            id: id.into(),
            run_id: 1,
            seq: 1,
            cluster: "web".into(),
            title: String::new(),
            kind: "build".into(),
            priority: "path".into(),
            state,
            owner: None,
            updated_at: at,
            deps: Vec::new(),
            data: TaskData { lineage_root: root.map(str::to_owned), ..TaskData::default() },
        }
    }

    #[test]
    fn what_a_step_showed_holds_with_a_new_recipe_and_what_did_not_start_is_tried_again() {
        for (result, with_a_new_one) in [
            (ProofResult::Wrong, true),
            (ProofResult::CouldNotAct, true),
            (ProofResult::Broken, false),
            (ProofResult::NotStarted, false),
            (ProofResult::Green, false),
        ] {
            let run = NewProofRun { result, ..ran("c1", 1).run };
            assert_eq!((holds(&run, 1, 1), holds(&run, 2, 1)), (true, with_a_new_one), "{result}");
            assert!(!holds(&run, 1, 2), "another test asks something else");
        }
    }

    #[test]
    fn one_piece_of_work_at_a_time_and_the_last_one_is_tried_first() {
        let (row, last) = (row(1, 0), ran("c1", 50));
        assert_eq!(need(&row, &last, &[], "c1", ROOM), Need::Slice);
        assert_eq!(need(&row, &last, &[task("T-1", TaskState::Paused, 60, None)], "c1", ROOM), Need::Wait);
        let merged = [task("T-1", TaskState::Merged, 60, None)];
        assert_eq!(need(&row, &last, &merged, "c2", ROOM), Need::Wait, "main was not tried since");
        assert_eq!(need(&row, &last, &merged, "c1", ROOM), Need::Slice, "what was tried has it");
        assert_eq!(
            need(&row, &ran("c2", 70), &merged, "c3", ROOM),
            Need::Slice,
            "other work landed after it was tried"
        );
    }

    #[test]
    fn a_plan_makes_it_wide_as_far_as_main_carries_it() {
        let width = |ground, team, crowded| Width { planned: ground != Ground::Unplanned, ground, team, crowded };
        let at = |w: Width| [0, 1, 5].map(|works| w.outcomes(works));
        assert_eq!(at(width(Ground::Unplanned, 24, false)), [1, 24, 24], "as every project went before");
        assert_eq!(at(width(Ground::Unplanned, 10, true)), [1, 24, 24]);
        assert_eq!(at(width(Ground::Unplanned, 128, false)), [1, 128, 128]);
        assert_eq!(at(width(Ground::Slice, 128, false)), [0, 0, 0]);
        assert_eq!(at(width(Ground::There, 10, false)), [8, 24, 24]);
        assert_eq!(at(width(Ground::There, 128, false)), [64, 128, 128]);
        assert_eq!(at(width(Ground::There, 30, true)), [8, 15, 15], "much is sent back");
        let tests = |ground, team| width(ground, team, false).tests(4);
        assert_eq!((tests(Ground::Slice, 128), tests(Ground::There, 64), tests(Ground::There, 8)), (32, 16, 4));
    }

    #[test]
    fn three_tries_change_the_approach_and_three_more_end_it() {
        let last = ran("c1", 100);
        let mut tasks = vec![
            task("T-1", TaskState::Merged, 10, None),
            // One piece of work that was split counts once.
            task("T-2", TaskState::Replaced, 20, None),
            task("T-3", TaskState::Merged, 21, Some("T-2")),
            task("T-4", TaskState::Merged, 22, Some("T-2")),
        ];
        assert_eq!(tries(&row(1, 0), &tasks), 2);
        assert_eq!(need(&row(1, 0), &last, &tasks, "c1", ROOM), Need::Slice);
        tasks.push(task("T-5", TaskState::Merged, 30, None));
        assert_eq!(need(&row(1, 0), &last, &tasks, "c1", ROOM), Need::Another);
        assert_eq!(
            need(&row(2, 30), &last, &tasks, "c1", ROOM),
            Need::Slice,
            "the count starts over with the approach"
        );
        assert_eq!(need(&row(2, 0), &last, &tasks, "c1", ROOM), Need::Stuck);
    }

    #[test]
    fn work_that_gets_further_and_what_others_wait_for_have_more_room() {
        let case = |id: &str, needs: &[&str], green: u32| {
            let step = || andaime_store::OutcomeStep::default();
            let words = OutcomeData {
                needs: needs.iter().map(|n| (*n).to_owned()).collect(),
                steps: vec![step(), step()],
                ..OutcomeData::default()
            };
            let mut last = ran("c1", 1);
            last.run.green = green;
            if green == 2 {
                last.run.result = ProofResult::Green;
            }
            let row = OutcomeRow { id: id.into(), data: words, ..row(1, 0) };
            Case { row, last: Some(last), version: 1, proof: Proof::default() }
        };
        let room = |cases: &[Case], runs: &[ProofRunRow]| {
            let room = Room::of(&cases[0].row, runs, cases);
            (room.tries, room.approaches)
        };
        assert_eq!(room(&[case("A", &[], 0), case("B", &[], 0)], &[]), (TRIES, APPROACHES));
        for need in ["A", "A:1"] {
            assert_eq!(room(&[case("A", &[], 0), case("B", &[need], 0)], &[]), (TRIES, APPROACHES_WAITED_FOR));
        }
        assert_eq!(room(&[case("A", &[], 1), case("B", &["A:1"], 0)], &[]).1, APPROACHES, "B has what it needs");
        assert_eq!(room(&[case("A", &[], 1), case("B", &["A"], 2)], &[]).1, APPROACHES, "B works all the same");

        let at = |detail: &str| {
            let mut run = ran("c1", 1);
            run.run.detail = detail.into();
            run
        };
        let alone = [case("A", &[], 0)];
        assert_eq!(room(&alone, &[at("no page"), at("no button"), at("no button")]).0, TRIES + 1);
        let words = ["no", "page", "button", "code", "mail", "answer", "server", "price", "place", "name"];
        assert_eq!(room(&alone, &words.map(at)).0, TRIES + MORE_TRIES, "not for ever");
    }
}
