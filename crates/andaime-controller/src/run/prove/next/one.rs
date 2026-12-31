//! One outcome that does not work: whether it waits, its test is seen to first, or a builder gets the next piece of it.

use super::case::{Case, has_what_it_needs, waited_for};
use super::need::{Need, Room, beaten, lost, need, paused_for, slow, tries};
use super::{Came, Extra, Main};
use crate::run::prove::ahead::{TRIES_BEFORE_NEEDS, missing, told_before_needs};
use crate::run::prove::broke::{
    self, Broke, Fallen, Repair, in_the_way, mends, next_step, one_cause, together, untried,
};
use crate::run::prove::cause::{Cause, Mend};
use crate::run::prove::doubt::{Doubt, Verdict};
use crate::run::prove::round::Prover;
use crate::run::prove::write::{give_up, pieces, why};
use crate::run::watch::worked_on;
use andaime_store::{
    Level, OutcomeRow, OutcomeState, ProofResult, ProofRunRow, StoreError, TaskRow, TaskState, now_ms,
};

/// How the work on an outcome that does not work stands.
struct Work<'a> {
    case: &'a Case,
    cases: &'a [Case],
    /// What its test said on main.
    last: &'a ProofRunRow,
    /// Its pieces.
    tasks: Vec<TaskRow>,
    /// Somebody writes its test anew.
    tested_anew: bool,
    /// All that waits for this one stands still as long as it does.
    waited: bool,
    /// What it needs does not work yet.
    before_needs: bool,
    room: Room,
    need: Need,
    /// What it broke with, if more of it worked before.
    broke: Option<Broke>,
    /// The step that is next, and what is broken that it stands on.
    step: u32,
    broken: Vec<(&'a Fallen, u32)>,
}

