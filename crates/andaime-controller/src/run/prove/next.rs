//! What an outcome that does not work leads to: one piece of work at a time, another approach,
//! or an end to it for a while ([`again`](super::again)). Several outcomes are worked on at once, as many
//! as [`Width`] says.
//!
//! The machine makes each piece itself, from what the test found, and its builder looks for the
//! cause. A planner in between would read the same code first, and its builder once more after it.

mod case;
mod need;
mod one;
mod width;

pub(super) use case::{Case, has_what_it_needs, holds, step_has_what_it_needs, waited_for, working};
pub(super) use need::{APPROACHES_WAITED_FOR, lost};
pub(crate) use need::{TRIES, tries};
#[cfg(test)]
pub(super) use width::at_once;
pub(super) use width::{Width, builders, builders_of, builders_to_have, free_seats};

use super::again::End;
use super::ahead::Early;
use super::broke::{self, Fallen, Repair, holds_up, mends};
use super::cause::Cause;
use super::needed;
use super::round::Prover;
use super::words::{Place, Told};
use super::write::{give_up, strangers};
use andaime_store::{
    FOR_OUTCOMES, NewTask, OutcomeRow, OutcomeState, ProofRunRow, StoreError, TaskData, TaskRow, now_ms,
};
use std::cmp::Reverse;
use std::collections::HashSet;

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
    /// Somebody looks for the cause of its failure. That takes long and no builder, so others are worked on.
    Search,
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
    /// Why the step fails, where somebody found that out before it.
    pub cause: Option<Cause>,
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
        let (mut going, mut mended, mut searched) = (0, false, false);
        let (mut repairs, mut early) = (Vec::new(), Vec::new());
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
                Came::Search => searched = true,
                Came::Nothing if !has_what_it_needs(&case.row, cases) => early.push(Early::before_its_needs(case)),
                Came::Nothing => {}
            }
        }
        if width.in_advance() {
            going += Box::pin(self.in_advance(early, cases, most.saturating_sub(going))).await?;
        }
        Ok(going == 0 && !mended && !searched)
    }

    /// Says of the open work on outcomes how many that worked wait for it, as they stand now: what was begun
    /// before one broke may be what repairs it, and what is repaired needs no hurry. Returns the outcomes that
    /// broke and are worked on. What nobody gets on with is ended where the outcome works without it.
    async fn say_what_mends(&self, cases: &[Case]) -> Result<HashSet<String>, StoreError> {
        let mut repaired = HashSet::new();
        for task in self.ctx.store.open_tasks(self.ctx.run_id).await? {
            let of = |c: &&Case| task.data.outcome.as_ref() == Some(&c.row.id);
            let Some(case) = cases.iter().find(of) else { continue };
            if case.works() && (task.own_piece() || task.part_of_piece()) && lost(&task, now_ms()) {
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
                description: told.for_piece(extra.cause.as_ref()) + &extra.told,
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
#[path = "next_tests.rs"]
mod tests;
