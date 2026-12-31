//! How the outcomes stand on main, and whether what one needs of the others is there.

use crate::run::prove::broke::{Fallen, next_step};
use crate::run::prove::{Proof, Standing, needed, standing};
use andaime_store::{NewProofRun, OutcomeRow, ProofResult, ProofRunRow};

/// An outcome with a proof.
#[derive(Clone, Debug)]
pub(in crate::run::prove) struct Case {
    pub row: OutcomeRow,
    /// Its last run on main.
    pub last: Option<ProofRunRow>,
    pub version: u32,
    pub proof: Proof,
}

impl Case {
    pub(in crate::run::prove) fn works(&self) -> bool {
        standing(&self.row, self.last.as_ref()) == Standing::Works
    }

    /// Whether all of it works or did once.
    pub(in crate::run::prove) fn worked(&self) -> bool {
        self.works() || (self.row.steps() > 0 && self.row.best >= self.row.steps())
    }

    /// Its last run, if that says how it stands with the test it has and the recipe `recipe`.
    pub(in crate::run::prove) fn said(&self, recipe: u32) -> Option<&ProofRunRow> {
        self.last.as_ref().filter(|l| holds(&l.run, recipe, self.version))
    }

    /// How many of its steps worked the last time.
    pub(in crate::run::prove) fn green(&self) -> u32 {
        self.last.as_ref().map_or(0, |l| l.run.green)
    }

    /// What is broken of it, if more of it worked than does now.
    pub(in crate::run::prove) fn fallen(&self) -> Option<Fallen> {
        Fallen::of(&self.row, self.last.as_ref())
    }
}

/// Whether `run` still says how an outcome stands, now that the recipe is `recipe` and its test `proof`. Every
/// test that brings a stand-in makes a new recipe, and what a step showed holds then too. What did not start
/// or failed by itself may be mended by it, what worked is tried once more before it counts, and a build that
/// did not end in its time says nothing at all.
pub(in crate::run::prove) fn holds(run: &NewProofRun, recipe: u32, proof: u32) -> bool {
    let of_a_step = matches!(run.result, ProofResult::Wrong | ProofResult::CouldNotAct);
    run.proof == proof && (run.recipe == recipe || of_a_step) && !crate::run::prove::script::too_slow(run)
}

/// Whether an outcome that does not work needs more of `row` than works today.
pub(in crate::run::prove) fn waited_for(row: &OutcomeRow, cases: &[Case]) -> bool {
    let green = cases.iter().find(|c| c.row.id == row.id).map_or(0, Case::green);
    let unmet = |need: &String| {
        let (id, steps) = needed(need);
        id == row.id && steps.is_none_or(|steps| green < steps)
    };
    cases.iter().any(|c| c.row.id != row.id && !c.works() && c.row.data.all_needs().any(unmet))
}

/// How many of `cases` worked on main as a whole.
pub(in crate::run::prove) fn working(cases: &[Case]) -> usize {
    cases.iter().filter(|c| c.worked()).count()
}

/// Those of `cases` of which more worked than does now.
pub(super) fn fallen(cases: &[Case]) -> Vec<Fallen> {
    cases.iter().filter_map(Case::fallen).collect()
}

/// Whether what `row` needs for its next step is there: outcomes that worked, or as many of their steps
/// as it names.
pub(in crate::run::prove) fn has_what_it_needs(row: &OutcomeRow, cases: &[Case]) -> bool {
    let green = cases.iter().find(|c| c.row.id == row.id).map_or(0, Case::green);
    step_has_what_it_needs(row, next_step(row, green, &fallen(cases)), cases)
}

/// The same for its step `step`, from 1.
pub(in crate::run::prove) fn step_has_what_it_needs(row: &OutcomeRow, step: u32, cases: &[Case]) -> bool {
    row.data.needs_of(step).all(|need| {
        let (id, steps) = needed(need);
        cases.iter().any(|c| c.row.id == id && (c.worked() || steps.is_some_and(|steps| c.row.best >= steps)))
    })
}