impl Prover {
    /// Hands out what `case` needs now. `repairs`: those of the outcomes before it that broke; its own is
    /// added to them if it did.
    pub(super) async fn see_to<'a>(
        &mut self,
        case: &'a Case,
        main: &'a Main<'a>,
        repairs: &mut Vec<Repair<'a>>,
    ) -> Result<Came, StoreError> {
        let before_needs = !has_what_it_needs(&case.row, main.cases);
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
        let Some(work) = self.work_on(case, main, last, before_needs).await? else {
            return Ok(Came::Work); // the next look goes on from there
        };
        let helps = |broke: &Broke| work.need != Need::Wait && repairs.iter().any(|r| r.helps(case, broke, now_ms()));
        let helped = work.broke.as_ref().is_some_and(helps);
        if helped && !self.is_in_question(case).await? {
            return Ok(Came::Nothing); // its cause is looked for already
        }
        if !helped {
            self.add_repair(&work, repairs).await?;
        }
        if work.need == Need::Wait {
            return self.while_it_waits(&work).await;
        }
        if let Some(came) = self.something_else_first(&work).await? {
            return Ok(came);
        }
        if helped {
            return Ok(Came::Nothing); // its test counts, so it waits for the repair
        }
        if work.need == Need::Stuck && before_needs {
            return Ok(Came::Nothing); // the cause may be what it waits for: the owner is not asked before that works
        }
        self.next_piece(work).await
    }

    /// Reads how the work on `case` stands. `None` once a piece of it was given up, which nobody got on with or
    /// another one was faster than.
    async fn work_on<'a>(
        &self,
        case: &'a Case,
        main: &'a Main<'a>,
        last: &'a ProofRunRow,
        before_needs: bool,
    ) -> Result<Option<Work<'a>>, StoreError> {
        let (row, cases) = (&case.row, main.cases);
        let all = self.ctx.store.outcome_tasks(self.ctx.run_id, &row.id).await?;
        let tested_anew = all.iter().any(|t| t.writes_test().is_some() && t.state.is_open());
        let tasks = pieces(all);
        let waited = waited_for(row, cases);
        let gone = |t: &&TaskRow| {
            let own = t.own_piece() || t.part_of_piece();
            lost(t, now_ms()) || waited && own && paused_for(t, self.patience.paused, now_ms())
        };
        if let Some(task) = tasks.iter().find(gone) {
            give_up(&self.ctx, task, &why(task)).await?;
            return Ok(None);
        }
        if let Some((task, first)) = beaten(&tasks) {
            give_up(&self.ctx, task, &format!("{first} brought the same step to main first")).await?;
            return Ok(None);
        }
        let runs = self.ctx.store.proof_runs_on_main(&row.project, &row.id, row.mark_at).await?;
        let room = Room::of(row, &runs, cases);
        let need = need(row, last, &tasks, main.commit, room);
        let broke = Broke::of(&self.ctx, case).await?;
        let step = next_step(row, last.run.green, &main.fallen);
        let broken = in_the_way(row, step, &main.fallen);
        let work =
            Work { case, cases, last, tasks, tested_anew, waited, before_needs, room, need, broke, step, broken };
        Ok(Some(work))
    }

    /// Notes that a repair of what broke is on its way, for the outcomes after it.
    async fn add_repair<'a>(&self, work: &Work<'a>, repairs: &mut Vec<Repair<'a>>) -> Result<(), StoreError> {
        let (Some(broke), case) = (&work.broke, work.case) else { return Ok(()) };
        // A mend of its test helps no other one, whose test stops in the same words.
        if !Doubt::of(&self.ctx, &case.row.id).await?.is_of_the_test_alone(case.version) {
            let goes_on = !work.tasks.iter().any(|t| t.state == TaskState::Paused);
            repairs.push(Repair { case, broke: broke.clone(), goes_on });
        }
        Ok(())
    }

    /// A piece of it is on its way: whether its test is at fault, and what others can do meanwhile.
    async fn while_it_waits(&mut self, work: &Work<'_>) -> Result<Came, StoreError> {
        let Work { case, cases, last, tasks, .. } = work;
        if work.tested_anew {
            return Ok(Came::Work);
        }
        if work.broke.is_none() && self.auditors_heard(case, last, tasks).await? {
            return Ok(Came::Test);
        }
        self.ahead(case, last, tasks, cases).await?;
        if work.waited {
            self.another_beside(case, last, tasks, mends(case, cases)).await?;
        }
        Ok(Came::Work)
    }

    /// What comes before the next piece, if anything does: its test may be wrong, or what it stands on is broken.
    async fn something_else_first(&mut self, work: &Work<'_>) -> Result<Option<Came>, StoreError> {
        let Work { case, last, tasks, need, .. } = work;
        let row = &case.row;
        if work.broken.is_empty() {
            let so_far = (tries(row, tasks), *need != Need::Slice);
            return Ok(match self.second_look(case, last, tasks, so_far).await? {
                Verdict::Open if self.is_looked_into(&row.id) => Some(Came::Search),
                Verdict::Open => Some(Came::Work),
                Verdict::Test => Some(Came::Test),
                Verdict::Product => None,
            });
        }
        if Doubt::of(&self.ctx, &row.id).await?.holds(case.version) {
            return Ok(Some(Came::Test));
        }
        // Where its test stops at what is broken it says nothing of more work on it. Where it gets as far as
        // ever, it says what is wrong, and that may be the broken one's fault.
        let blind = work.step > last.run.green + 1 || tries(row, tasks) >= TRIES_BEFORE_NEEDS;
        let waits = *need != Need::Slice || blind && untried(&self.ctx, &row.project, tasks, &work.broken).await?;
        Ok(waits.then_some(Came::Nothing))
    }

    /// Gives the next piece to a builder, in another approach if it is time for one, or ends the work on it.
    async fn next_piece(&self, mut work: Work<'_>) -> Result<Came, StoreError> {
        let Work { case, cases, last, room, before_needs, .. } = work;
        let mut row = case.row.clone();
        let cause = self.found_out(&work).await?;
        // Once more, for now it begins with what the reason is.
        let known = cause.as_ref().is_some_and(|cause| cause.mend == Mend::Product);
        let once_more = work.need == Need::Stuck && known && row.approach == room.approaches;
        let need = if once_more { Need::Another } else { work.need };
        if need == Need::Stuck {
            self.stuck(&row, last, &work.tasks, cases).await?;
            return Ok(Came::Nothing);
        }
        work.tasks.retain(|t| !t.state.is_open());
        if need == Need::Another {
            self.ctx.store.outcome_new_approach(&row.project, &row.id).await?;
            row.approach += 1;
            let title = format!("{}: another approach after {} pieces of work", row.id, room.tries);
            self.tell(Level::Info, &row.id, title, row.data.says.clone()).await;
        }
        let mut extra = Extra { mends: mends(case, cases), before_needs, cause, ..Extra::default() };
        if let Some(broke) = &work.broke {
            extra.told = self.told_what_broke(case, &row, broke, cases).await?;
        }
        if before_needs {
            let all: Vec<_> = cases.iter().map(|c| (c.row.clone(), c.last.clone())).collect();
            extra.told += &told_before_needs(&missing(&row, last.run.green + 1, &all));
        }
        Ok(if self.begin(&row, Some(last), &work.tasks, extra).await? { Came::Work } else { Came::Nothing })
    }

    /// Why its step fails, where somebody looked into that since its last piece ended.
    async fn found_out(&self, work: &Work<'_>) -> Result<Option<Cause>, StoreError> {
        let ended = work.tasks.iter().filter(|t| !t.state.is_open()).count();
        let doubt = Doubt::of(&self.ctx, &work.case.row.id).await?;
        Ok(doubt.found_out(work.case.version, ended).filter(|_| work.broken.is_empty()).cloned())
    }

    /// What its builder reads of what it broke with, and of the others of `cases` that wait for the same repair.
    async fn told_what_broke(
        &self,
        case: &Case,
        row: &OutcomeRow,
        broke: &Broke,
        cases: &[Case],
    ) -> Result<String, StoreError> {
        let with = |c: &&Case| c.row.id != row.id && c.row.state == OutcomeState::Active && c.fallen().is_some();
        let mut others = Vec::new();
        for other in cases.iter().filter(with) {
            let Some(theirs) = Broke::of(&self.ctx, other).await? else { continue };
            let alike = one_cause(case, other) || together((case, broke), (other, &theirs));
            if alike && theirs.waits_for(broke, true, now_ms()) {
                others.push(other);
            }
        }
        broke::told(&self.ctx, row, broke, &others).await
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
        let now = now_ms();
        let Some(one) = slow(tasks, self.patience.slow, now) else { return Ok(()) };
        if worked_on(&self.ctx, one, now).await? < self.patience.slow {
            return Ok(()); // it waited for its answers, and so would the other
        }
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
}
